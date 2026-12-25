//! PostgreSQL の銘柄・価格・売買・現金・定期購入・資産スナップショット。
//!
//! sqlx 0.8 は jiff の日付を直接読めないので、日付は SQL で `YYYY-MM-DD` の文字列にして受ける。
//! 数値は `::float8` で受けて、書くときは文字列にして `::numeric` にキャストする。

use jiff::civil::Date;
use sqlx::{
    ConnectOptions, PgPool, Row,
    postgres::{PgConnectOptions, PgPoolOptions, PgSslMode},
};
use std::{collections::HashMap, env, time::Duration};

pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

pub fn parse_date(s: &str) -> Result<Date, String> {
    s.trim()
        .parse::<Date>()
        .map_err(|_| format!("日付の形式が正しくありません（YYYY-MM-DD）: {s}"))
}

fn dstr(d: Date) -> String {
    d.to_string()
}

fn n(v: f64) -> String {
    format!("{v:.6}")
}

/// 本番は PG* と共用の app 資格情報。DATABASE_URL はテストでも使う。
pub fn connect() -> Result<PgPool, BoxError> {
    let options = if let Ok(url) = env::var("DATABASE_URL") {
        url.parse::<PgConnectOptions>()?
    } else {
        let mut options = PgConnectOptions::new()
            .host(&env::var("PGHOST")?)
            .database(&env::var("PGDATABASE")?)
            .username(&env::var("PGUSER").unwrap_or_else(|_| "app".into()))
            .password(&env::var("PGPASSWORD")?)
            .ssl_mode(PgSslMode::VerifyFull)
            .ssl_root_cert(env::var("PGSSLROOTCERT")?);
        if let Ok(port) = env::var("PGPORT") {
            options = options.port(port.parse()?);
        }
        options
    };
    let max_connections: u32 = env::var("PGPOOL_MAX")
        .unwrap_or_else(|_| "2".into())
        .parse()?;
    if !(1..=5).contains(&max_connections) {
        return Err("PGPOOL_MAX must be 1..5".into());
    }
    Ok(PgPoolOptions::new()
        .max_connections(max_connections)
        .acquire_timeout(Duration::from_secs(5))
        .idle_timeout(Duration::from_secs(60))
        .connect_lazy_with(
            options
                .application_name("portfolio")
                .disable_statement_logging(),
        ))
}

pub async fn migrate(pool: &PgPool) -> Result<(), BoxError> {
    sqlx::migrate::Migrator::new(std::path::Path::new("./migrations"))
        .await?
        .run(pool)
        .await?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq)]
