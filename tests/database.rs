//! PostgreSQL を使うテスト。隔離した DB を TEST_DATABASE_URL で渡したときだけ動く。
//! `TEST_DATABASE_URL=postgres://... cargo test -- --ignored --test-threads=1`

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use jiff::civil::Date;
use portfolio::batch::{self, FX_PAIR, Sources};
use portfolio::server::{AppState, router};
use portfolio::store;
use serde_json::{Value, json};
use sqlx::PgPool;
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt;

async fn pool() -> PgPool {
    let url = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL");
    // SAFETY: テストは --test-threads=1 で動かし、ほかのスレッドは環境変数を読まない。
    unsafe { std::env::set_var("DATABASE_URL", &url) };
    let pool = store::connect().unwrap();
    sqlx::query("DROP SCHEMA public CASCADE")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("CREATE SCHEMA public")
        .execute(&pool)
        .await
        .unwrap();
    store::migrate(&pool).await.unwrap();
    pool
}

fn app(pool: &PgPool) -> axum::Router {
    let http = batch::http_client("portfolio-test").unwrap();
    // 取得先は到達できない URL。テストでは価格・為替を先に入れて、取りに行かせない。
    let sources = Arc::new(Sources::new(
        http,
        "http://127.0.0.1:1".into(),
        "http://127.0.0.1:1".into(),
        "http://127.0.0.1:1".into(),
        Duration::ZERO,
    ));
    router(AppState {
        pool: pool.clone(),
        sources,
    })
}

fn d(s: &str) -> Date {
    s.parse().unwrap()
}

async fn call(
    app: &axum::Router,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("x-requested-with", "portfolio");
    if body.is_some() {
        request = request.header("content-type", "application/json");
    }
    let body = match body {
        Some(value) => Body::from(value.to_string()),
        None => Body::empty(),
    };
    let response = app
        .clone()
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, value)
}

