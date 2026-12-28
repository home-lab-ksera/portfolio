//! Yahoo Finance の chart API から日足の終値と株式分割を取る。非公式 API のため、形が変わったら失敗させる。
use anyhow::{Context, Result, bail};
use jiff::{Timestamp, civil::Date, tz::TimeZone};
use serde::Deserialize;
use std::{collections::HashMap, time::Duration};

#[derive(Debug, Clone, PartialEq)]
pub struct DailyBar {
    /// 取引所の現地日付。
    pub date: Date,
    pub close: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SplitEvent {
    pub date: Date,
    /// 分割の比率（4:1 なら 4）。分割後の株数は分割前の ratio 倍になる。
    pub ratio: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Chart {
    pub currency: String,
    pub name: Option<String>,
    pub bars: Vec<DailyBar>,
    pub splits: Vec<SplitEvent>,
}

#[derive(Deserialize)]
struct Response {
    chart: ChartBody,
}
#[derive(Deserialize)]
struct ChartBody {
    result: Option<Vec<ChartResult>>,
    error: Option<serde_json::Value>,
}
#[derive(Deserialize)]
struct ChartResult {
    meta: Meta,
    #[serde(default)]
    timestamp: Vec<i64>,
    indicators: Indicators,
    #[serde(default)]
    events: Option<Events>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Meta {
    currency: String,
    gmtoffset: i64,
    current_trading_period: Option<TradingPeriods>,
    short_name: Option<String>,
    long_name: Option<String>,
}
#[derive(Deserialize)]
struct TradingPeriods {
    regular: Period,
}
#[derive(Deserialize)]
struct Period {
    start: i64,
    end: i64,
}
#[derive(Deserialize)]
struct Indicators {
    quote: Vec<Quote>,
}
#[derive(Deserialize)]
struct Quote {
    #[serde(default)]
    close: Vec<Option<f64>>,
}
#[derive(Deserialize)]
struct Events {
    #[serde(default)]
    splits: HashMap<String, SplitRaw>,
}
#[derive(Deserialize)]
struct SplitRaw {
    date: i64,
    numerator: f64,
    denominator: f64,
}

fn local_date(ts: i64, gmtoffset: i64) -> Result<Date> {
    let offset = jiff::tz::Offset::from_seconds(i32::try_from(gmtoffset)?)?;
    Ok(offset.to_datetime(Timestamp::from_second(ts)?).date())
}

/// 応答を日足と分割に直す。終値が無い日と、取引中でまだ確定していない当日分は除く。
pub fn parse(body: &str, now: Timestamp) -> Result<Chart> {
    let resp: Response = serde_json::from_str(body).context("unexpected chart response")?;
    if let Some(err) = resp.chart.error.filter(|e| !e.is_null()) {
        bail!("chart API error: {err}");
    }
    let result = resp
        .chart
        .result
        .and_then(|r| r.into_iter().next())
        .context("chart response has no result")?;
    let quote = result
        .indicators
        .quote
        .into_iter()
        .next()
        .context("chart response has no quote")?;
    let offset = result.meta.gmtoffset;
    let open_session = match result.meta.current_trading_period {
        Some(TradingPeriods { regular }) if now.as_second() < regular.end => {
            Some(local_date(regular.start, offset)?)
        }
        _ => None,
    };
    let mut bars = Vec::new();
    for (i, &ts) in result.timestamp.iter().enumerate() {
        let date = local_date(ts, offset)?;
        if Some(date) == open_session {
            continue;
        }
        if let Some(close) = quote.close.get(i).copied().flatten()
            && close.is_finite()
            && close > 0.0
        {
            bars.push(DailyBar { date, close });
        }
    }
    // 同じ日が 2 本返ることがあるため、後のものを使う。
    bars.reverse();
    let mut seen = std::collections::HashSet::new();
    bars.retain(|b| seen.insert(b.date));
    bars.reverse();

    let mut splits = Vec::new();
    if let Some(events) = result.events {
        for raw in events.splits.into_values() {
            if raw.numerator.is_finite()
                && raw.denominator.is_finite()
                && raw.numerator > 0.0
                && raw.denominator > 0.0
            {
                splits.push(SplitEvent {
                    date: local_date(raw.date, offset)?,
                    ratio: raw.numerator / raw.denominator,
                });
            }
        }
    }
    splits.sort_by_key(|s| s.date);
    splits.dedup_by_key(|s| s.date);

    Ok(Chart {
        currency: result.meta.currency,
        name: result.meta.long_name.or(result.meta.short_name),
        bars,
        splits,
    })
}

pub struct Client {
    http: reqwest::Client,
    base_url: String,
}

impl Client {
    pub fn new(http: reqwest::Client, base_url: String) -> Self {
        Self { http, base_url }
    }

    /// 指定した日以降の日足と分割を取る（初回や過去の取引を足したとき）。
    pub async fn fetch_from(&self, symbol: &str, from: Date) -> Result<Chart> {
        let start = from
            .to_zoned_datetime(TimeZone::UTC)?
            .timestamp()
            .as_second()
            - 7 * 86_400;
        let end = Timestamp::now().as_second() + 86_400;
        let start = start.to_string();
        let end = end.to_string();
        self.fetch_query(
            symbol,
            &[
                ("period1", start.as_str()),
                ("period2", end.as_str()),
                ("interval", "1d"),
                ("events", "split"),
            ],
        )
        .await
    }

    /// 直近を取る（日次のバッチ）。`range` は `1mo` など。
    pub async fn fetch_range(&self, symbol: &str, range: &str) -> Result<Chart> {
        self.fetch_query(
            symbol,
            &[("range", range), ("interval", "1d"), ("events", "split")],
        )
        .await
    }

    async fn fetch_query(&self, symbol: &str, params: &[(&str, &str)]) -> Result<Chart> {
        let url = format!("{}/v8/finance/chart/{symbol}", self.base_url);
        let mut wait = Duration::from_secs(2);
        for attempt in 1..=4 {
            let resp = self.http.get(&url).query(params).send().await;
            let retry = match resp {
                Ok(r) if r.status().is_success() => {
                    let body = r.text().await?;
                    return parse(&body, Timestamp::now()).with_context(|| symbol.to_string());
                }
                Ok(r) if r.status().as_u16() == 429 || r.status().is_server_error() => {
                    format!("HTTP {}", r.status())
                }
                Ok(r) => bail!("{symbol}: HTTP {}", r.status()),
                Err(e) => e.to_string(),
            };
            if attempt == 4 {
                bail!("{symbol}: {retry}");
            }
            eprintln!("{symbol}: {retry}, retrying in {}s", wait.as_secs());
            tokio::time::sleep(wait).await;
            wait *= 2;
        }
        unreachable!()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // 東証。1795046400 は 2026-11-19 09:00 JST、取引は 15:30 JST（1795069800）まで。
    const TSE: &str = r#"{"chart":{"result":[{
        "meta":{"currency":"JPY","gmtoffset":32400,"shortName":"TOYOTA","longName":"Toyota Motor Corporation",
            "currentTradingPeriod":{"regular":{"start":1795046400,"end":1795069800}}},
        "timestamp":[1794873600,1794960000,1795046400],
        "indicators":{"quote":[{"close":[3414.0,null,3378.0]}]},
        "events":{"splits":{"1598880600":{"date":1598880600,"numerator":4.0,"denominator":1.0}}}
    }],"error":null}}"#;

