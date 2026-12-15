use crate::{capture, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::process::Command;

pub const DEFAULT_BUDGET: f64 = 0.49;
pub const MAX_BUDGET: f64 = 1.0;
pub const MAX_PROMPT_BYTES: usize = 180_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Rate {
    pub input_per_million: f64,
    pub output_per_million: f64,
    pub request_usd: f64,
    pub min_prompt_tokens: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Price {
    pub model: String,
    pub assumed: bool,
    pub source: String,
    pub rates: Vec<Rate>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Estimate {
    pub model: String,
    pub input_bytes: usize,
    pub estimated_input_tokens: usize,
    pub max_output_tokens: usize,
    pub estimated_usd: f64,
    pub price: Price,
}

fn number(value: &Value) -> Option<f64> {
    value
        .as_str()
        .and_then(|s| s.parse::<f64>().ok())
        .or_else(|| value.as_f64())
        .filter(|n| n.is_finite() && *n >= 0.0)
}

fn rate(value: &Value, min_prompt_tokens: usize) -> Result<Rate> {
    Ok(Rate {
        input_per_million: number(&value["prompt"]).ok_or("missing/invalid prompt price")?
            * 1_000_000.0,
        output_per_million: number(&value["completion"])
            .ok_or("missing/invalid completion price")?
            * 1_000_000.0,
        request_usd: if value["request"].is_null() {
            0.0
        } else {
            number(&value["request"]).ok_or("invalid request fee")?
        },
        min_prompt_tokens,
    })
}

impl Price {
    pub fn from_catalog(catalog: &Value, model: &str) -> Result<Self> {
        let item = catalog["data"]
            .as_array()
            .ok_or("invalid public model price catalog")?
            .iter()
            .find(|v| v["id"].as_str() == Some(model))
            .ok_or_else(|| format!("model '{model}' missing from OpenRouter public catalog"))?;
        let mut rates = vec![rate(&item["pricing"], 0)?];
        if let Some(overrides) = item["pricing"]["overrides"].as_array() {
            for tier in overrides {
                let threshold = tier["min_prompt_tokens"]
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .ok_or("invalid model price tier")?;
                rates.push(rate(tier, threshold)?);
            }
        }
        Ok(Self {
            model: model.into(),
            assumed: false,
            source: "OpenRouter public catalog; no cache discount; 1.25x safety margin; estimate is not a billing cap".into(),
            rates,
        })
    }

    pub fn estimate(&self, system: &str, user: &str, max_output_tokens: usize) -> Result<Estimate> {
        let bytes = system
            .len()
            .checked_add(user.len())
            .ok_or("request size overflow")?;
        self.estimate_bytes(bytes, max_output_tokens)
    }

    pub fn estimate_bytes(&self, bytes: usize, max_output_tokens: usize) -> Result<Estimate> {
        if bytes > MAX_PROMPT_BYTES {
            return Err(format!(
                "request ({bytes} bytes) exceeds {MAX_PROMPT_BYTES}-byte compact bound; split the PR set; no paid request sent"
            ));
        }
        let tokens = bytes.div_ceil(3) + 512;
        let bound = bytes + 1024;
        let request_fee = self.rates.iter().map(|r| r.request_usd).fold(0.0, f64::max);
        let cost = self
            .rates
            .iter()
            .filter(|r| r.min_prompt_tokens <= bound)
            .map(|r| {
                (tokens as f64 * r.input_per_million
                    + max_output_tokens as f64 * r.output_per_million)
                    / 1_000_000.0
                    + request_fee
            })
            .fold(0.0, f64::max);
        let estimated_usd = (cost * 1.25 * 1_000_000.0).ceil() / 1_000_000.0;
        Ok(Estimate {
            model: self.model.clone(),
            input_bytes: bytes,
            estimated_input_tokens: tokens,
            max_output_tokens,
            estimated_usd,
            price: self.clone(),
        })
    }
}

fn fetch_catalog(url: &str) -> Result<Value> {
    let config = format!(
        "url = \"{url}\"\nrequest = \"GET\"\nconnect-timeout = 10\nmax-time = 20\nmax-filesize = 8388608\nproto = \"=https\"\ntlsv1.2\nsilent\nwrite-out = \"\\n%{{http_code}}\"\n"
    );
    let mut command = Command::new("curl");
    command.args(["--disable", "--config", "-"]).env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    let bytes = capture(&mut command, Some(config.as_bytes()), 8 * 1024 * 1024)?;
    let raw = String::from_utf8(bytes).map_err(|_| "price catalog is not UTF-8")?;
    let (body, status) = raw
        .trim_end()
        .rsplit_once('\n')
        .ok_or("missing price catalog status")?;
    if status != "200" {
        return Err("public price lookup failed; no paid request sent".into());
    }
    serde_json::from_str(body).map_err(|_| "invalid price catalog JSON".into())
}

pub fn catalog() -> Result<Value> {
    fetch_catalog("https://openrouter.ai/api/v1/models")
}

pub fn decisions_catalog() -> Result<Value> {
    fetch_catalog("https://openrouter.ai/api/v1/models?output_modalities=decisions")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn price_tiers_margin_and_bounds() {
        let catalog = json!({
            "data": [{
                "id": "a/b",
                "pricing": {
                    "prompt": "0.000002",
                    "completion": "0.00001",
                    "overrides": [{
                        "min_prompt_tokens": 1000,
                        "prompt": "0.000004",
                        "completion": "0.000015"
                    }]
                }
            }]
        });
        let p = Price::from_catalog(&catalog, "a/b").unwrap();
        let e = p.estimate("", "", 1000).unwrap();
        assert!((e.estimated_usd - 0.02131).abs() < 0.000002);
        assert!(p
            .estimate("", &"x".repeat(MAX_PROMPT_BYTES + 1), 1000)
            .is_err());
        assert!(Price::from_catalog(&catalog, "other/model").is_err());
    }
}
