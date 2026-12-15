use crate::cost::MAX_PROMPT_BYTES;
use crate::evidence::Evidence;
use crate::model::{ChoiceDecision, OpenRouterClient, Receipt, ScoreDecision};
use crate::persona::{PersonaApi, PersonaBundle};
use crate::{read_bounded, save_json, Result, MAX_BYTES};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Critical,
    High,
    Medium,
    Low,
    Info,
}

impl Severity {
    pub fn rank(self) -> u8 {
        match self {
            Self::Critical => 0,
            Self::High => 1,
            Self::Medium => 2,
            Self::Low => 3,
            Self::Info => 4,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Critical => "CRITICAL",
            Self::High => "HIGH",
            Self::Medium => "MEDIUM",
            Self::Low => "LOW",
            Self::Info => "INFO",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Finding {
    pub severity: Severity,
    pub title: String,
    pub file: String,
    pub line: Option<u32>,
    pub adr_id: Option<String>,
    pub evidence: String,
    pub suggestion: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdrAssessment {
    pub adr_id: String,
    pub status: String,
    pub basis: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersonaResult {
    pub persona: String,
    pub title: String,
    pub blocking: bool,
    pub api: PersonaApi,
    pub model: String,
    pub worker_pid: u32,
    pub status: String,
    pub verdict: String,
    pub score: Option<u8>,
    pub pass_score: u8,
    pub summary: String,
    pub findings: Vec<Finding>,
    pub adr_assessments: Vec<AdrAssessment>,
    pub prompt_bytes: usize,
    pub estimated_usd: f64,
    pub receipt: Option<Receipt>,
    pub error: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ChatReviewPayload {
    verdict: String,
    score: u8,
    summary: String,
    findings: Vec<Finding>,
    adr_assessments: Vec<AdrAssessment>,
}

pub fn build_chat_prompts(bundle: &PersonaBundle, evidence: &Evidence) -> Result<(String, String)> {
    let mut system = String::new();
    system.push_str(&bundle.config.system_prompt);
    system.push_str("\n\n## Role\n");
    system.push_str(&format!(
        "- Persona: {} ({})\n- Pass score threshold: {}/10\n",
        bundle.config.name, bundle.config.title, bundle.config.pass_score
    ));
    if !bundle.config.focus.is_empty() {
        system.push_str("\n## Focus Areas\n");
        for item in &bundle.config.focus {
            system.push_str(&format!("- {item}\n"));
        }
    }
    if !bundle.skills.is_empty() {
        system.push_str("\n## Skills\n");
        for skill in &bundle.skills {
            system.push_str(&format!(
                "\n### Skill: {} ({})\n{}\n",
                skill.id, skill.source_ref, skill.content
            ));
        }
    }
    if !bundle.adrs.is_empty() {
        system.push_str("\n## ADRs to Enforce\n");
        for adr in &bundle.adrs {
            system.push_str(&format!(
                "\n### ADR {}: {} ({})\n{}\n",
                adr.id, adr.title, adr.source_ref, adr.content
            ));
        }
    }
    system.push_str(
        "\n## Output Rules\n\
        - Return valid JSON matching the strict schema.\n\
        - Ground every finding in exact file paths and short verbatim excerpts from the evidence packet.\n\
        - Set verdict to \"FAIL\" if score < pass_score or if any critical/high finding violates a required invariant or ADR; otherwise \"PASS\".\n\
        - For every attached ADR, include an entry in adr_assessments with status \"PASS\", \"FAIL\", or \"NOT_APPLICABLE\". If no ADRs are attached, return an empty adr_assessments array.\n\
        - If the diff is clean under your persona's scope, return findings: [] and verdict: \"PASS\".\n",
    );

    let max_user_bytes = MAX_PROMPT_BYTES
        .saturating_sub(system.len())
        .saturating_sub(1024);
    if max_user_bytes < 4096 {
        return Err(format!(
            "persona '{}' system prompt ({} bytes) leaves insufficient space for PR evidence",
            bundle.config.name,
            system.len()
        ));
    }
    let user = evidence.render_packet(max_user_bytes)?;
    Ok((system, user))
}

pub fn build_decisions_payload(
    bundle: &PersonaBundle,
    evidence: &Evidence,
) -> Result<(Value, Value)> {
    let (system, packet) = build_chat_prompts(bundle, evidence)?;
    let state = json!({
        "persona": bundle.config.name,
        "instructions": system,
        "evidence": packet
    });
    let mut questions = serde_json::Map::new();
    questions.insert(
        "verdict".into(),
        json!({
            "type": "choice",
            "prompt": format!(
                "As the '{}' review persona, does this PR pass (score >= {}/10 with no blocking violations) or fail?",
                bundle.config.name, bundle.config.pass_score
            ),
            "choices": ["pass", "fail"]
        }),
    );
    questions.insert(
        "score".into(),
        json!({
            "type": "score",
            "prompt": format!(
                "Rate this PR from 0 to 10 strictly from the '{}' persona's perspective.",
                bundle.config.name
            ),
            "min": 0,
            "max": 10
        }),
    );
    for adr in &bundle.adrs {
        questions.insert(
            format!("adr_{}", adr.id),
            json!({
                "type": "choice",
                "prompt": format!(
                    "Evaluate ADR {} ({}): does this PR pass, fail, or is the ADR not_applicable?",
                    adr.id, adr.title
                ),
                "choices": ["pass", "fail", "not_applicable"]
            }),
        );
    }
    Ok((state, Value::Object(questions)))
}

fn review_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["verdict", "score", "summary", "findings", "adr_assessments"],
        "properties": {
            "verdict": { "type": "string", "enum": ["PASS", "FAIL"] },
            "score": { "type": "integer", "minimum": 0, "maximum": 10 },
            "summary": { "type": "string" },
            "findings": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["severity", "title", "file", "line", "adr_id", "evidence", "suggestion"],
                    "properties": {
                        "severity": { "type": "string", "enum": ["critical", "high", "medium", "low", "info"] },
                        "title": { "type": "string" },
                        "file": { "type": "string" },
                        "line": { "type": ["integer", "null"] },
                        "adr_id": { "type": ["string", "null"] },
                        "evidence": { "type": "string" },
                        "suggestion": { "type": "string" }
                    }
                }
            },
            "adr_assessments": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["adr_id", "status", "basis"],
                    "properties": {
                        "adr_id": { "type": "string" },
                        "status": { "type": "string", "enum": ["PASS", "FAIL", "NOT_APPLICABLE"] },
                        "basis": { "type": "string" }
                    }
                }
            }
        }
    })
}

