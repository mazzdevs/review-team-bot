use crate::{capture, credential_check, save_json, Result, MAX_BYTES};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;
use std::process::Command;
use std::time::Instant;

const CHAT_ENDPOINT: &str = "https://openrouter.ai/api/v1/chat/completions";
const DECISIONS_ENDPOINT: &str = "https://openrouter.ai/api/alpha/decisions";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Receipt {
    pub api: String,
    pub requested_model: String,
    pub returned_model: String,
    pub finish_reason: String,
    pub reported_cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_cost_usd: Option<f64>,
    pub total_tokens: Option<u64>,
    #[serde(default)]
    pub prompt_tokens: Option<u64>,
    #[serde(default)]
    pub completion_tokens: Option<u64>,
    #[serde(default)]
    pub reasoning_tokens: Option<u64>,
    #[serde(default)]
    pub duration_ms: u64,
}

pub struct Reply {
    pub content: String,
    pub receipt: Receipt,
}

pub struct DecisionReply {
    pub raw: String,
    pub answers: serde_json::Map<String, Value>,
    pub receipt: Receipt,
}

#[derive(Debug, Clone)]
pub struct ChoiceDecision {
    pub choice: String,
    pub probability: Option<f64>,
    pub confidence: Option<f64>,
    pub probabilities: Vec<(String, f64)>,
}

#[derive(Debug, Clone)]
pub struct ScoreDecision {
    pub score: f64,
    pub rounded: u8,
    pub confidence: Option<f64>,
}

impl ChoiceDecision {
    pub fn parse(
        answers: &serde_json::Map<String, Value>,
        key: &str,
        allowed: &[&str],
    ) -> Result<Self> {
        let answer = answers
            .get(key)
            .ok_or_else(|| format!("decisions response omitted question '{key}'"))?;
        match answer["type"].as_str() {
            Some("refusal") => {
                return Err(format!(
                    "decisions model refused question '{key}'; fail closed"
                ))
            }
            Some("choice") => {}
            _ => {
                return Err(format!(
                    "decisions question '{key}' returned unexpected answer type"
                ))
            }
        }
        let choice = answer["choice"]
            .as_str()
            .filter(|c| allowed.contains(c))
            .ok_or_else(|| format!("decisions question '{key}' returned an invalid choice"))?
            .to_owned();
        let mut probabilities = Vec::new();
        if let Some(map) = answer["probabilities"].as_object() {
            for &option in allowed {
                if let Some(p) = map
                    .get(option)
                    .and_then(Value::as_f64)
                    .filter(|n| n.is_finite())
                {
                    probabilities.push((option.into(), p));
                }
            }
        }
        let probability = probabilities
            .iter()
            .find(|(k, _)| k == &choice)
            .map(|(_, p)| *p);
        let confidence = answer["confidence"].as_f64().filter(|n| n.is_finite());
        Ok(Self {
            choice,
            probability,
            confidence,
            probabilities,
        })
    }

    pub fn format_summary(&self) -> String {
        let mut parts = Vec::new();
        if let Some(p) = self.probability {
            parts.push(format!("p={p:.2}"));
        }
        if let Some(c) = self.confidence {
            parts.push(format!("conf={c:.2}"));
        }
        if parts.is_empty() {
            self.choice.clone()
        } else {
            format!("{} ({})", self.choice, parts.join("; "))
        }
    }
}

impl ScoreDecision {
    pub fn parse(
        answers: &serde_json::Map<String, Value>,
        key: &str,
        max_index: u8,
    ) -> Result<Self> {
        let answer = answers
            .get(key)
            .ok_or_else(|| format!("decisions response omitted question '{key}'"))?;
        match answer["type"].as_str() {
            Some("refusal") => {
                return Err(format!(
                    "decisions model refused question '{key}'; fail closed"
                ))
            }
            Some("score") => {}
            _ => {
                return Err(format!(
                    "decisions question '{key}' returned unexpected answer type"
                ))
            }
        }
        let score = answer["score"]
            .as_f64()
            .filter(|n| n.is_finite() && *n >= 0.0 && *n <= f64::from(max_index))
            .ok_or_else(|| format!("decisions question '{key}' returned an out-of-range score"))?;
        let rounded = score.round().clamp(0.0, f64::from(max_index)) as u8;
        let confidence = answer["confidence"].as_f64().filter(|n| n.is_finite());
        Ok(Self {
            score,
            rounded,
            confidence,
        })
    }
}

