//! HTTP API。dashboard の「資産」画面が同じ Origin の `/portfolio/api/` から呼ぶ
//! （Gateway が `/api/` に書き換える）。

use crate::batch::{self, Sources, days_ago, today_jst};
use crate::store::{self, Instrument};
use crate::valuation;
use axum::{
    Json, Router,
    extract::{Path, Query, Request, State},
    http::{HeaderMap, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use jiff::civil::Date;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::PgPool;
use std::sync::Arc;
use tracing::error;

#[derive(Clone)]
pub struct AppState {
    pub pool: PgPool,
    pub sources: Arc<Sources>,
}

#[derive(Debug)]
pub struct ApiError(StatusCode, String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

impl From<sqlx::Error> for ApiError {
    fn from(error: sqlx::Error) -> Self {
        error!(%error, "database error");
        Self(
            StatusCode::SERVICE_UNAVAILABLE,
            "データベースに接続できませんでした".into(),
        )
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(error: anyhow::Error) -> Self {
        // 上流の応答や URL などの詳細は返さず、ログにだけ残す。
        error!(%error, "upstream error");
        Self(StatusCode::BAD_GATEWAY, "取得できませんでした".into())
    }
}

fn bad_request(message: impl Into<String>) -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, message.into())
}

fn not_found(message: impl Into<String>) -> ApiError {
    ApiError(StatusCode::NOT_FOUND, message.into())
}

type ApiResult<T> = Result<T, ApiError>;

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(|| async { "ok" }))
        .route("/api/portfolio", get(get_portfolio))
        .route(
            "/api/instruments",
            get(list_instruments).post(create_instrument),
        )
        .route(
            "/api/instruments/{id}",
            axum::routing::delete(delete_instrument),
        )
        .route(
            "/api/transactions",
            get(list_transactions).post(create_transaction),
        )
        .route(
            "/api/transactions/{id}",
            axum::routing::delete(delete_transaction),
        )
        .route("/api/cash", get(list_cash).post(create_cash))
        .route("/api/cash/{id}", axum::routing::delete(delete_cash))
        .route("/api/recurring", get(list_recurring).post(create_recurring))
        .route(
            "/api/recurring/{id}",
            axum::routing::delete(delete_recurring),
        )
        .layer(middleware::from_fn(protect))
        .with_state(state)
}

/// 状態を変える要求は、同じ Origin の画面から、専用のヘッダーと JSON を付けたものだけ受け付ける。
async fn protect(request: Request, next: Next) -> Response {
    let method = request.method().clone();
    if method != Method::GET && method != Method::HEAD {
        let headers = request.headers();
        if !same_origin(headers) {
            return ApiError(
                StatusCode::FORBIDDEN,
                "別のサイトからの操作は許可されていません".into(),
            )
            .into_response();
        }
        let json_body = headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| {
                v.split(';')
                    .next()
                    .is_some_and(|m| m.trim().eq_ignore_ascii_case("application/json"))
            });
        let marked = headers
            .get("x-requested-with")
            .and_then(|v| v.to_str().ok())
            == Some("portfolio");
        if !marked || (method != Method::DELETE && !json_body) {
            return ApiError(StatusCode::FORBIDDEN, "操作用ヘッダーが必要です".into())
                .into_response();
        }
    }
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    response
}

fn same_origin(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(header::ORIGIN) else {
        return true;
    };
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok());
    let Ok(origin) = origin.to_str().map(url::Url::parse) else {
        return false;
    };
    let Ok(origin) = origin else { return false };
    let origin_host = match (origin.host_str(), origin.port()) {
        (Some(h), Some(p)) => format!("{h}:{p}"),
        (Some(h), None) => h.to_string(),
        _ => return false,
    };
    matches!(origin.scheme(), "http" | "https")
        && origin.path() == "/"
        && Some(origin_host.as_str()) == host
}

fn valid_symbol(symbol: &str) -> bool {
    !symbol.is_empty()
        && symbol.len() <= 20
        && symbol
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'^' | b'='))
}

fn month_first(value: &str) -> Result<Date, String> {
    let trimmed = value.trim();
    let date = if trimmed.len() == 7 {
        format!("{trimmed}-01")
    } else {
        trimmed.to_string()
    };
    let date = store::parse_date(&date)?;
    Ok(date.first_of_month())
}

fn round6(value: f64) -> f64 {
    (value * 1_000_000.0).round() / 1_000_000.0
}

// ---------- ポートフォリオ ----------

#[derive(Deserialize)]
struct PortfolioQuery {
    currency: Option<String>,
    period: Option<String>,
}

#[derive(Serialize)]
struct SeriesPoint {
    date: String,
    total: f64,
    cash: f64,
    securities: f64,
}

#[derive(Serialize)]
struct Holding {
    instrument_id: i64,
    name: String,
    kind: String,
    source_code: String,
    currency: String,
    quantity: f64,
    avg_cost: f64,
    price: f64,
    price_date: Option<String>,
    value: f64,
    cost: f64,
    pnl: f64,
    pnl_pct: f64,
}

