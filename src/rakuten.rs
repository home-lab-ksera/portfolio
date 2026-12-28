//! 楽天投信投資顧問の公式サイトから、投信の日次の基準価額（CSV）を取る。
//! 応答の形が変わったら失敗させる。
use anyhow::{Context, Result, bail};
use jiff::civil::Date;
use std::time::Duration;

#[derive(Debug, Clone, PartialEq)]
pub struct Fund {
    /// 1 口あたりの基準価額（基準価額 / 10000）と基準日。
    pub bars: Vec<(Date, f64)>,
}

fn parse_date(s: &str) -> Result<Date> {
    let trimmed = s.trim();
    let parts: Vec<&str> = trimmed.split(['/', '-']).collect();
    if parts.len() != 3 {
        bail!("unexpected date: {s}");
    }
    let year: i16 = parts[0].parse()?;
    let month: i8 = parts[1].parse()?;
    let day: i8 = parts[2].parse()?;
    Ok(Date::new(year, month, day)?)
}

/// CSV は Shift_JIS。1 列目が基準日（YYYY/MM/DD）、2 列目が基準価額（円 / 1 万口）。
pub fn parse(bytes: &[u8], fund_code: &str) -> Result<Fund> {
    let (text, _, _) = encoding_rs::SHIFT_JIS.decode(bytes);
    let mut bars = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || (index == 0 && line.starts_with("基準日")) {
            continue;
        }
        let mut fields = line.split(',');
        let Some(date) = fields.next() else { continue };
        let Some(price) = fields.next() else { continue };
        let Ok(date) = parse_date(date) else { continue };
        let Ok(nav) = price.trim().parse::<f64>() else {
            continue;
        };
        if nav.is_finite() && nav > 0.0 {
            bars.push((date, nav / 10_000.0));
        }
    }
    bars.sort_by_key(|(date, _)| *date);
    bars.dedup_by_key(|(date, _)| *date);
    if bars.is_empty() {
        bail!("fund {fund_code} has no prices");
    }
    Ok(Fund { bars })
}

pub struct Client {
    http: reqwest::Client,
    base_url: String,
}

impl Client {
    pub fn new(http: reqwest::Client, base_url: String) -> Self {
        Self { http, base_url }
    }