pub fn run_worker(bundle_path: &Path, evidence_path: &Path, out_dir: &Path) -> Result<()> {
    let bundle: PersonaBundle = serde_json::from_str(&read_bounded(bundle_path, MAX_BYTES)?)
        .map_err(|_| "invalid worker persona bundle JSON")?;
    let evidence: Evidence = serde_json::from_str(&read_bounded(evidence_path, MAX_BYTES)?)
        .map_err(|_| "invalid worker evidence JSON")?;
    let pid = std::process::id();

    let outcome = execute_persona(&bundle, &evidence, out_dir, pid);
    match outcome {
        Ok(result) => {
            save_json(&out_dir.join("result.json"), &result)?;
            Ok(())
        }
        Err(err) => {
            let receipt = read_bounded(&out_dir.join("receipt.json"), 64 * 1024)
                .ok()
                .and_then(|raw| serde_json::from_str::<Receipt>(&raw).ok());
            let failed = PersonaResult {
                persona: bundle.config.name.clone(),
                title: bundle.config.title.clone(),
                blocking: bundle.config.blocking,
                api: bundle.config.api,
                model: bundle.effective_model.clone(),
                worker_pid: pid,
                status: "failed".into(),
                verdict: "ERROR".into(),
                score: None,
                pass_score: bundle.config.pass_score,
                summary: format!("Worker failed: {err}"),
                findings: Vec::new(),
                adr_assessments: Vec::new(),
                prompt_bytes: 0,
                estimated_usd: bundle.estimated_usd,
                receipt,
                error: Some(err.clone()),
            };
            let _ = save_json(&out_dir.join("result.json"), &failed);
            Err(err)
        }
    }
}

