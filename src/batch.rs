//! 価格・為替の取得、定期購入の計上、日次スナップショットの再計算。

use crate::mufg;
use crate::rakuten;
use crate::store::{self, Instrument};
use crate::valuation::{self, SnapshotInput};
use crate::yahoo;
use anyhow::{Context, Result};
use jiff::{Span, Timestamp, civil::Date, tz::Offset};
use sqlx::PgPool;
use std::time::Duration;

pub const FX_PAIR: &str = "USDJPY";
/// 為替の Yahoo シンボル（1 ドルあたりの円）。
pub const FX_SYMBOL: &str = "JPY=X";

pub fn today_jst() -> Date {
    Offset::constant(9).to_datetime(Timestamp::now()).date()
}

pub fn days_ago(today: Date, days: i64) -> Date {
    today
        .checked_sub(Span::new().days(days))
        .unwrap_or(Date::new(2000, 1, 1).expect("valid date"))
}

pub fn http_client(user_agent: &str) -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .user_agent(user_agent)
        .timeout(Duration::from_secs(60))
        .build()?)
}

pub struct Sources {
    pub yahoo: yahoo::Client,
    pub mufg: mufg::Client,
    pub rakuten: rakuten::Client,
    pub interval: Duration,
}

impl Sources {
    pub fn new(
        http: reqwest::Client,
        yahoo_base_url: String,
        mufg_base_url: String,
        rakuten_base_url: String,
        interval: Duration,
    ) -> Self {
        Self {
            yahoo: yahoo::Client::new(http.clone(), yahoo_base_url),
            mufg: mufg::Client::new(http.clone(), mufg_base_url),
            rakuten: rakuten::Client::new(http, rakuten_base_url),
            interval,
        }
    }

