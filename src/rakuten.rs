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