pub struct Instrument {
    pub id: i64,
    pub kind: String,
    pub name: String,
    pub source: String,
    pub source_code: String,
    pub currency: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Transaction {
    pub id: i64,
    pub instrument_id: i64,
    pub kind: String,
    pub trade_date: Date,
    pub unit_price: f64,
    pub quantity: f64,
    pub fee: f64,
    pub note: String,
    pub recurring_id: Option<i64>,
    pub recurring_month: Option<Date>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CashTransaction {
    pub id: i64,
    pub currency: String,
    pub entry_date: Date,
    pub amount: f64,
    pub note: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RecurringPurchase {
    pub id: i64,
    pub instrument_id: i64,
    pub amount: f64,
    pub day_of_month: i32,
    pub start_month: Date,
    pub end_month: Option<Date>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    pub date: Date,
    pub cash_jpy: f64,
    pub securities_jpy: f64,
    pub total_jpy: f64,
}

fn instrument_from_row(row: &sqlx::postgres::PgRow) -> Instrument {
    Instrument {
        id: row.get("id"),
        kind: row.get("kind"),
        name: row.get("name"),
        source: row.get("source"),
        source_code: row.get("source_code"),
        currency: row.get("currency"),
    }
}

pub async fn list_instruments(pool: &PgPool) -> Result<Vec<Instrument>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT id, kind, name, source, source_code, currency FROM instruments ORDER BY id",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows.iter().map(instrument_from_row).collect())
}

pub async fn get_instrument(pool: &PgPool, id: i64) -> Result<Option<Instrument>, sqlx::Error> {
    let row = sqlx::query(
        "SELECT id, kind, name, source, source_code, currency FROM instruments WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row.as_ref().map(instrument_from_row))
}

pub async fn insert_instrument(
    pool: &PgPool,
    kind: &str,
    name: &str,
    source: &str,
    source_code: &str,
    currency: &str,
) -> Result<i64, sqlx::Error> {
    let row = sqlx::query(
        "INSERT INTO instruments (kind, name, source, source_code, currency) \
         VALUES ($1, $2, $3, $4, $5) RETURNING id",
    )
    .bind(kind)
    .bind(name)
    .bind(source)
    .bind(source_code)
    .bind(currency)
    .fetch_one(pool)
    .await?;
    Ok(row.get("id"))
}

pub async fn delete_instrument(pool: &PgPool, id: i64) -> Result<u64, sqlx::Error> {
    let result = sqlx::query("DELETE FROM instruments WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(result.rows_affected())
}

pub async fn count_transactions(pool: &PgPool, instrument_id: i64) -> Result<i64, sqlx::Error> {
    let row = sqlx::query("SELECT count(*) AS count FROM transactions WHERE instrument_id = $1")
        .bind(instrument_id)
        .fetch_one(pool)
        .await?;
    Ok(row.get("count"))
}

pub async fn upsert_prices(
    pool: &PgPool,
    instrument_id: i64,
    prices: &[(Date, f64)],
) -> Result<u64, sqlx::Error> {
    if prices.is_empty() {
        return Ok(0);
    }
    let dates: Vec<String> = prices.iter().map(|(d, _)| dstr(*d)).collect();
    let values: Vec<String> = prices.iter().map(|(_, p)| n(*p)).collect();
    let result = sqlx::query(
        "INSERT INTO daily_prices (instrument_id, price_date, price) \
         SELECT $1, t.d::date, t.p::numeric \
         FROM unnest($2::text[], $3::text[]) AS t(d, p) \
         ON CONFLICT (instrument_id, price_date) DO UPDATE \
         SET price = EXCLUDED.price, fetched_at = now() \
         WHERE daily_prices.price <> EXCLUDED.price",
    )
    .bind(instrument_id)
    .bind(&dates)
    .bind(&values)
    .execute(pool)
    .await?;
    Ok(result.rows_affected())
}

pub async fn prices_for_instrument(
    pool: &PgPool,
    instrument_id: i64,
) -> Result<Vec<(Date, f64)>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT to_char(price_date, 'YYYY-MM-DD') AS price_date, price::float8 AS price \
         FROM daily_prices WHERE instrument_id = $1 ORDER BY price_date",
    )
    .bind(instrument_id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .iter()
        .map(|row| {
            let date: String = row.get("price_date");
            (
                date.parse().expect("YYYY-MM-DD"),
                row.get::<f64, _>("price"),
            )
        })
        .collect())
}

pub async fn all_prices(pool: &PgPool) -> Result<HashMap<i64, Vec<(Date, f64)>>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT instrument_id, to_char(price_date, 'YYYY-MM-DD') AS price_date, price::float8 AS price \
         FROM daily_prices ORDER BY instrument_id, price_date",
    )
    .fetch_all(pool)
    .await?;
    let mut map: HashMap<i64, Vec<(Date, f64)>> = HashMap::new();
    for row in rows {
        let id: i64 = row.get("instrument_id");
        let date: String = row.get("price_date");
        map.entry(id).or_default().push((
            date.parse().expect("YYYY-MM-DD"),
            row.get::<f64, _>("price"),
        ));
    }
    Ok(map)
}

pub async fn min_price_date(
    pool: &PgPool,
    instrument_id: i64,
) -> Result<Option<Date>, sqlx::Error> {
    let row = sqlx::query(
        "SELECT to_char(min(price_date), 'YYYY-MM-DD') AS min_date FROM daily_prices WHERE instrument_id = $1",
    )
    .bind(instrument_id)
    .fetch_one(pool)
    .await?;
    let value: Option<String> = row.get("min_date");
    Ok(value.map(|s| s.parse().expect("YYYY-MM-DD")))
}