    pub fn from_env(http: reqwest::Client) -> Self {
        let interval = std::env::var("REQUEST_INTERVAL_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1000);
        Self::new(
            http,
            std::env::var("YAHOO_BASE_URL")
                .unwrap_or_else(|_| "https://query1.finance.yahoo.com".into()),
            std::env::var("MUFG_BASE_URL").unwrap_or_else(|_| "https://www.am.mufg.jp".into()),
            std::env::var("RAKUTEN_BASE_URL")
                .unwrap_or_else(|_| "https://www.rakuten-toushin.co.jp".into()),
            Duration::from_millis(interval),
        )
    }
}

/// 株式の日足と分割を取り込む。履歴が足りなければ `earliest` から取り直す。
pub async fn sync_stock(
    pool: &PgPool,
    client: &yahoo::Client,
    instrument: &Instrument,
    earliest: Date,
    force_full: bool,
) -> Result<usize> {
    let min = store::min_price_date(pool, instrument.id).await?;
    let full = force_full || min.is_none_or(|m| m > earliest);
    let chart = if full {
        client
            .fetch_from(&instrument.source_code, earliest)
            .await
            .with_context(|| format!("株式 {} の取得", instrument.source_code))?
    } else {
        client
            .fetch_range(&instrument.source_code, "1mo")
            .await
            .with_context(|| format!("株式 {} の取得", instrument.source_code))?
    };
    let bars: Vec<(Date, f64)> = chart.bars.iter().map(|b| (b.date, b.close)).collect();
    store::upsert_prices(pool, instrument.id, &bars).await?;
    let splits: Vec<(Date, f64)> = chart.splits.iter().map(|s| (s.date, s.ratio)).collect();
    store::upsert_splits(pool, instrument.id, &splits).await?;
    Ok(bars.len())
}

/// 投資信託の基準価額を全期間取り込む（公式のチャートデータは毎回全期間が入っている）。
pub async fn sync_fund(pool: &PgPool, sources: &Sources, instrument: &Instrument) -> Result<usize> {
    let bars = match instrument.source.as_str() {
        "rakuten" => {
            let fund = sources
                .rakuten
                .fetch(&instrument.source_code)
                .await
                .with_context(|| format!("投信 {} の取得", instrument.source_code))?;
            fund.bars
        }
        _ => {
            let fund = sources
                .mufg
                .fetch(&instrument.source_code)
                .await
                .with_context(|| format!("投信 {} の取得", instrument.source_code))?;
            fund.bars
        }
    };
    store::upsert_prices(pool, instrument.id, &bars).await?;
    Ok(bars.len())
}

/// 為替（USDJPY）を取り込む。履歴が足りなければ `earliest` から取り直す。
pub async fn sync_fx(
    pool: &PgPool,
    client: &yahoo::Client,
    earliest: Date,
    force_full: bool,
) -> Result<usize> {
    let min = store::min_fx_date(pool, FX_PAIR).await?;
    let full = force_full || min.is_none_or(|m| m > earliest);
    let chart = if full {
        client
            .fetch_from(FX_SYMBOL, earliest)
            .await
            .context("為替 USDJPY の取得")?
    } else {
        client
            .fetch_range(FX_SYMBOL, "1mo")
            .await
            .context("為替 USDJPY の取得")?
    };
    let rates: Vec<(Date, f64)> = chart.bars.iter().map(|b| (b.date, b.close)).collect();
    store::upsert_fx(pool, FX_PAIR, &rates).await?;
    Ok(rates.len())
}

/// 過去の取引や現金の日付より前の為替が無ければ、その日から取り直す（API の変更時）。
pub async fn ensure_fx(pool: &PgPool, client: &yahoo::Client, earliest: Date) -> Result<()> {
    let min = store::min_fx_date(pool, FX_PAIR).await?;
    if min.is_none_or(|m| m > earliest) {
        sync_fx(pool, client, earliest, true).await?;
    }
    Ok(())
}

/// 取引の日付より前の株価が無ければ、その日から取り直す（API の変更時）。
pub async fn ensure_stock_history(
    pool: &PgPool,
    client: &yahoo::Client,
    instrument: &Instrument,
    earliest: Date,
) -> Result<()> {
    let min = store::min_price_date(pool, instrument.id).await?;
    if min.is_none_or(|m| m > earliest) {
        sync_stock(pool, client, instrument, earliest, true).await?;
    }
    Ok(())
}

/// 定期購入のルールから、その月の基準価額で買った取引を作る。既に作った月は飛ばす。
pub async fn materialize_recurring(pool: &PgPool, today: Date) -> Result<usize> {
    let rules = store::list_recurring(pool).await?;
    let mut created = 0;
    for rule in rules {
        let Some(instrument) = store::get_instrument(pool, rule.instrument_id).await? else {
            continue;
        };
        if instrument.kind != "fund" {
            continue;
        }
        let prices = store::prices_for_instrument(pool, instrument.id).await?;
        let end_month = rule
            .end_month
            .map(|d| (d.year(), d.month()))
            .unwrap_or((today.year(), today.month()));
        let (mut year, mut month) = (rule.start_month.year(), rule.start_month.month());
        loop {
            if (year, month) > end_month || (year, month) > (today.year(), today.month()) {
                break;
            }
            let first = Date::new(year, month, 1)?;
            let last_day = first.days_in_month();
            let day = if rule.day_of_month == 0 || rule.day_of_month > i32::from(last_day) {
                last_day
            } else {
                rule.day_of_month as i8
            };
            let scheduled = Date::new(year, month, day)?;
            if scheduled > today {
                break;
            }
            if !store::recurring_transaction_exists(pool, rule.id, first).await? {
                // 申込日が休日のときは翌営業日の基準価額。基準価額がまだ出ていなければ次の実行で作る。
                let idx = prices.partition_point(|(d, _)| *d < scheduled);
                if let Some(&(price_date, price)) = prices.get(idx)
                    && price_date <= today
                {
                    let quantity = (rule.amount / price * 1_000_000.0).round() / 1_000_000.0;
                    if quantity > 0.0 {
                        store::insert_transaction(
                            pool,
                            instrument.id,
                            "buy",
                            price_date,
                            price,
                            quantity,
                            0.0,
                            "定期購入",
                            Some(rule.id),
                            Some(first),
                        )
                        .await?;
                        created += 1;
                    }
                }
            }
            month += 1;
            if month > 12 {
                month = 1;
                year += 1;
            }
        }
    }
    Ok(created)
}

/// 最初の取引・入出金から今日までの資産スナップショットを作り直す。
pub async fn recompute_snapshots(pool: &PgPool) -> Result<usize> {
    let Some(earliest) = store::earliest_activity_date(pool).await? else {
        store::replace_snapshots(pool, &[]).await?;
        return Ok(0);
    };
    let today = today_jst();
    let instruments = store::list_instruments(pool).await?;
    let transactions = store::list_transactions(pool).await?;
    let splits = store::all_splits(pool).await?;
    let prices = store::all_prices(pool).await?;
    let cash = store::list_cash(pool).await?;
    let fx = store::fx_rates(pool, FX_PAIR).await?;
    let input = SnapshotInput {
        instruments: &instruments,
        transactions: &transactions,
        splits: &splits,
        prices: &prices,
        cash: &cash,
        fx: &fx,
    };
    let snapshots = valuation::compute_snapshots(&input, earliest, today);
    store::replace_snapshots(pool, &snapshots).await?;
    Ok(snapshots.len())
}

pub struct BatchReport {
    pub failed: Vec<String>,
    pub created_recurring: usize,
    pub snapshots: usize,
}

/// 1 回分のバッチ。1 つの取得先が失敗しても残りを処理し、失敗を報告する。
pub async fn run_batch(pool: &PgPool, sources: &Sources) -> Result<BatchReport> {
    let today = today_jst();
    let default_earliest = days_ago(today, 3650);
    let instruments = store::list_instruments(pool).await?;
    let mut failed = Vec::new();
    for (index, instrument) in instruments.iter().enumerate() {
        if index > 0 {
            tokio::time::sleep(sources.interval).await;
        }
        let result = match instrument.kind.as_str() {
            "stock" => {
                let earliest = store::earliest_transaction_date(pool, instrument.id)
                    .await?
                    .unwrap_or_else(|| days_ago(today, 365));
                sync_stock(pool, &sources.yahoo, instrument, earliest, false)
                    .await
                    .map(|_| ())
            }
            "fund" => sync_fund(pool, sources, instrument).await.map(|_| ()),
            _ => Ok(()),
        };
        if let Err(error) = result {
            eprintln!("failed: {} ({:#})", instrument.source_code, error);
            failed.push(instrument.source_code.clone());
        }
    }
    let has_activity = store::earliest_activity_date(pool).await?.is_some();
    if has_activity || !instruments.is_empty() {
        if !instruments.is_empty() {
            tokio::time::sleep(sources.interval).await;
        }
        let earliest = store::earliest_activity_date(pool)
            .await?
            .unwrap_or(default_earliest);
        if let Err(error) = sync_fx(pool, &sources.yahoo, earliest, false).await {
            eprintln!("failed: {FX_PAIR} ({error:#})");
            failed.push(FX_PAIR.to_string());
        }
    }
    let created_recurring = materialize_recurring(pool, today).await?;
    let snapshots = recompute_snapshots(pool).await?;
    Ok(BatchReport {
        failed,
        created_recurring,
        snapshots,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::civil::date;

    #[test]
    fn today_is_the_jst_date() {
        let today = today_jst();
        let expected = Offset::constant(9).to_datetime(Timestamp::now()).date();
        assert_eq!(today, expected);
    }

    #[test]
    fn days_ago_subtracts_days_and_clamps_at_the_epoch_floor() {
        assert_eq!(days_ago(date(2026, 1, 10), 5), date(2026, 1, 5));
        assert_eq!(days_ago(date(2026, 3, 1), 1), date(2026, 2, 28));
        assert_eq!(days_ago(date(2000, 1, 1), 1), date(1999, 12, 31));
        assert_eq!(days_ago(date(-9999, 1, 1), 1), date(2000, 1, 1));
        assert_eq!(days_ago(date(2026, 1, 1), 0), date(2026, 1, 1));
    }

    #[test]
    fn http_client_builds() {
        assert!(http_client("portfolio/1.0").is_ok());
    }
}