#[tokio::test]
#[ignore]
async fn snapshots_and_portfolio_in_jpy_and_usd() {
    let pool = pool().await;
    let app = app(&pool);

    let id = store::insert_instrument(&pool, "stock", "トヨタ", "yahoo", "7203.T", "JPY")
        .await
        .unwrap();
    store::upsert_prices(&pool, id, &[(d("2024-01-10"), 3000.0)])
        .await
        .unwrap();
    store::upsert_fx(&pool, FX_PAIR, &[(d("2024-01-09"), 150.0)])
        .await
        .unwrap();
    store::insert_transaction(
        &pool,
        id,
        "buy",
        d("2024-01-10"),
        3000.0,
        10.0,
        0.0,
        "",
        None,
        None,
    )
    .await
    .unwrap();
    store::insert_cash(&pool, "JPY", d("2024-01-09"), 100_000.0, "")
        .await
        .unwrap();
    batch::recompute_snapshots(&pool).await.unwrap();

    let (status, body) = call(&app, "GET", "/api/portfolio?currency=JPY&period=all", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["summary"]["total"], 130_000.0);
    assert_eq!(body["summary"]["cash"], 100_000.0);
    assert_eq!(body["summary"]["securities"], 30_000.0);
    assert_eq!(body["summary"]["pnl"], 0.0);
    assert_eq!(body["holdings"].as_array().unwrap().len(), 1);
    assert_eq!(body["holdings"][0]["quantity"], 10.0);
    assert_eq!(body["holdings"][0]["avg_cost"], 3000.0);
    let series = body["series"].as_array().unwrap();
    assert!(!series.is_empty());
    assert_eq!(series.last().unwrap()["total"], 130_000.0);
    // 最初のスナップショットは現金だけ。
    assert_eq!(series.first().unwrap()["cash"], 100_000.0);

    let (status, body) = call(&app, "GET", "/api/portfolio?currency=USD&period=all", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let total = body["summary"]["total"].as_f64().unwrap();
    assert!((total - 130_000.0 / 150.0).abs() < 0.01, "{total}");

    // USD の入出金を足すと、円建ての現金は 150 円/ドルで換算される。
    let (status, _) = call(
        &app,
        "POST",
        "/api/cash",
        Some(json!({"currency": "USD", "entry_date": "2024-01-10", "amount": 100, "note": "入金"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (_, body) = call(&app, "GET", "/api/portfolio?currency=JPY&period=all", None).await;
    assert_eq!(body["summary"]["cash"], 115_000.0);
    assert_eq!(body["summary"]["total"], 145_000.0);
    assert_eq!(body["cash_balances"].as_array().unwrap().len(), 2);

    // 専用ヘッダーのない変更は拒否する。
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/cash")
                .header("content-type", "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
#[ignore]
async fn recurring_purchases_buy_fund_units_by_nav() {
    let pool = pool().await;
    let app = app(&pool);

    let id = store::insert_instrument(
        &pool,
        "fund",
        "eMAXIS Slim 国内株式(TOPIX)",
        "mufg",
        "252634",
        "JPY",
    )
    .await
    .unwrap();
    // 基準価額 25000 円 → 1 口あたり 2.5。
    store::upsert_prices(&pool, id, &[(d("2024-01-04"), 2.5), (d("2024-01-05"), 2.6)])
        .await
        .unwrap();
    store::upsert_fx(&pool, FX_PAIR, &[(d("2024-01-04"), 145.0)])
        .await
        .unwrap();

    let (status, body) = call(
        &app,
        "POST",
        "/api/recurring",
        Some(json!({
            "instrument_id": id,
            "amount": 50_000,
            "day_of_month": 5,
            "start_month": "2024-01"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["created"], 1);

    let transactions = store::list_transactions(&pool).await.unwrap();
    assert_eq!(transactions.len(), 1);
    let tx = &transactions[0];
    assert_eq!(tx.trade_date, d("2024-01-05"));
    assert_eq!(tx.unit_price, 2.6);
    assert!(
        (tx.quantity - 50_000.0 / 2.6).abs() < 1e-5,
        "{}",
        tx.quantity
    );
    assert!(tx.recurring_id.is_some());

    // 同じ月を二重に買わない。
    let created = batch::materialize_recurring(&pool, d("2024-01-31"))
        .await
        .unwrap();
    assert_eq!(created, 0);

    let (status, body) = call(&app, "GET", "/api/portfolio?currency=JPY&period=all", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!((body["summary"]["securities"].as_f64().unwrap() - 50_000.0).abs() < 0.01);

    // ルールを消しても買った取引は残る。
    let rules = store::list_recurring(&pool).await.unwrap();
    let (status, _) = call(
        &app,
        "DELETE",
        &format!("/api/recurring/{}", rules[0].id),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let transactions = store::list_transactions(&pool).await.unwrap();
    assert_eq!(transactions.len(), 1);
    assert_eq!(transactions[0].recurring_id, None);
}

#[tokio::test]
#[ignore]
async fn sell_cannot_exceed_holdings() {
    let pool = pool().await;
    let app = app(&pool);

    let id = store::insert_instrument(&pool, "stock", "トヨタ", "yahoo", "7203.T", "JPY")
        .await
        .unwrap();
    store::upsert_prices(&pool, id, &[(d("2024-01-10"), 3000.0)])
        .await
        .unwrap();
    store::upsert_fx(&pool, FX_PAIR, &[(d("2024-01-09"), 150.0)])
        .await
        .unwrap();

    let (status, _) = call(
        &app,
        "POST",
        "/api/transactions",
        Some(json!({
            "instrument_id": id,
            "kind": "buy",
            "trade_date": "2024-01-10",
            "unit_price": 3000,
            "quantity": 10
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, body) = call(
        &app,
        "POST",
        "/api/transactions",
        Some(json!({
            "instrument_id": id,
            "kind": "sell",
            "trade_date": "2024-01-11",
            "quantity": 11
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["error"].as_str().unwrap().contains("保有数"));

    let (status, _) = call(
        &app,
        "POST",
        "/api/transactions",
        Some(json!({
            "instrument_id": id,
            "kind": "sell",
            "trade_date": "2024-01-11",
            "quantity": 4
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (_, body) = call(&app, "GET", "/api/portfolio?currency=JPY&period=all", None).await;
    assert_eq!(body["holdings"][0]["quantity"], 6.0);
}