pub async fn upsert_splits(
    pool: &PgPool,
    instrument_id: i64,
    splits: &[(Date, f64)],
) -> Result<u64, sqlx::Error> {
    if splits.is_empty() {
        return Ok(0);
    }
    let dates: Vec<String> = splits.iter().map(|(d, _)| dstr(*d)).collect();
    // numerator / denominator を ratio として保存する（numerator = ratio, denominator = 1）。
    let values: Vec<String> = splits.iter().map(|(_, r)| n(*r)).collect();
    let result = sqlx::query(
        "INSERT INTO splits (instrument_id, split_date, numerator, denominator) \
         SELECT $1, t.d::date, t.r::numeric, 1 \
         FROM unnest($2::text[], $3::text[]) AS t(d, r) \
         ON CONFLICT (instrument_id, split_date) DO UPDATE \
         SET numerator = EXCLUDED.numerator, denominator = EXCLUDED.denominator \
         WHERE splits.numerator / splits.denominator <> EXCLUDED.numerator / EXCLUDED.denominator",
    )
    .bind(instrument_id)
    .bind(&dates)
    .bind(&values)
    .execute(pool)
    .await?;
    Ok(result.rows_affected())
}

pub async fn all_splits(pool: &PgPool) -> Result<HashMap<i64, Vec<(Date, f64)>>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT instrument_id, to_char(split_date, 'YYYY-MM-DD') AS split_date, \
         (numerator / denominator)::float8 AS ratio \
         FROM splits ORDER BY instrument_id, split_date",
    )
    .fetch_all(pool)
    .await?;
    let mut map: HashMap<i64, Vec<(Date, f64)>> = HashMap::new();
    for row in rows {
        let id: i64 = row.get("instrument_id");
        let date: String = row.get("split_date");
        map.entry(id).or_default().push((
            date.parse().expect("YYYY-MM-DD"),
            row.get::<f64, _>("ratio"),
        ));
    }
    Ok(map)
}

pub async fn upsert_fx(
    pool: &PgPool,
    pair: &str,
    rates: &[(Date, f64)],
) -> Result<u64, sqlx::Error> {
    if rates.is_empty() {
        return Ok(0);
    }
    let dates: Vec<String> = rates.iter().map(|(d, _)| dstr(*d)).collect();
    let values: Vec<String> = rates.iter().map(|(_, r)| n(*r)).collect();
    let result = sqlx::query(
        "INSERT INTO fx_rates (pair, rate_date, rate) \
         SELECT $1, t.d::date, t.r::numeric \
         FROM unnest($2::text[], $3::text[]) AS t(d, r) \
         ON CONFLICT (pair, rate_date) DO UPDATE \
         SET rate = EXCLUDED.rate, fetched_at = now() \
         WHERE fx_rates.rate <> EXCLUDED.rate",
    )
    .bind(pair)
    .bind(&dates)
    .bind(&values)
    .execute(pool)
    .await?;
    Ok(result.rows_affected())
}

pub async fn fx_rates(pool: &PgPool, pair: &str) -> Result<Vec<(Date, f64)>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT to_char(rate_date, 'YYYY-MM-DD') AS rate_date, rate::float8 AS rate \
         FROM fx_rates WHERE pair = $1 ORDER BY rate_date",
    )
    .bind(pair)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .iter()
        .map(|row| {
            let date: String = row.get("rate_date");
            (date.parse().expect("YYYY-MM-DD"), row.get::<f64, _>("rate"))
        })
        .collect())
}

pub async fn min_fx_date(pool: &PgPool, pair: &str) -> Result<Option<Date>, sqlx::Error> {
    let row = sqlx::query(
        "SELECT to_char(min(rate_date), 'YYYY-MM-DD') AS min_date FROM fx_rates WHERE pair = $1",
    )
    .bind(pair)
    .fetch_one(pool)
    .await?;
    let value: Option<String> = row.get("min_date");
    Ok(value.map(|s| s.parse().expect("YYYY-MM-DD")))
}

pub async fn list_transactions(pool: &PgPool) -> Result<Vec<Transaction>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT id, instrument_id, kind, to_char(trade_date, 'YYYY-MM-DD') AS trade_date, \
         unit_price::float8 AS unit_price, quantity::float8 AS quantity, fee::float8 AS fee, note, \
         recurring_id, to_char(recurring_month, 'YYYY-MM-DD') AS recurring_month \
         FROM transactions ORDER BY trade_date, id",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .iter()
        .map(|row| {
            let trade_date: String = row.get("trade_date");
            let recurring_month: Option<String> = row.get("recurring_month");
            Transaction {
                id: row.get("id"),
                instrument_id: row.get("instrument_id"),
                kind: row.get("kind"),
                trade_date: trade_date.parse().expect("YYYY-MM-DD"),
                unit_price: row.get("unit_price"),
                quantity: row.get("quantity"),
                fee: row.get("fee"),
                note: row.get("note"),
                recurring_id: row.get("recurring_id"),
                recurring_month: recurring_month.map(|s| s.parse().expect("YYYY-MM-DD")),
            }
        })
        .collect())
}