#[derive(Serialize)]
struct CashBalance {
    currency: String,
    amount: f64,
    value: f64,
}

#[derive(Serialize)]
struct Summary {
    total: f64,
    cash: f64,
    securities: f64,
    cost: f64,
    pnl: f64,
}

fn fx_at(fx: &[(Date, f64)], date: Date) -> Option<f64> {
    valuation::value_at(fx, date).filter(|rate| *rate > 0.0)
}

fn convert(amount: f64, from: &str, to: &str, fx: &[(Date, f64)], date: Date) -> Option<f64> {
    if from == to {
        return Some(amount);
    }
    let rate = fx_at(fx, date)?;
    Some(if from == "USD" && to == "JPY" {
        amount * rate
    } else {
        amount / rate
    })
}

fn price_at(series: &[(Date, f64)], date: Date) -> Option<(Date, f64)> {
    if series.is_empty() {
        return None;
    }
    let idx = series.partition_point(|(d, _)| *d <= date);
    if idx == 0 {
        Some(series[0])
    } else {
        Some(series[idx - 1])
    }
}

async fn get_portfolio(
    State(state): State<AppState>,
    Query(query): Query<PortfolioQuery>,
) -> ApiResult<Json<serde_json::Value>> {
    let currency = query.currency.unwrap_or_else(|| "JPY".into());
    if currency != "JPY" && currency != "USD" {
        return Err(bad_request("currency は JPY か USD です"));
    }
    let period = query.period.unwrap_or_else(|| "1y".into());
    let days = match period.as_str() {
        "1m" => Some(30),
        "3m" => Some(91),
        "6m" => Some(182),
        "1y" => Some(365),
        "3y" => Some(1095),
        "all" => None,
        _ => {
            return Err(bad_request(
                "period は 1m・3m・6m・1y・3y・all のどれかです",
            ));
        }
    };

    let snapshots = store::list_snapshots(&state.pool).await?;
    let instruments = store::list_instruments(&state.pool).await?;
    let transactions = store::list_transactions(&state.pool).await?;
    let splits = store::all_splits(&state.pool).await?;
    let prices = store::all_prices(&state.pool).await?;
    let cash = store::list_cash(&state.pool).await?;
    let fx = store::fx_rates(&state.pool, batch::FX_PAIR).await?;

    let today = today_jst();
    let as_of = snapshots.last().map(|s| s.date).unwrap_or(today);
    if currency == "USD" && !snapshots.is_empty() && fx.is_empty() {
        return Err(ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "為替レートがまだありません。しばらくしてから確認してください".into(),
        ));
    }

    // グラフの系列。期間で絞り、多すぎるときは等間隔に間引く。
    let from = days.map(|d| days_ago(as_of, d));
    let filtered: Vec<_> = snapshots
        .iter()
        .filter(|s| from.is_none_or(|f| s.date >= f))
        .collect();
    let step = if filtered.len() > 800 {
        filtered.len().div_ceil(800)
    } else {
        1
    };
    let mut series = Vec::new();
    for (index, snapshot) in filtered.iter().enumerate() {
        let keep = index % step == 0 || index + 1 == filtered.len();
        if !keep {
            continue;
        }
        let convert_snapshot = |value: f64| -> ApiResult<f64> {
            if currency == "JPY" {
                Ok(valuation::round2(value))
            } else {
                let rate = fx_at(&fx, snapshot.date).ok_or_else(|| {
                    ApiError(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "為替レートがありません".into(),
                    )
                })?;
                Ok(valuation::round2(value / rate))
            }
        };
        series.push(SeriesPoint {
            date: snapshot.date.to_string(),
            total: convert_snapshot(snapshot.total_jpy)?,
            cash: convert_snapshot(snapshot.cash_jpy)?,
            securities: convert_snapshot(snapshot.securities_jpy)?,
        });
    }

    // 今の保有。
    let holdings_state = valuation::holdings_at(&transactions, &splits, as_of);
    let mut holdings = Vec::new();
    for instrument in &instruments {
        let Some(&(quantity, cost_native)) = holdings_state.get(&instrument.id) else {
            continue;
        };
        if quantity <= 1e-6 {
            continue;
        }
        let empty = Vec::new();
        let price_series = prices.get(&instrument.id).unwrap_or(&empty);
        let Some((price_date, price)) = price_at(price_series, as_of) else {
            continue;
        };
        let value_native = quantity * price;
        let Some(value) = convert(value_native, &instrument.currency, &currency, &fx, as_of) else {
            return Err(ApiError(
                StatusCode::SERVICE_UNAVAILABLE,
                "為替レートがありません".into(),
            ));
        };
        let Some(cost) = convert(cost_native, &instrument.currency, &currency, &fx, as_of) else {
            return Err(ApiError(
                StatusCode::SERVICE_UNAVAILABLE,
                "為替レートがありません".into(),
            ));
        };
        let pnl = value - cost;
        holdings.push(Holding {
            instrument_id: instrument.id,
            name: instrument.name.clone(),
            kind: instrument.kind.clone(),
            source_code: instrument.source_code.clone(),
            currency: instrument.currency.clone(),
            quantity,
            avg_cost: if quantity > 0.0 {
                cost_native / quantity
            } else {
                0.0
            },
            price,
            price_date: Some(price_date.to_string()),
            value: valuation::round2(value),
            cost: valuation::round2(cost),
            pnl: valuation::round2(pnl),
            pnl_pct: if cost > 0.0 { pnl / cost } else { 0.0 },
        });
    }
    holdings.sort_by(|a, b| {
        b.value
            .partial_cmp(&a.value)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    // 現金の残高（通貨ごと）。
    let mut cash_amounts: std::collections::BTreeMap<String, f64> =
        std::collections::BTreeMap::new();
    for entry in &cash {
        *cash_amounts.entry(entry.currency.clone()).or_insert(0.0) += entry.amount;
    }
    let mut cash_balances = Vec::new();
    for (cash_currency, amount) in cash_amounts {
        if amount.abs() < 0.005 {
            continue;
        }
        let Some(value) = convert(amount, &cash_currency, &currency, &fx, as_of) else {
            return Err(ApiError(
                StatusCode::SERVICE_UNAVAILABLE,
                "為替レートがありません".into(),
            ));
        };
        cash_balances.push(CashBalance {
            currency: cash_currency,
            amount: valuation::round2(amount),
            value: valuation::round2(value),
        });
    }

    let latest = snapshots.last();
    let convert_total = |value: f64| -> ApiResult<f64> {
        if currency == "JPY" {
            Ok(valuation::round2(value))
        } else if let Some(snapshot) = latest {
            let rate = fx_at(&fx, snapshot.date).ok_or_else(|| {
                ApiError(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "為替レートがありません".into(),
                )
            })?;
            Ok(valuation::round2(value / rate))
        } else {
            Ok(0.0)
        }
    };
    let total = match latest {
        Some(s) => convert_total(s.total_jpy)?,
        None => 0.0,
    };
    let cash_total = match latest {
        Some(s) => convert_total(s.cash_jpy)?,
        None => 0.0,
    };
    let securities_total = match latest {
        Some(s) => convert_total(s.securities_jpy)?,
        None => 0.0,
    };
    let cost_total = valuation::round2(holdings.iter().map(|h| h.cost).sum());
    let summary = Summary {
        total,
        cash: cash_total,
        securities: securities_total,
        cost: cost_total,
        pnl: valuation::round2(securities_total - cost_total),
    };

    Ok(Json(json!({
        "currency": currency,
        "as_of": as_of.to_string(),
        "summary": summary,
        "cash_balances": cash_balances,
        "holdings": holdings,
        "series": series,
    })))
}

// ---------- 銘柄 ----------

#[derive(Serialize)]
struct InstrumentView {
    id: i64,
    kind: String,
    name: String,
    source: String,
    source_code: String,
    currency: String,
    price: Option<f64>,
    price_date: Option<String>,
    transaction_count: i64,
}

async fn instrument_views(pool: &PgPool) -> ApiResult<Vec<InstrumentView>> {
    let instruments = store::list_instruments(pool).await?;
    let prices = store::all_prices(pool).await?;
    let mut views = Vec::new();
    for instrument in instruments {
        let latest = prices
            .get(&instrument.id)
            .and_then(|series| series.last())
            .copied();
        let count = store::count_transactions(pool, instrument.id).await?;
        views.push(InstrumentView {
            id: instrument.id,
            kind: instrument.kind,
            name: instrument.name,
            source: instrument.source,
            source_code: instrument.source_code,
            currency: instrument.currency,
            price: latest.map(|(_, p)| p),
            price_date: latest.map(|(d, _)| d.to_string()),
            transaction_count: count,
        });
    }
    Ok(views)
}

async fn list_instruments(State(state): State<AppState>) -> ApiResult<Json<serde_json::Value>> {
    let items = instrument_views(&state.pool).await?;
    Ok(Json(json!({ "items": items })))
}

#[derive(Deserialize)]
struct CreateInstrument {
    kind: String,
    code: String,
    /// 投信の取得元（`mufg` か `rakuten`）。省略時は `mufg`。
    source: Option<String>,
    /// 投信の表示名。楽天投信は CSV に名前が無いので、指定が無ければコードを使う。
    name: Option<String>,
}

async fn create_instrument(
    State(state): State<AppState>,
    Json(body): Json<CreateInstrument>,
) -> ApiResult<(StatusCode, Json<serde_json::Value>)> {
    let code = body.code.trim().to_string();
    let today = today_jst();
    let instrument = match body.kind.as_str() {
        "stock" => {
            let symbol = code.to_ascii_uppercase();
            if !valid_symbol(&symbol) {
                return Err(bad_request(
                    "株式のコードは Yahoo Finance のシンボル（例: 7203.T、AAPL）で入力してください",
                ));
            }
            let from = days_ago(today, 3650);
            let chart = state
                .sources
                .yahoo
                .fetch_from(&symbol, from)
                .await
                .map_err(|e| {
                    error!(%e, symbol = %symbol, "yahoo fetch failed");
                    bad_request("銘柄を取得できませんでした。しばらくしてから確認してください")
                })?;
            if chart.bars.is_empty() {
                return Err(bad_request(
                    "価格が見つかりません。シンボルを確認してください",
                ));
            }
            if chart.currency != "JPY" && chart.currency != "USD" {
                return Err(bad_request(format!(
                    "対応していない通貨です: {}",
                    chart.currency
                )));
            }
            let name: String = chart
                .name
                .unwrap_or_else(|| symbol.clone())
                .chars()
                .take(200)
                .collect();
            let name = if name.trim().is_empty() {
                symbol.clone()
            } else {
                name.trim().to_string()
            };
            let id = insert_instrument_or_conflict(
                &state.pool,
                "stock",
                &name,
                "yahoo",
                &symbol,
                &chart.currency,
            )
            .await?;
            let bars: Vec<(Date, f64)> = chart.bars.iter().map(|b| (b.date, b.close)).collect();
            store::upsert_prices(&state.pool, id, &bars).await?;
            let splits: Vec<(Date, f64)> = chart.splits.iter().map(|s| (s.date, s.ratio)).collect();
            store::upsert_splits(&state.pool, id, &splits).await?;
            let _ = batch::ensure_fx(&state.pool, &state.sources.yahoo, from).await;
            id
        }
        "fund" => {
            if code.len() != 6 || !code.bytes().all(|b| b.is_ascii_digit()) {
                return Err(bad_request(
                    "投資信託のコードは 6 桁の数字（例: 252634、100033）で入力してください",
                ));
            }
            let source = body.source.as_deref().unwrap_or("mufg");
            let (source, name, bars) = match source {
                "mufg" => {
                    let fund = state.sources.mufg.fetch(&code).await.map_err(|e| {
                        error!(%e, code = %code, source = "mufg", "fund fetch failed");
                        bad_request("基準価額を取得できませんでした。コードを確認してください")
                    })?;
                    ("mufg", fund.name, fund.bars)
                }
                "rakuten" => {
                    let fund = state.sources.rakuten.fetch(&code).await.map_err(|e| {
                        error!(%e, code = %code, source = "rakuten", "fund fetch failed");
                        bad_request("基準価額を取得できませんでした。コードを確認してください")
                    })?;
                    let name = body
                        .name
                        .as_deref()
                        .map(str::trim)
                        .filter(|name| !name.is_empty())
                        .unwrap_or(&code)
                        .chars()
                        .take(200)
                        .collect::<String>();
                    ("rakuten", name, fund.bars)
                }
                other => {
                    return Err(bad_request(format!(
                        "投資信託の取得元は mufg か rakuten です: {other}"
                    )));
                }
            };
            let id =
                insert_instrument_or_conflict(&state.pool, "fund", &name, source, &code, "JPY")
                    .await?;
            store::upsert_prices(&state.pool, id, &bars).await?;
            let from = days_ago(today, 3650);
            let _ = batch::ensure_fx(&state.pool, &state.sources.yahoo, from).await;
            id
        }
        _ => return Err(bad_request("kind は stock か fund です")),
    };
    batch::recompute_snapshots(&state.pool).await?;
    let view = instrument_views(&state.pool)
        .await?
        .into_iter()
        .find(|v| v.id == instrument)
        .expect("作った銘柄");
    Ok((StatusCode::CREATED, Json(json!(view))))
}

async fn insert_instrument_or_conflict(
    pool: &PgPool,
    kind: &str,
    name: &str,
    source: &str,
    source_code: &str,
    currency: &str,
) -> ApiResult<i64> {
    match store::insert_instrument(pool, kind, name, source, source_code, currency).await {
        Ok(id) => Ok(id),
        Err(sqlx::Error::Database(db)) if db.code().as_deref() == Some("23505") => {
            Err(ApiError(StatusCode::CONFLICT, "登録済みの銘柄です".into()))
        }
        Err(error) => Err(error.into()),
    }
}

async fn delete_instrument(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> ApiResult<StatusCode> {
    let Some(_) = store::get_instrument(&state.pool, id).await? else {
        return Err(not_found("銘柄が見つかりません"));
    };
    if store::count_transactions(&state.pool, id).await? > 0 {
        return Err(ApiError(
            StatusCode::CONFLICT,
            "取引がある銘柄は削除できません".into(),
        ));
    }
    store::delete_instrument(&state.pool, id).await?;
    batch::recompute_snapshots(&state.pool).await?;
    Ok(StatusCode::NO_CONTENT)
}

// ---------- 売買 ----------

#[derive(Deserialize)]
struct CreateTransaction {
    instrument_id: i64,
    kind: String,
    trade_date: String,
    unit_price: Option<f64>,
    quantity: Option<f64>,
    amount: Option<f64>,
    fee: Option<f64>,
    note: Option<String>,
}

fn positive(value: f64, label: &str) -> ApiResult<f64> {
    if !value.is_finite() || value <= 0.0 {
        return Err(bad_request(format!(
            "{label}は 0 より大きい数を入力してください"
        )));
    }
    Ok(value)
}

async fn list_transactions(State(state): State<AppState>) -> ApiResult<Json<serde_json::Value>> {
    let instruments = store::list_instruments(&state.pool).await?;
    let by_id: std::collections::HashMap<i64, Instrument> =
        instruments.into_iter().map(|i| (i.id, i)).collect();
    let transactions = store::list_transactions(&state.pool).await?;
    let mut items: Vec<serde_json::Value> = transactions
        .iter()
        .rev()
        .map(|t| {
            let instrument = by_id.get(&t.instrument_id);
            json!({
                "id": t.id,
                "instrument_id": t.instrument_id,
                "instrument_name": instrument.map(|i| i.name.clone()),
                "instrument_kind": instrument.map(|i| i.kind.clone()),
                "instrument_currency": instrument.map(|i| i.currency.clone()),
                "kind": t.kind,
                "trade_date": t.trade_date.to_string(),
                "unit_price": t.unit_price,
                "quantity": t.quantity,
                "fee": t.fee,
                "note": t.note,
                "recurring_id": t.recurring_id,
                "amount": valuation::round2(t.unit_price * t.quantity + t.fee),
            })
        })
        .collect();
    items.truncate(200);
    Ok(Json(json!({ "items": items })))
}

async fn create_transaction(
    State(state): State<AppState>,
    Json(body): Json<CreateTransaction>,
) -> ApiResult<(StatusCode, Json<serde_json::Value>)> {
    let today = today_jst();
    let trade_date = store::parse_date(&body.trade_date).map_err(bad_request)?;
    if trade_date > today {
        return Err(bad_request("未来の日付は登録できません"));
    }
    if body.kind != "buy" && body.kind != "sell" {
        return Err(bad_request("kind は buy か sell です"));
    }
    let fee = body.fee.unwrap_or(0.0);
    if !fee.is_finite() || fee < 0.0 {
        return Err(bad_request("手数料は 0 以上の数を入力してください"));
    }
    let note = body.note.unwrap_or_default().trim().to_string();
    if note.chars().count() > 200 {
        return Err(bad_request("メモは 200 文字以内で入力してください"));
    }
    let Some(instrument) = store::get_instrument(&state.pool, body.instrument_id).await? else {
        return Err(not_found("銘柄が見つかりません"));
    };

    // 過去の日付の取引を足したときは、その日までの株価・為替を取りに行く。
    if instrument.kind == "stock" {
        batch::ensure_stock_history(&state.pool, &state.sources.yahoo, &instrument, trade_date)
            .await?;
    }
    let fx_result = batch::ensure_fx(&state.pool, &state.sources.yahoo, trade_date).await;
    if instrument.currency == "USD" {
        fx_result?;
    }

    let prices = store::prices_for_instrument(&state.pool, instrument.id).await?;
    let unit_price = match body.unit_price {
        Some(price) => positive(price, "単価")?,
        None => {
            let index = prices.partition_point(|(d, _)| *d < trade_date);
            // 買いはその日か翌営業日の価格を使う（まだ発表されていなければ登録しない）。
            // 売りは価格が分からなくても数量で記録できるよう、直前の価格を使う。
            let price = prices
                .get(index)
                .or_else(|| (body.kind == "sell").then(|| prices.last()).flatten())
                .map(|(_, price)| *price);
            let Some(price) = price else {
                return Err(bad_request(
                    "その日の基準価額・株価がまだありません。発表後に登録するか、単価を入力してください",
                ));
            };
            price
        }
    };
    let quantity = match (body.quantity, body.amount) {
        (Some(quantity), _) => positive(quantity, "数量")?,
        (None, Some(amount)) => {
            let amount = positive(amount, "金額")?;
            round6(amount / unit_price)
        }
        (None, None) => {
            return Err(bad_request("数量か金額のどちらかを入力してください"));
        }
    };
    if quantity <= 0.0 {
        return Err(bad_request("数量は 0 より大きい値にしてください"));
    }

    if body.kind == "sell" {
        let transactions = store::list_transactions(&state.pool).await?;
        let splits = store::all_splits(&state.pool).await?;
        let empty = Vec::new();
        let instrument_splits = splits.get(&instrument.id).unwrap_or(&empty);
        let existing: Vec<_> = transactions
            .into_iter()
            .filter(|t| t.instrument_id == instrument.id)
            .collect();
        let held = valuation::quantity_at(&existing, instrument.id, instrument_splits, trade_date);
        if quantity > held + 1e-6 {
            return Err(bad_request(format!(
                "保有数（{held:.4}）を超えて売却できません"
            )));
        }
    }

    let id = store::insert_transaction(
        &state.pool,
        instrument.id,
        &body.kind,
        trade_date,
        unit_price,
        quantity,
        fee,
        &note,
        None,
        None,
    )
    .await?;
    batch::recompute_snapshots(&state.pool).await?;
    Ok((StatusCode::CREATED, Json(json!({ "id": id }))))
}

async fn delete_transaction(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> ApiResult<StatusCode> {
    if store::delete_transaction(&state.pool, id).await? == 0 {
        return Err(not_found("取引が見つかりません"));
    }
    batch::recompute_snapshots(&state.pool).await?;
    Ok(StatusCode::NO_CONTENT)
}

// ---------- 現金 ----------

#[derive(Deserialize)]
struct CreateCash {
    currency: String,
    entry_date: String,
    amount: f64,
    note: Option<String>,
}

async fn list_cash(State(state): State<AppState>) -> ApiResult<Json<serde_json::Value>> {
    let cash = store::list_cash(&state.pool).await?;
    let mut amounts: std::collections::BTreeMap<String, f64> = std::collections::BTreeMap::new();
    for entry in &cash {
        *amounts.entry(entry.currency.clone()).or_insert(0.0) += entry.amount;
    }
    let balances: Vec<_> = amounts
        .into_iter()
        .map(|(currency, amount)| json!({ "currency": currency, "amount": valuation::round2(amount) }))
        .collect();
    let items: Vec<_> = cash
        .iter()
        .rev()
        .map(|c| {
            json!({
                "id": c.id,
                "currency": c.currency,
                "entry_date": c.entry_date.to_string(),
                "amount": c.amount,
                "note": c.note,
            })
        })
        .collect();
    Ok(Json(json!({ "balances": balances, "items": items })))
}

async fn create_cash(
    State(state): State<AppState>,
    Json(body): Json<CreateCash>,
) -> ApiResult<(StatusCode, Json<serde_json::Value>)> {
    if body.currency != "JPY" && body.currency != "USD" {
        return Err(bad_request("currency は JPY か USD です"));
    }
    let entry_date = store::parse_date(&body.entry_date).map_err(bad_request)?;
    if entry_date > today_jst() {
        return Err(bad_request("未来の日付は登録できません"));
    }
    if !body.amount.is_finite() || body.amount == 0.0 {
        return Err(bad_request("金額は 0 以外の数を入力してください"));
    }
    let note = body.note.unwrap_or_default().trim().to_string();
    if note.chars().count() > 200 {
        return Err(bad_request("メモは 200 文字以内で入力してください"));
    }
    let fx_result = batch::ensure_fx(&state.pool, &state.sources.yahoo, entry_date).await;
    if body.currency == "USD" {
        fx_result?;
    }
    let id =
        store::insert_cash(&state.pool, &body.currency, entry_date, body.amount, &note).await?;
    batch::recompute_snapshots(&state.pool).await?;
    Ok((StatusCode::CREATED, Json(json!({ "id": id }))))
}

async fn delete_cash(State(state): State<AppState>, Path(id): Path<i64>) -> ApiResult<StatusCode> {
    if store::delete_cash(&state.pool, id).await? == 0 {
        return Err(not_found("入出金が見つかりません"));
    }
    batch::recompute_snapshots(&state.pool).await?;
    Ok(StatusCode::NO_CONTENT)
}

// ---------- 定期購入 ----------

#[derive(Deserialize)]
struct CreateRecurring {
    instrument_id: i64,
    amount: f64,
    day_of_month: i32,
    start_month: String,
    end_month: Option<String>,
}

async fn list_recurring(State(state): State<AppState>) -> ApiResult<Json<serde_json::Value>> {
    let instruments = store::list_instruments(&state.pool).await?;
    let by_id: std::collections::HashMap<i64, Instrument> =
        instruments.into_iter().map(|i| (i.id, i)).collect();
    let rules = store::list_recurring(&state.pool).await?;
    let items: Vec<_> = rules
        .iter()
        .map(|r| {
            json!({
                "id": r.id,
                "instrument_id": r.instrument_id,
                "instrument_name": by_id.get(&r.instrument_id).map(|i| i.name.clone()),
                "amount": r.amount,
                "day_of_month": r.day_of_month,
                "start_month": r.start_month.to_string(),
                "end_month": r.end_month.map(|d| d.to_string()),
            })
        })
        .collect();
    Ok(Json(json!({ "items": items })))
}

async fn create_recurring(
    State(state): State<AppState>,
    Json(body): Json<CreateRecurring>,
) -> ApiResult<(StatusCode, Json<serde_json::Value>)> {
    let Some(instrument) = store::get_instrument(&state.pool, body.instrument_id).await? else {
        return Err(not_found("銘柄が見つかりません"));
    };
    if instrument.kind != "fund" {
        return Err(bad_request("定期購入は投資信託にだけ登録できます"));
    }
    let amount = positive(body.amount, "金額")?;
    if !(0..=31).contains(&body.day_of_month) {
        return Err(bad_request("購入日は 1〜31、または 0（月末）です"));
    }
    let start_month = month_first(&body.start_month).map_err(bad_request)?;
    let end_month = match body.end_month.as_deref().map(str::trim) {
        Some(value) if !value.is_empty() => Some(month_first(value).map_err(bad_request)?),
        _ => None,
    };
    if let Some(end) = end_month
        && end < start_month
    {
        return Err(bad_request("終了月は開始月より後にしてください"));
    }
    let id = store::insert_recurring(
        &state.pool,
        instrument.id,
        amount,
        body.day_of_month,
        start_month,
        end_month,
    )
    .await?;
    let created = batch::materialize_recurring(&state.pool, today_jst()).await?;
    batch::recompute_snapshots(&state.pool).await?;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "id": id, "created": created })),
    ))
}