fn execute_persona(
    bundle: &PersonaBundle,
    evidence: &Evidence,
    out_dir: &Path,
    pid: u32,
) -> Result<PersonaResult> {
    match bundle.config.api {
        PersonaApi::Chat => {
            let (system, user) = build_chat_prompts(bundle, evidence)?;
            let prompt_bytes = system.len() + user.len();
            if bundle.dry_run {
                return Ok(PersonaResult {
                    persona: bundle.config.name.clone(),
                    title: bundle.config.title.clone(),
                    blocking: bundle.config.blocking,
                    api: bundle.config.api,
                    model: bundle.effective_model.clone(),
                    worker_pid: pid,
                    status: "dry_run".into(),
                    verdict: "DRY_RUN".into(),
                    score: None,
                    pass_score: bundle.config.pass_score,
                    summary: format!(
                        "Dry-run validated ({prompt_bytes} prompt bytes, {} skills, {} ADRs, est. ${:.4}).",
                        bundle.skills.len(),
                        bundle.adrs.len(),
                        bundle.estimated_usd
                    ),
                    findings: Vec::new(),
                    adr_assessments: Vec::new(),
                    prompt_bytes,
                    estimated_usd: bundle.estimated_usd,
                    receipt: None,
                    error: None,
                });
            }
            let client = OpenRouterClient::from_env(bundle.timeout_seconds)?;
            let reply = client.call_chat(
                out_dir,
                &bundle.effective_model,
                &system,
                &user,
                bundle.config.max_output_tokens,
                bundle.config.reasoning_effort.as_deref(),
                review_schema(),
            )?;
            let parsed: ChatReviewPayload = parse_json_content(&reply.content)?;
            let mut verdict = parsed.verdict;
            if parsed.score < bundle.config.pass_score
                || parsed.adr_assessments.iter().any(|a| a.status == "FAIL")
            {
                verdict = "FAIL".into();
            }
            if !["PASS", "FAIL"].contains(&verdict.as_str()) || parsed.score > 10 {
                return Err("model returned invalid verdict or out-of-range score".into());
            }
            Ok(PersonaResult {
                persona: bundle.config.name.clone(),
                title: bundle.config.title.clone(),
                blocking: bundle.config.blocking,
                api: bundle.config.api,
                model: bundle.effective_model.clone(),
                worker_pid: pid,
                status: "completed".into(),
                verdict,
                score: Some(parsed.score),
                pass_score: bundle.config.pass_score,
                summary: parsed.summary,
                findings: parsed.findings,
                adr_assessments: parsed.adr_assessments,
                prompt_bytes,
                estimated_usd: bundle.estimated_usd,
                receipt: Some(reply.receipt),
                error: None,
            })
        }
        PersonaApi::Decisions => {
            let (state, questions) = build_decisions_payload(bundle, evidence)?;
            let prompt_bytes = serde_json::to_string(&state)
                .map_err(|_| "cannot measure decisions state")?
                .len()
                + serde_json::to_string(&questions)
                    .map_err(|_| "cannot measure decisions questions")?
                    .len();
            if bundle.dry_run {
                return Ok(PersonaResult {
                    persona: bundle.config.name.clone(),
                    title: bundle.config.title.clone(),
                    blocking: bundle.config.blocking,
                    api: bundle.config.api,
                    model: bundle.effective_model.clone(),
                    worker_pid: pid,
                    status: "dry_run".into(),
                    verdict: "DRY_RUN".into(),
                    score: None,
                    pass_score: bundle.config.pass_score,
                    summary: format!(
                        "Dry-run validated Decisions payload ({prompt_bytes} bytes, {} ADRs, est. ${:.4}).",
                        bundle.adrs.len(),
                        bundle.estimated_usd
                    ),
                    findings: Vec::new(),
                    adr_assessments: Vec::new(),
                    prompt_bytes,
                    estimated_usd: bundle.estimated_usd,
                    receipt: None,
                    error: None,
                });
            }
            let client = OpenRouterClient::from_env(bundle.timeout_seconds)?;
            let reply =
                client.call_decisions(out_dir, &bundle.effective_model, state, questions)?;
            let verdict_choice =
                ChoiceDecision::parse(&reply.answers, "verdict", &["pass", "fail"])?;
            let score = ScoreDecision::parse(&reply.answers, "score", 10)?;
            let mut adr_assessments = Vec::with_capacity(bundle.adrs.len());
            let mut findings = Vec::new();
            let mut any_adr_fail = false;
            for adr in &bundle.adrs {
                let key = format!("adr_{}", adr.id);
                let decision = ChoiceDecision::parse(
                    &reply.answers,
                    &key,
                    &["pass", "fail", "not_applicable"],
                )?;
                let status = match decision.choice.as_str() {
                    "pass" => "PASS",
                    "fail" => {
                        any_adr_fail = true;
                        findings.push(Finding {
                            severity: Severity::High,
                            title: format!("ADR {} violation: {}", adr.id, adr.title),
                            file: "(PR-level)".into(),
                            line: None,
                            adr_id: Some(adr.id.clone()),
                            evidence: decision.format_summary(),
                            suggestion: format!(
                                "Review changes against ADR {} ({}) before merging.",
                                adr.id, adr.source_ref
                            ),
                        });
                        "FAIL"
                    }
                    _ => "NOT_APPLICABLE",
                };
                adr_assessments.push(AdrAssessment {
                    adr_id: adr.id.clone(),
                    status: status.into(),
                    basis: decision.format_summary(),
                });
            }
            let passed = verdict_choice.choice == "pass"
                && score.rounded >= bundle.config.pass_score
                && !any_adr_fail;
            Ok(PersonaResult {
                persona: bundle.config.name.clone(),
                title: bundle.config.title.clone(),
                blocking: bundle.config.blocking,
                api: bundle.config.api,
                model: bundle.effective_model.clone(),
                worker_pid: pid,
                status: "completed".into(),
                verdict: if passed { "PASS" } else { "FAIL" }.into(),
                score: Some(score.rounded),
                pass_score: bundle.config.pass_score,
                summary: format!(
                    "Decisions API verdict: {}; score {:.2}/10 (rounded {}/10).",
                    verdict_choice.format_summary(),
                    score.score,
                    score.rounded
                ),
                findings,
                adr_assessments,
                prompt_bytes,
                estimated_usd: bundle.estimated_usd,
                receipt: Some(reply.receipt),
                error: None,
            })
        }
    }
}

fn parse_json_content<T: for<'de> Deserialize<'de>>(raw: &str) -> Result<T> {
    let trimmed = raw.trim();
    if let Ok(parsed) = serde_json::from_str::<T>(trimmed) {
        return Ok(parsed);
    }
    let stripped = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .and_then(|s| s.strip_suffix("```"))
        .map(str::trim)
        .unwrap_or(trimmed);
    serde_json::from_str::<T>(stripped)
        .map_err(|e| format!("model returned invalid structured review JSON: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_plain_and_fenced_json_payload() {
        let fenced = "```json\n{\"verdict\":\"PASS\",\"score\":9,\"summary\":\"Clean\",\"findings\":[],\"adr_assessments\":[]}\n```";
        let parsed: ChatReviewPayload = parse_json_content(fenced).unwrap();
        assert_eq!(parsed.verdict, "PASS");
        assert_eq!(parsed.score, 9);
    }
}