#[allow(clippy::too_many_arguments)]
pub async fn insert_transaction(
    pool: &PgPool,
    instrument_id: i64,
    kind: &str,
    trade_date: Date,
    unit_price: f64,
    quantity: f64,
    fee: f64,
    note: &str,
    recurring_id: Option<i64>,
    recurring_month: Option<Date>,
) -> Result<i64, sqlx::Error> {
    let row = sqlx::query(
        "INSERT INTO transactions \
         (instrument_id, kind, trade_date, unit_price, quantity, fee, note, recurring_id, recurring_month) \
         VALUES ($1, $2, $3::date, $4::numeric, $5::numeric, $6::numeric, $7, $8, $9::date) RETURNING id",
    )
    .bind(instrument_id)
    .bind(kind)
    .bind(dstr(trade_date))
    .bind(n(unit_price))
    .bind(n(quantity))
    .bind(n(fee))
    .bind(note)
    .bind(recurring_id)
    .bind(recurring_month.map(dstr))
    .fetch_one(pool)
    .await?;
    Ok(row.get("id"))
}

pub async fn delete_transaction(pool: &PgPool, id: i64) -> Result<u64, sqlx::Error> {
    let result = sqlx::query("DELETE FROM transactions WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(result.rows_affected())
}

pub async fn list_cash(pool: &PgPool) -> Result<Vec<CashTransaction>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT id, currency, to_char(entry_date, 'YYYY-MM-DD') AS entry_date, \
         amount::float8 AS amount, note FROM cash_transactions ORDER BY entry_date, id",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .iter()
        .map(|row| {
            let entry_date: String = row.get("entry_date");
            CashTransaction {
                id: row.get("id"),
                currency: row.get("currency"),
                entry_date: entry_date.parse().expect("YYYY-MM-DD"),
                amount: row.get("amount"),
                note: row.get("note"),
            }
        })
        .collect())
}

pub async fn insert_cash(
    pool: &PgPool,
    currency: &str,
    entry_date: Date,
    amount: f64,
    note: &str,
) -> Result<i64, sqlx::Error> {
    let row = sqlx::query(
        "INSERT INTO cash_transactions (currency, entry_date, amount, note) \
         VALUES ($1, $2::date, $3::numeric, $4) RETURNING id",
    )
    .bind(currency)
    .bind(dstr(entry_date))
    .bind(n(amount))
    .bind(note)
    .fetch_one(pool)
    .await?;
    Ok(row.get("id"))
}

pub async fn delete_cash(pool: &PgPool, id: i64) -> Result<u64, sqlx::Error> {
    let result = sqlx::query("DELETE FROM cash_transactions WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(result.rows_affected())
}

pub async fn list_recurring(pool: &PgPool) -> Result<Vec<RecurringPurchase>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT id, instrument_id, amount::float8 AS amount, day_of_month, \
         to_char(start_month, 'YYYY-MM-DD') AS start_month, \
         to_char(end_month, 'YYYY-MM-DD') AS end_month \
         FROM recurring_purchases ORDER BY id",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .iter()
        .map(|row| {
            let start_month: String = row.get("start_month");
            let end_month: Option<String> = row.get("end_month");
            RecurringPurchase {
                id: row.get("id"),
                instrument_id: row.get("instrument_id"),
                amount: row.get("amount"),
                day_of_month: row.get("day_of_month"),
                start_month: start_month.parse().expect("YYYY-MM-DD"),
                end_month: end_month.map(|s| s.parse().expect("YYYY-MM-DD")),
            }
        })
        .collect())
}

pub async fn get_recurring(
    pool: &PgPool,
    id: i64,
) -> Result<Option<RecurringPurchase>, sqlx::Error> {
    Ok(list_recurring(pool).await?.into_iter().find(|r| r.id == id))
}

pub async fn insert_recurring(
    pool: &PgPool,
    instrument_id: i64,
    amount: f64,
    day_of_month: i32,
    start_month: Date,
    end_month: Option<Date>,
) -> Result<i64, sqlx::Error> {
    let row = sqlx::query(
        "INSERT INTO recurring_purchases (instrument_id, amount, day_of_month, start_month, end_month) \
         VALUES ($1, $2::numeric, $3, $4::date, $5::date) RETURNING id",
    )
    .bind(instrument_id)
    .bind(n(amount))
    .bind(day_of_month)
    .bind(dstr(start_month))
    .bind(end_month.map(dstr))
    .fetch_one(pool)
    .await?;
    Ok(row.get("id"))
}

