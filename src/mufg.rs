//! 三菱UFJアセットマネジメントの公式チャートデータから、投資信託の日次の基準価額を取る。
//! eMAXIS Slim などの同社の投信が対象。応答の形が変わったら失敗させる。
use anyhow::{Context, Result, bail};
use jiff::civil::Date;
use serde::Deserialize;
use std::time::Duration;
use unicode_normalization::UnicodeNormalization;

#[derive(Debug, Clone, PartialEq)]
pub struct Fund {
    pub name: String,
    /// 1 口あたりの基準価額（基準価額 / 10000）と基準日。
    pub bars: Vec<(Date, f64)>,
}

#[derive(Deserialize)]
struct RawChart {
    #[serde(rename = "FUND_CD")]
    fund_cd: String,
    #[serde(rename = "FUND_NAME")]
    fund_name: String,
    #[serde(rename = "ROWS")]
    rows: Vec<RawRow>,
}

#[derive(Deserialize)]
struct RawRow {
    #[serde(rename = "BASE_DATE")]
    base_date: String,
    #[serde(rename = "BASE_PRICE")]
    base_price: Option<f64>,
}

fn parse_compact_date(s: &str) -> Result<Date> {
    if s.len() != 8 || !s.bytes().all(|b| b.is_ascii_digit()) {
        bail!("unexpected date: {s}");
    }
    let year: i16 = s[0..4].parse()?;
    let month: i8 = s[4..6].parse()?;
    let day: i8 = s[6..8].parse()?;
    Ok(Date::new(year, month, day)?)
}

pub fn parse(body: &str, fund_code: &str) -> Result<Fund> {
    let raw: RawChart = serde_json::from_str(body).context("unexpected fund chart response")?;
    if raw.fund_cd != fund_code {
        bail!(
            "fund code mismatch: expected {fund_code}, got {}",
            raw.fund_cd
        );
    }
    let name: String = raw.fund_name.nfkc().collect::<String>().trim().to_string();
    if name.is_empty() {
        bail!("fund has no name");
    }
    let mut bars = Vec::new();
    for row in raw.rows {
        let date = parse_compact_date(&row.base_date)?;
        if let Some(price) = row.base_price
            && price.is_finite()
            && price > 0.0
        {
            bars.push((date, price / 10_000.0));
        }
    }
    bars.sort_by_key(|(date, _)| *date);
    bars.dedup_by_key(|(date, _)| *date);
    if bars.is_empty() {
        bail!("fund {fund_code} has no prices");
    }
    Ok(Fund { name, bars })
}

pub struct Client {
    http: reqwest::Client,
    base_url: String,
}

impl Client {
    pub fn new(http: reqwest::Client, base_url: String) -> Self {
        Self { http, base_url }
    }

    /// ファンドコードは 6 桁の数字。
    pub async fn fetch(&self, fund_code: &str) -> Result<Fund> {
        if fund_code.len() != 6 || !fund_code.bytes().all(|b| b.is_ascii_digit()) {
            bail!("ファンドコードは 6 桁の数字で入力してください: {fund_code}");
        }
        let url = format!(
            "{}/fund_file/chart/chart_data_{fund_code}.js",
            self.base_url
        );
        let mut wait = Duration::from_secs(2);
        for attempt in 1..=4 {
            let resp = self.http.get(&url).send().await;
            let retry = match resp {
                Ok(r) if r.status().is_success() => {
                    let body = r.text().await?;
                    return parse(&body, fund_code).with_context(|| fund_code.to_string());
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
    fn parses_rows_and_normalizes_name() {
        let body = r#"{"FUND_CD":"252634","FUND_NAME":"ｅＭＡＸＩＳ Ｓｌｉｍ 国内株式（ＴＯＰＩＸ）",
            "ROWS":[
                {"BASE_DATE":"20170228","BASE_PRICE":9905},
                {"BASE_DATE":"20170227","BASE_PRICE":9896},
                {"BASE_DATE":"20170301","BASE_PRICE":null},
                {"BASE_DATE":"20170302","BASE_PRICE":0}
            ]}"#;
        let fund = parse(body, "252634").unwrap();
        assert_eq!(fund.name, "eMAXIS Slim 国内株式(TOPIX)");
        assert_eq!(fund.bars.len(), 2);
        assert_eq!(fund.bars[0].0, "2017-02-27".parse::<Date>().unwrap());
        assert!((fund.bars[0].1 - 0.9896).abs() < 1e-9);
    }

    #[test]
    fn rejects_mismatched_or_broken_data() {
        assert!(parse("not json", "252634").is_err());
        let wrong = r#"{"FUND_CD":"111111","FUND_NAME":"x","ROWS":[{"BASE_DATE":"20260101","BASE_PRICE":10000}]}"#;
        assert!(parse(wrong, "252634").is_err());
        let empty = r#"{"FUND_CD":"252634","FUND_NAME":"x","ROWS":[]}"#;
        assert!(parse(empty, "252634").is_err());
    }
}
