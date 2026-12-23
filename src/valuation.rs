//! 売買・現金・価格・為替から、ある日の保有数量と日次の資産額を計算する。

use crate::store::{CashTransaction, Instrument, Snapshot, Transaction};
use jiff::civil::Date;
use std::collections::HashMap;

pub type Series = Vec<(Date, f64)>;

/// 日付までの株式分割の累積比率。分割後は株数が ratio 倍になる。
pub fn split_factor(splits: &[(Date, f64)], date: Date) -> f64 {
    splits
        .iter()
        .filter(|(d, _)| *d <= date)
        .map(|(_, ratio)| *ratio)
        .product::<f64>()
}

/// その日までの最後の値。日付より前しか無ければ最初の値を使う。
pub fn value_at(series: &[(Date, f64)], date: Date) -> Option<f64> {
    if series.is_empty() {
        return None;
    }
    let idx = series.partition_point(|(d, _)| *d <= date);
    if idx == 0 {
        Some(series[0].1)
    } else {
        Some(series[idx - 1].1)
    }
}

pub fn round2(value: f64) -> f64 {
    let rounded = (value * 100.0).round() / 100.0;
    // JSON に -0.0 が出ないように 0 にそろえる。
    if rounded == 0.0 { 0.0 } else { rounded }
}

/// 銘柄の、ある日時点の保有数量（分割を今の株数に直したもの）。
pub fn quantity_at(
    transactions: &[Transaction],
    instrument_id: i64,
    splits: &[(Date, f64)],
    date: Date,
) -> f64 {
    let factor = split_factor(splits, date);
    let mut quantity = 0.0;
    for tx in transactions {
        if tx.instrument_id != instrument_id || tx.trade_date > date {
            continue;
        }
        let adjusted = tx.quantity * factor / split_factor(splits, tx.trade_date);
        if tx.kind == "buy" {
            quantity += adjusted;
        } else {
            quantity -= adjusted;
        }
    }
    quantity
}

/// 銘柄ごとの、`as_of` 時点の（分割を直した数量, 取得額（その銘柄の通貨））。
pub fn holdings_at(
    transactions: &[Transaction],
    splits_by_instrument: &HashMap<i64, Series>,
    as_of: Date,
) -> HashMap<i64, (f64, f64)> {
    let empty: Series = Vec::new();
    let mut states: HashMap<i64, (f64, f64)> = HashMap::new();
    for tx in transactions {
        if tx.trade_date > as_of {
            continue;
        }
        let splits = splits_by_instrument
            .get(&tx.instrument_id)
            .unwrap_or(&empty);
        let adjusted =
            tx.quantity * split_factor(splits, as_of) / split_factor(splits, tx.trade_date);
        let entry = states.entry(tx.instrument_id).or_insert((0.0, 0.0));
        if tx.kind == "buy" {
            entry.0 += adjusted;
            entry.1 += tx.quantity * tx.unit_price + tx.fee;
        } else if entry.0 > 0.0 {
            let average_cost = entry.1 / entry.0;
            let sold = adjusted.min(entry.0);
            entry.0 -= sold;
            entry.1 -= average_cost * sold;
            if entry.0 <= 1e-9 {
                entry.0 = 0.0;
                entry.1 = 0.0;
            }
        }
    }
    states
}

pub struct SnapshotInput<'a> {
    pub instruments: &'a [Instrument],
    pub transactions: &'a [Transaction],
    pub splits: &'a HashMap<i64, Series>,
    pub prices: &'a HashMap<i64, Series>,
    pub cash: &'a [CashTransaction],
    /// USDJPY（1 ドルあたりの円）。
    pub fx: &'a [(Date, f64)],
}

fn fx_at(fx: &[(Date, f64)], date: Date) -> f64 {
    value_at(fx, date).unwrap_or(1.0)
}