pub async fn delete_recurring(pool: &PgPool, id: i64) -> Result<u64, sqlx::Error> {
    // ルールを消しても買った取引は残す。定期購入との紐付けだけを外す（recurring_month も NULL にする）。
    let mut tx = pool.begin().await?;
    sqlx::query(
        "UPDATE transactions SET recurring_id = NULL, recurring_month = NULL WHERE recurring_id = $1",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    let result = sqlx::query("DELETE FROM recurring_purchases WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(result.rows_affected())
}

pub async fn earliest_activity_date(pool: &PgPool) -> Result<Option<Date>, sqlx::Error> {
    let row = sqlx::query(
        "SELECT to_char(least(\
            (SELECT min(trade_date) FROM transactions), \
            (SELECT min(entry_date) FROM cash_transactions)\
         ), 'YYYY-MM-DD') AS min_date",
    )
    .fetch_one(pool)
    .await?;
    let value: Option<String> = row.get("min_date");
    Ok(value.map(|s| s.parse().expect("YYYY-MM-DD")))
}

pub async fn earliest_transaction_date(
    pool: &PgPool,
    instrument_id: i64,
) -> Result<Option<Date>, sqlx::Error> {
    let row = sqlx::query(
        "SELECT to_char(min(trade_date), 'YYYY-MM-DD') AS min_date FROM transactions WHERE instrument_id = $1",
    )
    .bind(instrument_id)
    .fetch_one(pool)
    .await?;
    let value: Option<String> = row.get("min_date");
    Ok(value.map(|s| s.parse().expect("YYYY-MM-DD")))
}

/// スナップショットを丸ごと入れ替える（取引や現金を直したら全期間を作り直す）。
pub async fn replace_snapshots(pool: &PgPool, snapshots: &[Snapshot]) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM portfolio_snapshots")
        .execute(&mut *tx)
        .await?;
    if !snapshots.is_empty() {
        let dates: Vec<String> = snapshots.iter().map(|s| dstr(s.date)).collect();
        let cash: Vec<String> = snapshots.iter().map(|s| n(s.cash_jpy)).collect();
        let securities: Vec<String> = snapshots.iter().map(|s| n(s.securities_jpy)).collect();
        let total: Vec<String> = snapshots.iter().map(|s| n(s.total_jpy)).collect();
        sqlx::query(
            "INSERT INTO portfolio_snapshots (snapshot_date, cash_jpy, securities_jpy, total_jpy) \
             SELECT t.d::date, t.c::numeric, t.s::numeric, t.t::numeric \
             FROM unnest($1::text[], $2::text[], $3::text[], $4::text[]) AS t(d, c, s, t)",
        )
        .bind(&dates)
        .bind(&cash)
        .bind(&securities)
        .bind(&total)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await
}

pub async fn list_snapshots(pool: &PgPool) -> Result<Vec<Snapshot>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT to_char(snapshot_date, 'YYYY-MM-DD') AS snapshot_date, \
         cash_jpy::float8 AS cash_jpy, securities_jpy::float8 AS securities_jpy, \
         total_jpy::float8 AS total_jpy \
         FROM portfolio_snapshots ORDER BY snapshot_date",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .iter()
        .map(|row| {
            let date: String = row.get("snapshot_date");
            Snapshot {
                date: date.parse().expect("YYYY-MM-DD"),
                cash_jpy: row.get("cash_jpy"),
                securities_jpy: row.get("securities_jpy"),
                total_jpy: row.get("total_jpy"),
            }
        })
        .collect())
}

/// 定期購入の取引が既にあるか（recurring_id と月で一意）。
pub async fn recurring_transaction_exists(
    pool: &PgPool,
    recurring_id: i64,
    month: Date,
) -> Result<bool, sqlx::Error> {
    let row = sqlx::query(
        "SELECT EXISTS(SELECT 1 FROM transactions WHERE recurring_id = $1 AND recurring_month = $2::date) AS found",
    )
    .bind(recurring_id)
    .bind(dstr(month))
    .fetch_one(pool)
    .await?;
    Ok(row.get("found"))
}