    /// 楽天投信のファンドコードは 6 桁の数字（例: 楽天・全米株式インデックス・ファンド = 100033）。
    pub async fn fetch(&self, fund_code: &str) -> Result<Fund> {
        if fund_code.len() != 6 || !fund_code.bytes().all(|b| b.is_ascii_digit()) {
            bail!("ファンドコードは 6 桁の数字で入力してください: {fund_code}");
        }
        let url = format!("{}/assets/csv/chart_{fund_code}.csv", self.base_url);
        let mut wait = Duration::from_secs(2);
        for attempt in 1..=4 {
            let resp = self.http.get(&url).send().await;
            let retry = match resp {
                Ok(r) if r.status().is_success() => {
                    let bytes = r.bytes().await?;
                    return parse(&bytes, fund_code).with_context(|| fund_code.to_string());
                }
                Ok(r) if r.status().as_u16() == 429 || r.status().is_server_error() => {
                    format!("HTTP {}", r.status())
                }
                Ok(r) => bail!("{fund_code}: HTTP {}", r.status()),
                Err(e) => e.to_string(),
            };
            if attempt == 4 {
                bail!("{fund_code}: {retry}");
            }
            eprintln!("{fund_code}: {retry}, retrying in {}s", wait.as_secs());
            tokio::time::sleep(wait).await;
            wait *= 2;
        }
        unreachable!()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    fn serve(responses: Vec<(u16, Vec<u8>)>) -> (String, Arc<Mutex<Vec<String>>>) {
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
                    429 => "Too Many Requests",
                    500 => "Internal Server Error",
                    503 => "Service Unavailable",
                    _ => "Error",
                };
                let mut response = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .into_bytes();
                response.extend_from_slice(&body);
                stream.write_all(&response).unwrap();
                stream.flush().unwrap();
            }
        });
        (format!("http://{addr}"), requests)
    }

    fn csv_body() -> Vec<u8> {
        let csv = "基準日,基準価額(円),分配金再投資基準価額(円),純資産総額(億円),分配金(円)\r\n\
                   2026-12-21,44029,44029,26110.14,\r\n\
                   2026/12/22,44271,44271,26267.64,\r\n\
                   invalid,1,1,1,\r\n\
                   2026/12/23,0,0,0,\r\n\
                   2026/12/24,-1,0,0,\r\n";
        encoding_rs::SHIFT_JIS.encode(csv).0.into_owned()
    }

    #[tokio::test(start_paused = true)]
    async fn fetch_validates_codes_and_retries_transient_statuses() {
        let client = Client::new(reqwest::Client::new(), "http://127.0.0.1:1".into());
        for code in ["", "12345", "1234567", "abcdef"] {
            assert!(client.fetch(code).await.is_err(), "{code}");
        }

        let (url, requests) = serve(vec![
            (200, csv_body()),
            (429, Vec::new()),
            (200, csv_body()),
            (503, Vec::new()),
            (200, csv_body()),
        ]);
        let client = Client::new(reqwest::Client::new(), url);
        for _ in 0..3 {
            let fund = client.fetch("100033").await.unwrap();
            assert_eq!(fund.bars.len(), 2);
            assert_eq!(fund.bars[1].0, "2026-12-22".parse::<Date>().unwrap());
        }
        let reqs = requests.lock().unwrap();
        assert!(
            reqs[0].starts_with("GET /assets/csv/chart_100033.csv HTTP/1.1"),
            "{}",
            reqs[0]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn fetch_fails_fast_on_client_errors_and_gives_up_after_four_attempts() {
        let (url, requests) = serve(vec![(400, Vec::new())]);
        let client = Client::new(reqwest::Client::new(), url);
        let error = client.fetch("100033").await.unwrap_err().to_string();
        assert!(error.contains("HTTP 400"), "{error}");
        assert_eq!(requests.lock().unwrap().len(), 1);

        let (url, requests) = serve(vec![
            (500, Vec::new()),
            (500, Vec::new()),
            (500, Vec::new()),
            (500, Vec::new()),
        ]);
        let client = Client::new(reqwest::Client::new(), url);
        let error = client.fetch("100033").await.unwrap_err().to_string();
        assert!(error.contains("HTTP 500"), "{error}");
        assert_eq!(requests.lock().unwrap().len(), 4);
    }

    #[test]
    fn parse_skips_invalid_rows_and_accepts_files_without_header() {
        let csv = "2026/12/22,44271\n\n2026/12/21,44029\n2026/12/23,inf\n2026/12/24,NaN\n2026/12/25,0\ninvalid,1\n";
        let (bytes, _, _) = encoding_rs::SHIFT_JIS.encode(csv);
        let fund = parse(&bytes, "100033").unwrap();
        assert_eq!(fund.bars.len(), 2);
        assert_eq!(fund.bars[0].0, "2026-12-21".parse::<Date>().unwrap());
        assert_eq!(fund.bars[1].0, "2026-12-22".parse::<Date>().unwrap());
    }

    #[test]
    fn parses_shift_jis_csv() {
        let csv = "基準日,基準価額(円),分配金再投資基準価額(円),純資産総額(億円),分配金(円)\r\n\
                   2017/09/29,10000,10000,0.05,\r\n\
                   2026/12/21,44029,44029,26110.14,\r\n\
                   2026/12/22,44271,44271,26267.64,\r\n";
        let (bytes, _, _) = encoding_rs::SHIFT_JIS.encode(csv);
        let fund = parse(&bytes, "100033").unwrap();
        assert_eq!(fund.bars.len(), 3);
        assert_eq!(fund.bars[2].0, "2026-12-22".parse::<Date>().unwrap());
        assert!((fund.bars[2].1 - 4.4271).abs() < 1e-9);
        assert!(parse(b"header\n", "100033").is_err());
    }
}