    fn d(s: &str) -> Date {
        s.parse().unwrap()
    }

    #[test]
    fn skips_missing_values_and_open_session() {
        let during = Timestamp::from_second(1795060000).unwrap();
        let chart = parse(TSE, during).unwrap();
        assert_eq!(chart.currency, "JPY");
        assert_eq!(chart.name.as_deref(), Some("Toyota Motor Corporation"));
        assert_eq!(
            chart.bars,
            [DailyBar {
                date: d("2026-11-17"),
                close: 3414.0
            }]
        );
        let after = Timestamp::from_second(1795069800).unwrap();
        let dates: Vec<_> = parse(TSE, after)
            .unwrap()
            .bars
            .iter()
            .map(|b| b.date)
            .collect();
        assert_eq!(dates, [d("2026-11-17"), d("2026-11-19")]);
        // 1598880600 は 2020-08-31 22:30 JST（東証の gmtoffset で見た日付）。
        assert_eq!(
            chart.splits,
            [SplitEvent {
                date: d("2020-08-31"),
                ratio: 4.0
            }]
        );
    }

    #[test]
    fn uses_exchange_local_date() {
        // 1795012200 は 2026-11-18 09:30 EST（UTC では 14:30）。
        let body = r#"{"chart":{"result":[{"meta":{"currency":"USD","gmtoffset":-18000},
            "timestamp":[1795012200],
            "indicators":{"quote":[{"close":[352.45]}]}}],"error":null}}"#;
        let chart = parse(body, Timestamp::from_second(1795100000).unwrap()).unwrap();
        assert_eq!(chart.bars[0].date, d("2026-11-18"));
    }

    #[test]
    fn keeps_last_bar_for_duplicate_dates() {
        let body = r#"{"chart":{"result":[{"meta":{"currency":"USD","gmtoffset":-18000},
            "timestamp":[1795012200,1795030000],
            "indicators":{"quote":[{"close":[1.0,2.0]}]}}],"error":null}}"#;
        let chart = parse(body, Timestamp::from_second(1795100000).unwrap()).unwrap();
        assert_eq!(chart.bars.len(), 1);
        assert_eq!(chart.bars[0].close, 2.0);
    }

    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    fn serve(responses: Vec<(u16, &'static str)>) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = requests.clone();
        std::thread::spawn(move || {
            for (status, body) in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = Vec::new();
                let mut chunk = [0u8; 1024];
                loop {
                    let n = stream.read(&mut chunk).unwrap();
                    buf.extend_from_slice(&chunk[..n]);
                    if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                captured
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&buf).to_string());
                let reason = match status {
                    200 => "OK",
                    400 => "Bad Request",
                    404 => "Not Found",
                    429 => "Too Many Requests",
                    500 => "Internal Server Error",
                    503 => "Service Unavailable",
                    _ => "Error",
                };
                write!(
                    stream,
                    "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
                stream.flush().unwrap();
            }
        });
        (format!("http://{addr}"), requests)
    }

    fn query_of(request: &str) -> std::collections::HashMap<String, String> {
        let target = request.split_whitespace().nth(1).unwrap();
        let url = url::Url::parse(&format!("http://placeholder{target}")).unwrap();
        url.query_pairs().into_owned().collect()
    }

    #[tokio::test(start_paused = true)]
    async fn fetch_range_retries_transient_statuses_and_sends_expected_query() {
        let (url, requests) = serve(vec![
            (200, TSE),
            (429, ""),
            (200, TSE),
            (503, ""),
            (200, TSE),
        ]);
        let client = Client::new(reqwest::Client::new(), url);
        for _ in 0..3 {
            let chart = client.fetch_range("7203.T", "1mo").await.unwrap();
            assert_eq!(chart.currency, "JPY");
            assert_eq!(chart.bars.len(), 2);
            assert_eq!(chart.splits.len(), 1);
        }
        let reqs = requests.lock().unwrap();
        assert!(
            reqs[0].starts_with(
                "GET /v8/finance/chart/7203.T?range=1mo&interval=1d&events=split HTTP/1.1"
            ),
            "{}",
            reqs[0]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn fetch_from_requests_the_window_before_the_start_date() {
        let (url, requests) = serve(vec![(200, TSE)]);
        let client = Client::new(reqwest::Client::new(), url);
        let from = d("2026-01-10");
        let before = Timestamp::now().as_second() + 86_400;
        client.fetch_from("AAPL", from).await.unwrap();
        let after = Timestamp::now().as_second() + 86_400;
        let reqs = requests.lock().unwrap();
        let query = query_of(&reqs[0]);
        let expected_start = from
            .to_zoned_datetime(TimeZone::UTC)
            .unwrap()
            .timestamp()
            .as_second()
            - 7 * 86_400;
        assert_eq!(query["period1"], expected_start.to_string());
        let period2: i64 = query["period2"].parse().unwrap();
        assert!(period2 >= before && period2 <= after + 5, "{period2}");
        assert_eq!(query["interval"], "1d");
        assert_eq!(query["events"], "split");
    }

    #[tokio::test(start_paused = true)]
    async fn fetch_fails_fast_on_client_errors_and_gives_up_after_four_attempts() {
        let (url, requests) = serve(vec![(400, "bad")]);
        let client = Client::new(reqwest::Client::new(), url);
        let error = client
            .fetch_range("AAPL", "1mo")
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("AAPL") && error.contains("HTTP 400"),
            "{error}"
        );
        assert_eq!(requests.lock().unwrap().len(), 1);

        let (url, requests) = serve(vec![(500, "x"), (500, "x"), (500, "x"), (500, "x")]);
        let client = Client::new(reqwest::Client::new(), url);
        let error = client
            .fetch_range("MSFT", "1mo")
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("MSFT") && error.contains("HTTP 500"),
            "{error}"
        );
        assert_eq!(requests.lock().unwrap().len(), 4);
    }

    #[test]
    fn reports_api_error() {
        let body = r#"{"chart":{"result":null,"error":{"code":"Not Found","description":"No data found"}}}"#;
        let err = parse(body, Timestamp::now()).unwrap_err().to_string();
        assert!(err.contains("Not Found"), "{err}");
        assert!(parse("<html>", Timestamp::now()).is_err());
    }
}