/// `start` から `end` までの毎日の資産スナップショット（円建て）を作る。
/// 休場日は直前の終値・基準価額を使い、現金は入出金の累計を使う。
pub fn compute_snapshots(input: &SnapshotInput, start: Date, end: Date) -> Vec<Snapshot> {
    let empty: Series = Vec::new();
    let mut snapshots = Vec::new();
    let mut date = start;
    while date <= end {
        let mut securities = 0.0;
        for instrument in input.instruments {
            let splits = input.splits.get(&instrument.id).unwrap_or(&empty);
            let quantity = quantity_at(input.transactions, instrument.id, splits, date);
            if quantity.abs() < 1e-9 {
                continue;
            }
            let prices = input.prices.get(&instrument.id).unwrap_or(&empty);
            let Some(price) = value_at(prices, date) else {
                continue;
            };
            let rate = if instrument.currency == "USD" {
                fx_at(input.fx, date)
            } else {
                1.0
            };
            securities += quantity * price * rate;
        }
        let mut cash = 0.0;
        for entry in input.cash {
            if entry.entry_date <= date {
                let rate = if entry.currency == "USD" {
                    fx_at(input.fx, date)
                } else {
                    1.0
                };
                cash += entry.amount * rate;
            }
        }
        let cash = round2(cash);
        let securities = round2(securities);
        snapshots.push(Snapshot {
            date,
            cash_jpy: cash,
            securities_jpy: securities,
            total_jpy: round2(cash + securities),
        });
        date = date.tomorrow().expect("日付は範囲内");
    }
    snapshots
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> Date {
        s.parse().unwrap()
    }

    fn tx(id: i64, kind: &str, date: &str, price: f64, qty: f64, fee: f64) -> Transaction {
        Transaction {
            id,
            instrument_id: 1,
            kind: kind.into(),
            trade_date: d(date),
            unit_price: price,
            quantity: qty,
            fee,
            note: String::new(),
            recurring_id: None,
            recurring_month: None,
        }
    }

    #[test]
    fn splits_adjust_quantity_and_average_cost() {
        let splits = vec![(d("2024-06-01"), 4.0)];
        let txs = vec![tx(1, "buy", "2024-01-10", 1000.0, 10.0, 0.0)];
        // 分割前は 10 株、分割後は 40 株。
        assert_eq!(quantity_at(&txs, 1, &splits, d("2024-05-31")), 10.0);
        assert_eq!(quantity_at(&txs, 1, &splits, d("2024-06-01")), 40.0);
        let mut map = HashMap::new();
        map.insert(1, splits);
        let holdings = holdings_at(&txs, &map, d("2024-06-01"));
        let (qty, cost) = holdings[&1];
        assert_eq!(qty, 40.0);
        assert_eq!(cost, 10_000.0);
        // 平均取得単価は 10000 / 40 = 250 円。
        assert!((cost / qty - 250.0).abs() < 1e-9);
    }

    #[test]
    fn quantities_are_separated_by_instrument() {
        let mut other = tx(2, "buy", "2024-01-10", 100.0, 5.0, 0.0);
        other.instrument_id = 2;
        let txs = vec![tx(1, "buy", "2024-01-10", 1000.0, 10.0, 0.0), other];
        assert_eq!(quantity_at(&txs, 1, &[], d("2024-01-11")), 10.0);
        assert_eq!(quantity_at(&txs, 2, &[], d("2024-01-11")), 5.0);
    }

    #[test]
    fn sells_reduce_cost_by_average() {
        let txs = vec![
            tx(1, "buy", "2024-01-10", 1000.0, 10.0, 0.0),
            tx(2, "buy", "2024-01-20", 1200.0, 10.0, 0.0),
            tx(3, "sell", "2024-02-01", 1500.0, 5.0, 0.0),
        ];
        let holdings = holdings_at(&txs, &HashMap::new(), d("2024-02-02"));
        let (qty, cost) = holdings[&1];
        assert_eq!(qty, 15.0);
        // 平均 1100 円 × 15 株。
        assert!((cost - 16_500.0).abs() < 1e-9);
    }

    #[test]
    fn snapshots_carry_forward_and_convert_currency() {
        let instruments = vec![Instrument {
            id: 1,
            kind: "stock".into(),
            name: "Example".into(),
            source: "yahoo".into(),
            source_code: "EX".into(),
            currency: "USD".into(),
        }];
        let txs = vec![tx(1, "buy", "2024-01-10", 100.0, 2.0, 0.0)];
        let mut prices = HashMap::new();
        prices.insert(1, vec![(d("2024-01-10"), 100.0), (d("2024-01-12"), 110.0)]);
        let cash = vec![CashTransaction {
            id: 1,
            currency: "JPY".into(),
            entry_date: d("2024-01-09"),
            amount: 10_000.0,
            note: String::new(),
        }];
        let fx = vec![(d("2024-01-09"), 150.0), (d("2024-01-12"), 160.0)];
        let input = SnapshotInput {
            instruments: &instruments,
            transactions: &txs,
            splits: &HashMap::new(),
            prices: &prices,
            cash: &cash,
            fx: &fx,
        };
        let snaps = compute_snapshots(&input, d("2024-01-09"), d("2024-01-13"));
        assert_eq!(snaps.len(), 5);
        // 1/9: 現金だけ。
        assert_eq!(snaps[0].total_jpy, 10_000.0);
        // 1/10: 2 株 × 100 ドル × 150 円 + 10000。
        assert_eq!(snaps[1].securities_jpy, 30_000.0);
        assert_eq!(snaps[1].total_jpy, 40_000.0);
        // 1/11: 株価は 1/10 のまま、為替も 150 のまま。
        assert_eq!(snaps[2].total_jpy, 40_000.0);
        // 1/12: 2 株 × 110 ドル × 160 円 + 10000。
        assert_eq!(snaps[3].securities_jpy, 35_200.0);
        assert_eq!(snaps[3].total_jpy, 45_200.0);
        assert_eq!(snaps[4].total_jpy, 45_200.0);
    }
}