async fn delete_recurring(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> ApiResult<StatusCode> {
    if store::delete_recurring(&state.pool, id).await? == 0 {
        return Err(not_found("定期購入が見つかりません"));
    }
    batch::recompute_snapshots(&state.pool).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_symbols() {
        assert!(valid_symbol("7203.T"));
        assert!(valid_symbol("BRK-B"));
        assert!(valid_symbol("^N225"));
        assert!(valid_symbol("JPY=X"));
        assert!(!valid_symbol(""));
        assert!(!valid_symbol("7203/../../x"));
    }

    use axum::body::Body;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    fn app() -> Router {
        Router::new()
            .route(
                "/x",
                get(|| async { "ok" })
                    .post(|| async { "ok" })
                    .delete(|| async { "ok" }),
            )
            .layer(middleware::from_fn(protect))
    }

    fn request(method: Method, headers: &[(&str, &str)]) -> axum::http::Request<Body> {
        let mut builder = axum::http::Request::builder()
            .method(method)
            .uri("/x")
            .header(header::HOST, "portfolio.example");
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        builder.body(Body::empty()).unwrap()
    }

    async fn send(
        method: Method,
        headers: &[(&str, &str)],
    ) -> (StatusCode, String, Option<String>) {
        let response = app().oneshot(request(method, headers)).await.unwrap();
        let status = response.status();
        let cache = response
            .headers()
            .get(header::CACHE_CONTROL)
            .map(|v| v.to_str().unwrap().to_string());
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8_lossy(&body).into_owned(), cache)
    }

    #[tokio::test]
    async fn protect_allows_same_origin_json_requests() {
        let (status, body, cache) = send(
            Method::POST,
            &[
                ("Origin", "https://portfolio.example"),
                ("X-Requested-With", "portfolio"),
                ("Content-Type", "application/json; charset=utf-8"),
            ],
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "ok");
        assert_eq!(cache.as_deref(), Some("no-store"));

        let (status, _, _) = send(
            Method::POST,
            &[
                ("Origin", "https://portfolio.example/"),
                ("X-Requested-With", "portfolio"),
                ("Content-Type", "Application/JSON ; charset=utf-8"),
            ],
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let (status, _, _) = send(
            Method::DELETE,
            &[
                ("Origin", "https://portfolio.example"),
                ("X-Requested-With", "portfolio"),
            ],
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        assert_eq!(send(Method::GET, &[]).await.0, StatusCode::OK);
        assert_eq!(send(Method::HEAD, &[]).await.0, StatusCode::OK);
    }

    #[tokio::test]
    async fn protect_rejects_cross_site_and_unmarked_requests() {
        let (status, body, _) = send(
            Method::POST,
            &[
                ("Origin", "https://evil.example"),
                ("X-Requested-With", "portfolio"),
                ("Content-Type", "application/json"),
            ],
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(
            body.contains("別のサイトからの操作は許可されていません"),
            "{body}"
        );

        for headers in [
            vec![],
            vec![
                ("Origin", "https://portfolio.example"),
                ("Content-Type", "application/json"),
            ],
            vec![
                ("Origin", "https://portfolio.example"),
                ("X-Requested-With", "other"),
                ("Content-Type", "application/json"),
            ],
            vec![
                ("Origin", "https://portfolio.example"),
                ("X-Requested-With", "portfolio"),
                ("Content-Type", "text/plain"),
            ],
            vec![
                ("Origin", "https://portfolio.example"),
                ("X-Requested-With", "portfolio"),
                ("Content-Type", "application/jsonx"),
            ],
        ] {
            let (status, body, _) = send(Method::POST, &headers).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{headers:?}");
            assert!(body.contains("操作用ヘッダーが必要です"), "{body}");
        }

        let (status, body, _) = send(
            Method::POST,
            &[
                ("Origin", "https://portfolio.example/extra"),
                ("X-Requested-With", "portfolio"),
                ("Content-Type", "application/json"),
            ],
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(
            body.contains("別のサイトからの操作は許可されていません"),
            "{body}"
        );

        let (status, _, _) = send(
            Method::DELETE,
            &[
                ("Origin", "https://evil.example"),
                ("X-Requested-With", "portfolio"),
            ],
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[test]
    fn same_origin_handles_ports_paths_and_missing_headers() {
        let h = |origin: Option<&str>, host: Option<&str>| {
            let mut map = HeaderMap::new();
            if let Some(origin) = origin {
                map.insert(header::ORIGIN, origin.parse().unwrap());
            }
            if let Some(host) = host {
                map.insert(header::HOST, host.parse().unwrap());
            }
            map
        };
        assert!(same_origin(&h(None, Some("p.example"))));
        assert!(same_origin(&h(
            Some("https://p.example"),
            Some("p.example")
        )));
        assert!(same_origin(&h(
            Some("http://127.0.0.1:5174"),
            Some("127.0.0.1:5174")
        )));
        assert!(!same_origin(&h(
            Some("http://127.0.0.1"),
            Some("127.0.0.1:5174")
        )));
        assert!(!same_origin(&h(Some("ftp://p.example"), Some("p.example"))));
        assert!(!same_origin(&h(
            Some("https://p.example/x"),
            Some("p.example")
        )));
        assert!(!same_origin(&h(Some("https://p.example"), None)));
        assert!(!same_origin(&h(Some("null"), Some("p.example"))));
        assert!(!same_origin(&h(Some("not a url"), Some("p.example"))));
    }

    #[test]
    fn converts_currencies_and_finds_latest_prices() {
        let d = |s: &str| s.parse::<Date>().unwrap();
        let fx = vec![
            (d("2026-01-01"), 150.0),
            (d("2026-01-03"), 0.0),
            (d("2026-01-05"), 160.0),
        ];
        assert_eq!(fx_at(&fx, d("2026-01-02")), Some(150.0));
        assert_eq!(fx_at(&fx, d("2026-01-04")), None);
        assert_eq!(fx_at(&fx, d("2026-01-06")), Some(160.0));
        assert_eq!(fx_at(&[], d("2026-01-01")), None);
        assert_eq!(
            convert(100.0, "JPY", "JPY", &fx, d("2026-01-02")),
            Some(100.0)
        );
        assert_eq!(
            convert(2.0, "USD", "JPY", &fx, d("2026-01-02")),
            Some(300.0)
        );
        assert_eq!(
            convert(300.0, "JPY", "USD", &fx, d("2026-01-02")),
            Some(2.0)
        );
        assert_eq!(convert(2.0, "USD", "JPY", &fx, d("2026-01-04")), None);
        let prices = vec![(d("2026-01-01"), 10.0), (d("2026-01-05"), 12.0)];
        assert_eq!(price_at(&[], d("2026-01-01")), None);
        assert_eq!(
            price_at(&prices, d("2025-12-31")),
            Some((d("2026-01-01"), 10.0))
        );
        assert_eq!(
            price_at(&prices, d("2026-01-03")),
            Some((d("2026-01-01"), 10.0))
        );
        assert_eq!(
            price_at(&prices, d("2026-01-05")),
            Some((d("2026-01-05"), 12.0))
        );
        assert_eq!(
            price_at(&prices, d("2026-02-01")),
            Some((d("2026-01-05"), 12.0))
        );
    }

    #[test]
    fn validates_symbols_and_positive_numbers() {
        assert!(valid_symbol(&"A".repeat(20)));
        assert!(!valid_symbol(&"A".repeat(21)));
        for ch in ['.', '-', '^', '='] {
            assert!(valid_symbol(&format!("A{ch}B")));
        }
        assert!(!valid_symbol("A B"));
        assert!(!valid_symbol("A/B"));
        assert!(!valid_symbol("あ"));
        assert_eq!(positive(1.0, "金額").unwrap(), 1.0);
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert_eq!(
                positive(bad, "金額").unwrap_err().0,
                StatusCode::BAD_REQUEST
            );
        }
        assert_eq!(round6(1.23456789), 1.234568);
    }

    #[tokio::test]
    async fn api_error_and_router_health_render_expected_responses() {
        let response = ApiError(StatusCode::BAD_REQUEST, "だめ".into()).into_response();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&body[..], r#"{"error":"だめ"}"#.as_bytes());

        let response = ApiError::from(anyhow::anyhow!("secret detail")).into_response();
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&body[..], r#"{"error":"取得できませんでした"}"#.as_bytes());

        let pool = PgPool::connect_lazy("postgres://user@127.0.0.1:1/db").unwrap();
        let sources = Arc::new(Sources::new(
            reqwest::Client::new(),
            "http://127.0.0.1:1".into(),
            "http://127.0.0.1:1".into(),
            "http://127.0.0.1:1".into(),
            std::time::Duration::ZERO,
        ));
        let response = router(AppState { pool, sources })
            .oneshot(
                axum::http::Request::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&body[..], b"ok");
    }

    #[test]
    fn normalizes_months() {
        assert_eq!(
            month_first("2026-01").unwrap(),
            "2026-01-01".parse().unwrap()
        );
        assert_eq!(
            month_first("2026-01-15").unwrap(),
            "2026-01-01".parse().unwrap()
        );
        assert!(month_first("2026/01").is_err());
    }
}