pub fn model_name(value: &str) -> bool {
    let trimmed = value.strip_prefix('~').unwrap_or(value);
    !trimmed.is_empty()
        && value.len() <= 160
        && trimmed.contains('/')
        && trimmed
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"/._:-".contains(&c))
}

pub fn validate_api_key() -> Result<String> {
    let key = std::env::var("OPENROUTER_API_KEY").map_err(|_| "OPENROUTER_API_KEY is required")?;
    if key.is_empty() || key.len() > 1024 || !key.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(
            "OPENROUTER_API_KEY must be nonempty printable ASCII without whitespace".into(),
        );
    }
    Ok(key)
}

fn quote(value: &str) -> String {
    let escaped = value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t");
    format!("\"{escaped}\"")
}

pub struct OpenRouterClient {
    key: String,
    timeout_seconds: u64,
}

impl OpenRouterClient {
    pub fn from_env(timeout_seconds: u64) -> Result<Self> {
        if !(30..=1800).contains(&timeout_seconds) {
            return Err("timeout must be between 30 and 1800 seconds".into());
        }
        Ok(Self {
            key: validate_api_key()?,
            timeout_seconds,
        })
    }

    fn dispatch(&self, dir: &Path, url: &str, body: &Value) -> Result<(String, u64)> {
        let request_path = dir.join("request.json");
        save_json(&request_path, body)?;
        let request_path = std::fs::canonicalize(&request_path)
            .map_err(|_| "cannot resolve private request file")?;
        let config = format!(
            "url = {url}\nrequest = \"POST\"\nheader = {auth}\nheader = \"Content-Type: application/json\"\ndata-binary = {body}\nconnect-timeout = 10\nmax-time = {timeout}\nmax-filesize = {MAX_BYTES}\nproto = \"=https\"\nproto-redir = \"=https\"\ntlsv1.2\nsilent\nwrite-out = \"\\n%{{http_code}}\"\n",
            url = quote(url),
            auth = quote(&format!("Authorization: Bearer {}", self.key)),
            body = quote(&format!("@{}", request_path.display())),
            timeout = self.timeout_seconds
        );
        let mut command = Command::new("curl");
        command.args(["--disable", "--config", "-"]).env_clear();
        if let Some(path) = std::env::var_os("PATH") {
            command.env("PATH", path);
        }
        let started = Instant::now();
        let bytes = capture(&mut command, Some(config.as_bytes()), MAX_BYTES)?;
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let raw = String::from_utf8(bytes).map_err(|_| "OpenRouter response is not UTF-8")?;
        let (payload, code) = raw
            .trim_end()
            .rsplit_once('\n')
            .ok_or("missing OpenRouter HTTP status")?;
        if code != "200" {
            return Err(format!(
                "OpenRouter HTTP {}; response body suppressed; no retry",
                if code.len() == 3 && code.bytes().all(|b| b.is_ascii_digit()) {
                    code
                } else {
                    "unknown"
                }
            ));
        }
        Ok((payload.to_owned(), duration_ms))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn call_chat(
        &self,
        dir: &Path,
        model: &str,
        system: &str,
        user: &str,
        max_tokens: usize,
        reasoning_effort: Option<&str>,
        schema: Value,
    ) -> Result<Reply> {
        if !model_name(model) || !(256..=16000).contains(&max_tokens) {
            return Err("invalid model or output-token limit".into());
        }
        credential_check(system)?;
        credential_check(user)?;
        let mut body = json!({
            "model": model,
            "max_completion_tokens": max_tokens,
            "temperature": 0,
            "usage": { "include": true },
            "response_format": {
                "type": "json_schema",
                "json_schema": {
                    "name": "persona_review",
                    "strict": true,
                    "schema": schema
                }
            },
            "messages": [
                { "role": "system", "content": system },
                { "role": "user", "content": user }
            ]
        });
        if let Some(effort) = reasoning_effort {
            body["reasoning"] = json!({ "effort": effort });
        }
        let (payload, duration_ms) = self.dispatch(dir, CHAT_ENDPOINT, &body)?;
        let mut reply = parse_chat_reply(&payload, model, duration_ms)?;
        save_json(&dir.join("receipt.json"), &reply.receipt)?;
        credential_check(&reply.content)?;
        if reply.receipt.reported_cost_usd.is_none() {
            return Err("OpenRouter response omitted usage cost metadata; fail closed".into());
        }
        if reply.content.trim().is_empty() {
            return Err(format!(
                "model returned empty content (finish_reason {}, reasoning_tokens {:?}); no retry",
                reply.receipt.finish_reason, reply.receipt.reasoning_tokens
            ));
        }
        // Keep duration_ms on receipt consistent with saved file.
        reply.receipt.duration_ms = duration_ms;
        Ok(reply)
    }

    pub fn call_decisions(
        &self,
        dir: &Path,
        model: &str,
        state: Value,
        questions: Value,
    ) -> Result<DecisionReply> {
        if !model_name(model) {
            return Err("invalid decisions model ID".into());
        }
        let state_text =
            serde_json::to_string(&state).map_err(|_| "cannot serialize decisions state")?;
        let questions_text = serde_json::to_string(&questions)
            .map_err(|_| "cannot serialize decisions questions")?;
        credential_check(&state_text)?;
        credential_check(&questions_text)?;
        let body = json!({
            "model": model,
            "state": state,
            "questions": questions
        });
        let (payload, duration_ms) = self.dispatch(dir, DECISIONS_ENDPOINT, &body)?;
        let reply = parse_decisions_reply(&payload, model, duration_ms)?;
        save_json(&dir.join("receipt.json"), &reply.receipt)?;
        credential_check(&reply.raw)?;
        if reply.receipt.reported_cost_usd.is_none() {
            return Err(
                "OpenRouter Decisions response omitted usage cost metadata; fail closed".into(),
            );
        }
        Ok(reply)
    }
}

pub fn parse_chat_reply(raw: &str, requested: &str, duration_ms: u64) -> Result<Reply> {
    let value: Value =
        serde_json::from_str(raw).map_err(|_| "OpenRouter returned malformed JSON")?;
    if !value["error"].is_null() {
        return Err("OpenRouter returned an error; details suppressed".into());
    }
    let choices = value["choices"].as_array().ok_or("missing model choices")?;
    if choices.len() != 1 {
        return Err("expected exactly one model choice".into());
    }
    let choice = &choices[0];
    if !choice["error"].is_null() || !choice["message"]["refusal"].is_null() {
        return Err("model error or refusal".into());
    }
    let finish = choice["finish_reason"]
        .as_str()
        .ok_or("missing model finish reason")?;
    if !["stop", "length"].contains(&finish) {
        return Err("model did not complete normally".into());
    }
    let content = choice["message"]["content"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let cost = value
        .pointer("/usage/cost")
        .and_then(Value::as_f64)
        .filter(|c| c.is_finite() && *c >= 0.0);
    let upstream_cost_usd = value
        .pointer("/usage/cost_details/upstream_inference_cost")
        .and_then(Value::as_f64)
        .filter(|c| c.is_finite() && *c >= 0.0);
    Ok(Reply {
        content,
        receipt: Receipt {
            api: "chat".into(),
            requested_model: requested.into(),
            returned_model: value["model"]
                .as_str()
                .ok_or("missing returned model ID")?
                .into(),
            finish_reason: finish.into(),
            reported_cost_usd: cost,
            upstream_cost_usd,
            total_tokens: value.pointer("/usage/total_tokens").and_then(Value::as_u64),
            prompt_tokens: value
                .pointer("/usage/prompt_tokens")
                .and_then(Value::as_u64),
            completion_tokens: value
                .pointer("/usage/completion_tokens")
                .and_then(Value::as_u64),
            reasoning_tokens: value
                .pointer("/usage/completion_tokens_details/reasoning_tokens")
                .and_then(Value::as_u64),
            duration_ms,
        },
    })
}

pub fn parse_decisions_reply(
    raw: &str,
    requested: &str,
    duration_ms: u64,
) -> Result<DecisionReply> {
    let value: Value =
        serde_json::from_str(raw).map_err(|_| "OpenRouter Decisions returned malformed JSON")?;
    if !value["error"].is_null() {
        return Err("OpenRouter Decisions returned an error; details suppressed".into());
    }
    let answers = value["answers"]
        .as_object()
        .ok_or("missing decisions answers object")?
        .clone();
    let input_tokens = value.pointer("/usage/input_tokens").and_then(Value::as_u64);
    let output_tokens = value
        .pointer("/usage/output_tokens")
        .and_then(Value::as_u64);
    let total_tokens = match (input_tokens, output_tokens) {
        (Some(i), Some(o)) => i.checked_add(o),
        (Some(i), None) => Some(i),
        _ => None,
    };
    let cost = value
        .pointer("/usage/cost")
        .and_then(Value::as_f64)
        .filter(|c| c.is_finite() && *c >= 0.0);
    let upstream_cost_usd = value
        .pointer("/usage/cost_details/upstream_inference_cost")
        .and_then(Value::as_f64)
        .filter(|c| c.is_finite() && *c >= 0.0);
    Ok(DecisionReply {
        raw: raw.to_owned(),
        answers,
        receipt: Receipt {
            api: "decisions".into(),
            requested_model: requested.into(),
            returned_model: value["model"]
                .as_str()
                .ok_or("missing returned model ID")?
                .into(),
            finish_reason: "stop".into(),
            reported_cost_usd: cost,
            upstream_cost_usd,
            total_tokens,
            prompt_tokens: input_tokens,
            completion_tokens: output_tokens,
            reasoning_tokens: None,
            duration_ms,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_chat_reply_with_byok_upstream_cost() {
        let raw = json!({
            "model": "anthropic/claude-sonnet-4.6",
            "choices": [{"finish_reason": "stop", "message": {"content": "{\"verdict\":\"PASS\"}"}}],
            "usage": {
                "cost": 0.0,
                "cost_details": { "upstream_inference_cost": 0.0185 },
                "total_tokens": 2200,
                "prompt_tokens": 1800,
                "completion_tokens": 400
            }
        })
        .to_string();
        let reply = parse_chat_reply(&raw, "anthropic/claude-sonnet-4.6", 1200).unwrap();
        assert_eq!(reply.receipt.reported_cost_usd, Some(0.0));
        assert_eq!(reply.receipt.upstream_cost_usd, Some(0.0185));
        assert_eq!(reply.receipt.duration_ms, 1200);
    }

    #[test]
    fn parses_decisions_reply_and_fails_closed_on_refusal() {
        let raw = json!({
            "model": "google/gemini-decision-1",
            "answers": {
                "verdict": {"type": "choice", "choice": "fail", "confidence": 0.91, "probabilities": {"pass": 0.09, "fail": 0.91}},
                "score": {"type": "score", "score": 6.4, "confidence": 0.85},
                "blocked": {"type": "refusal"}
            },
            "usage": {"cost": 0.002, "input_tokens": 10000, "output_tokens": 20}
        })
        .to_string();
        let reply = parse_decisions_reply(&raw, "google/gemini-decision-1", 400).unwrap();
        let v = ChoiceDecision::parse(&reply.answers, "verdict", &["pass", "fail"]).unwrap();
        assert_eq!(v.choice, "fail");
        let s = ScoreDecision::parse(&reply.answers, "score", 10).unwrap();
        assert_eq!(s.rounded, 6);
        assert!(ChoiceDecision::parse(&reply.answers, "blocked", &["pass", "fail"]).is_err());
    }
}
