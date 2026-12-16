use crate::cost::MAX_PROMPT_BYTES;
use crate::evidence::Evidence;
use crate::manifest::{AgentApi, AgentBundle, ApplicabilityGateSpec, ResolvedAgent};
use crate::model::{ChoiceDecision, OpenRouterClient, Receipt, ScoreDecision};
use crate::{ensure_private_dir, read_bounded, save_json, Result, MAX_BYTES};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;

pub const GATE_SUMMARY_MAX_BYTES: usize = 32_768;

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
pub struct GateOutcome {
    pub model: String,
    pub applicable: bool,
    pub choice: String,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<Receipt>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentResult {
    pub agent: String,
    pub title: String,
    pub blocking: bool,
    pub api: AgentApi,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate: Option<GateOutcome>,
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

pub fn build_chat_prompts(bundle: &AgentBundle, evidence: &Evidence) -> Result<(String, String)> {
    let mut system = String::new();
    system.push_str(&bundle.agent.system_prompt);
    system.push_str("\n\n## Role\n");
    system.push_str(&format!(
        "- Agent: {} ({})\n- Pass score threshold: {}/10\n",
        bundle.agent.id, bundle.agent.title, bundle.agent.pass_score
    ));
    if !bundle.agent.focus.is_empty() {
        system.push_str("\n## Focus Areas\n");
        for item in &bundle.agent.focus {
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
        - If the diff is clean under your agent's scope, return findings: [] and verdict: \"PASS\".\n",
    );

    let max_user_bytes = MAX_PROMPT_BYTES
        .saturating_sub(system.len())
        .saturating_sub(1024);
    if max_user_bytes < 4096 {
        return Err(format!(
            "agent '{}' system prompt ({} bytes) leaves insufficient space for PR evidence",
            bundle.agent.id,
            system.len()
        ));
    }
    let user = evidence.render_packet(max_user_bytes)?;
    Ok((system, user))
}

pub fn build_gate_payload(
    agent: &ResolvedAgent,
    gate: &ApplicabilityGateSpec,
    evidence: &Evidence,
) -> Result<(Value, Value)> {
    let summary = evidence.render_gate_summary(GATE_SUMMARY_MAX_BYTES);
    let state = json!({
        "agent": agent.id,
        "agent_title": agent.title,
        "agent_description": agent.description,
        "criteria": gate.prompt,
        "pr_summary": summary
    });
    let questions = json!({
        "applicable": {
            "type": "choice",
            "instructions": format!(
                "{} Evaluate strictly from the PR titles, changed file paths, PR descriptions, and diff excerpts in pr_summary.",
                gate.prompt
            ),
            "criteria": {
                "applicable": "At least one pull request in pr_summary matches the applicability criteria and should be reviewed by this agent.",
                "not_applicable": "None of the pull requests in pr_summary match the applicability criteria; this agent should be skipped."
            }
        }
    });
    Ok((state, questions))
}

fn score_scale(pass_score: u8) -> Vec<String> {
    vec![
        "0: completely fails or contradicts critical requirements".into(),
        "1: severe violations across almost all requirements".into(),
        "2: major required criteria missing or contradicted".into(),
        "3: multiple important requirements unmet".into(),
        "4: partial attempt with key requirements missing".into(),
        "5: half-complete compliance with material gaps".into(),
        "6: most requirements attempted but at least one key check is flawed or incomplete".into(),
        "7: close to passing but falls short of full compliance".into(),
        format!(
            "8: passes cleanly with minor non-blocking rough edges (threshold {pass_score}/10)"
        ),
        "9: strong pass, all applicable requirements clearly met in supplied source".into(),
        "10: exemplary pass, thorough and unambiguous compliance across every requirement".into(),
    ]
}

pub fn build_decisions_payload(
    bundle: &AgentBundle,
    evidence: &Evidence,
) -> Result<(Value, Value)> {
    let (system, packet) = build_chat_prompts(bundle, evidence)?;
    let state = json!({
        "agent": bundle.agent.id,
        "instructions": system,
        "evidence": packet
    });
    let mut questions = serde_json::Map::new();
    questions.insert(
        "verdict".into(),
        json!({
            "type": "choice",
            "instructions": format!(
                "As the '{}' review agent, evaluate whether this PR passes (score >= {}/10 with no blocking violations) or fails based strictly on supplied source evidence.",
                bundle.agent.id, bundle.agent.pass_score
            ),
            "criteria": {
                "pass": "All applicable checks and ADRs pass with no blocking violations.",
                "fail": "One or more blocking bugs, invariant violations, or ADR failures exist in supplied source."
            }
        }),
    );
    questions.insert(
        "score".into(),
        json!({
            "type": "score",
            "instructions": format!(
                "Rate this PR from 0 to 10 strictly from the '{}' agent's perspective (pass threshold {}/10).",
                bundle.agent.id, bundle.agent.pass_score
            ),
            "criteria": score_scale(bundle.agent.pass_score)
        }),
    );
    for adr in &bundle.adrs {
        questions.insert(
            format!("adr_{}", adr.id),
            json!({
                "type": "choice",
                "instructions": format!(
                    "Evaluate ADR {} ({}) strictly against the supplied diff and source files.",
                    adr.id, adr.title
                ),
                "criteria": {
                    "pass": "ADR applies and supplied evidence satisfies its requirements.",
                    "fail": "ADR applies and supplied evidence violates its requirements.",
                    "not_applicable": "ADR does not apply to the changed files or behavior in this PR."
                }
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
    let bundle: AgentBundle = serde_json::from_str(&read_bounded(bundle_path, MAX_BYTES)?)
        .map_err(|_| "invalid worker agent bundle JSON")?;
    let evidence: Evidence = serde_json::from_str(&read_bounded(evidence_path, MAX_BYTES)?)
        .map_err(|_| "invalid worker evidence JSON")?;
    let pid = std::process::id();

    let outcome = execute_agent(&bundle, &evidence, out_dir, pid);
    match outcome {
        Ok(result) => {
            save_json(&out_dir.join("result.json"), &result)?;
            Ok(())
        }
        Err(err) => {
            let receipt = read_bounded(&out_dir.join("receipt.json"), 64 * 1024)
                .ok()
                .and_then(|raw| serde_json::from_str::<Receipt>(&raw).ok());
            let gate = read_bounded(&out_dir.join("gate/outcome.json"), 64 * 1024)
                .ok()
                .and_then(|raw| serde_json::from_str::<GateOutcome>(&raw).ok())
                .or_else(|| {
                    let gate_receipt = read_bounded(&out_dir.join("gate/receipt.json"), 64 * 1024)
                        .ok()
                        .and_then(|raw| serde_json::from_str::<Receipt>(&raw).ok())?;
                    let model = bundle
                        .agent
                        .applicability_gate
                        .as_ref()
                        .map(|g| g.model.clone())
                        .unwrap_or_else(|| gate_receipt.requested_model.clone());
                    Some(GateOutcome {
                        model,
                        applicable: false,
                        choice: "error".into(),
                        summary: format!("Gate failed: {err}"),
                        receipt: Some(gate_receipt),
                    })
                });
            let failed = AgentResult {
                agent: bundle.agent.id.clone(),
                title: bundle.agent.title.clone(),
                blocking: bundle.agent.blocking,
                api: bundle.agent.api,
                model: bundle.effective_model.clone(),
                worker_pid: pid,
                status: "failed".into(),
                verdict: "ERROR".into(),
                score: None,
                pass_score: bundle.agent.pass_score,
                summary: format!("Worker failed: {err}"),
                findings: Vec::new(),
                adr_assessments: Vec::new(),
                prompt_bytes: 0,
                estimated_usd: bundle.estimated_usd,
                receipt,
                gate,
                error: Some(err.clone()),
            };
            let _ = save_json(&out_dir.join("result.json"), &failed);
            Err(err)
        }
    }
}

fn evaluate_applicability_gate(
    bundle: &AgentBundle,
    gate: &ApplicabilityGateSpec,
    evidence: &Evidence,
    out_dir: &Path,
) -> Result<(GateOutcome, usize)> {
    let (state, questions) = build_gate_payload(&bundle.agent, gate, evidence)?;
    let gate_bytes = serde_json::to_string(&state)
        .map_err(|_| "cannot measure gate decisions state")?
        .len()
        + serde_json::to_string(&questions)
            .map_err(|_| "cannot measure gate decisions questions")?
            .len();

    if bundle.dry_run {
        return Ok((
            GateOutcome {
                model: gate.model.clone(),
                applicable: true,
                choice: "dry_run".into(),
                summary: format!(
                    "Dry-run validated applicability gate ({gate_bytes} bytes, est. ${:.4}).",
                    bundle.gate_estimated_usd
                ),
                receipt: None,
            },
            gate_bytes,
        ));
    }

    let gate_dir = out_dir.join("gate");
    ensure_private_dir(&gate_dir)?;
    let client = OpenRouterClient::from_env(gate.timeout_seconds)?;
    let reply = client.call_decisions(&gate_dir, &gate.model, state, questions)?;
    let decision = ChoiceDecision::parse(
        &reply.answers,
        "applicable",
        &["applicable", "not_applicable"],
    )?;
    let outcome = GateOutcome {
        model: gate.model.clone(),
        applicable: decision.choice == "applicable",
        choice: decision.choice.clone(),
        summary: decision.format_summary(),
        receipt: Some(reply.receipt),
    };
    save_json(&gate_dir.join("outcome.json"), &outcome)?;
    Ok((outcome, gate_bytes))
}

fn execute_agent(
    bundle: &AgentBundle,
    evidence: &Evidence,
    out_dir: &Path,
    pid: u32,
) -> Result<AgentResult> {
    let gate_outcome = if let Some(gate) = &bundle.agent.applicability_gate {
        let (outcome, gate_bytes) = evaluate_applicability_gate(bundle, gate, evidence, out_dir)?;
        if !bundle.dry_run && !outcome.applicable {
            return Ok(AgentResult {
                agent: bundle.agent.id.clone(),
                title: bundle.agent.title.clone(),
                blocking: bundle.agent.blocking,
                api: bundle.agent.api,
                model: bundle.effective_model.clone(),
                worker_pid: pid,
                status: "skipped".into(),
                verdict: "NOT_APPLICABLE".into(),
                score: None,
                pass_score: bundle.agent.pass_score,
                summary: format!(
                    "Skipped by applicability gate ({}): {}.",
                    outcome.model, outcome.summary
                ),
                findings: Vec::new(),
                adr_assessments: Vec::new(),
                prompt_bytes: gate_bytes,
                estimated_usd: bundle.estimated_usd,
                receipt: None,
                gate: Some(outcome),
                error: None,
            });
        }
        Some(outcome)
    } else {
        None
    };

    match bundle.agent.api {
        AgentApi::Chat => {
            let (system, user) = build_chat_prompts(bundle, evidence)?;
            let prompt_bytes = system.len() + user.len();
            if bundle.dry_run {
                let gate_note = gate_outcome
                    .as_ref()
                    .map(|g| format!("; gated by {}", g.model))
                    .unwrap_or_default();
                return Ok(AgentResult {
                    agent: bundle.agent.id.clone(),
                    title: bundle.agent.title.clone(),
                    blocking: bundle.agent.blocking,
                    api: bundle.agent.api,
                    model: bundle.effective_model.clone(),
                    worker_pid: pid,
                    status: "dry_run".into(),
                    verdict: "DRY_RUN".into(),
                    score: None,
                    pass_score: bundle.agent.pass_score,
                    summary: format!(
                        "Dry-run validated ({prompt_bytes} prompt bytes, {} skills, {} ADRs, est. ${:.4}{gate_note}).",
                        bundle.skills.len(),
                        bundle.adrs.len(),
                        bundle.estimated_usd
                    ),
                    findings: Vec::new(),
                    adr_assessments: Vec::new(),
                    prompt_bytes,
                    estimated_usd: bundle.estimated_usd,
                    receipt: None,
                    gate: gate_outcome,
                    error: None,
                });
            }
            let client = OpenRouterClient::from_env(bundle.timeout_seconds)?;
            let reply = client.call_chat(
                out_dir,
                &bundle.effective_model,
                &system,
                &user,
                bundle.agent.max_output_tokens,
                bundle.agent.reasoning_effort.as_deref(),
                review_schema(),
            )?;
            let parsed: ChatReviewPayload = parse_json_content(&reply.content)?;
            let mut verdict = parsed.verdict;
            if parsed.score < bundle.agent.pass_score
                || parsed.adr_assessments.iter().any(|a| a.status == "FAIL")
            {
                verdict = "FAIL".into();
            }
            if !["PASS", "FAIL"].contains(&verdict.as_str()) || parsed.score > 10 {
                return Err("model returned invalid verdict or out-of-range score".into());
            }
            Ok(AgentResult {
                agent: bundle.agent.id.clone(),
                title: bundle.agent.title.clone(),
                blocking: bundle.agent.blocking,
                api: bundle.agent.api,
                model: bundle.effective_model.clone(),
                worker_pid: pid,
                status: "completed".into(),
                verdict,
                score: Some(parsed.score),
                pass_score: bundle.agent.pass_score,
                summary: parsed.summary,
                findings: parsed.findings,
                adr_assessments: parsed.adr_assessments,
                prompt_bytes,
                estimated_usd: bundle.estimated_usd,
                receipt: Some(reply.receipt),
                gate: gate_outcome,
                error: None,
            })
        }
        AgentApi::Decisions => {
            let (state, questions) = build_decisions_payload(bundle, evidence)?;
            let prompt_bytes = serde_json::to_string(&state)
                .map_err(|_| "cannot measure decisions state")?
                .len()
                + serde_json::to_string(&questions)
                    .map_err(|_| "cannot measure decisions questions")?
                    .len();
            if bundle.dry_run {
                let gate_note = gate_outcome
                    .as_ref()
                    .map(|g| format!("; gated by {}", g.model))
                    .unwrap_or_default();
                return Ok(AgentResult {
                    agent: bundle.agent.id.clone(),
                    title: bundle.agent.title.clone(),
                    blocking: bundle.agent.blocking,
                    api: bundle.agent.api,
                    model: bundle.effective_model.clone(),
                    worker_pid: pid,
                    status: "dry_run".into(),
                    verdict: "DRY_RUN".into(),
                    score: None,
                    pass_score: bundle.agent.pass_score,
                    summary: format!(
                        "Dry-run validated Decisions payload ({prompt_bytes} bytes, {} ADRs, est. ${:.4}{gate_note}).",
                        bundle.adrs.len(),
                        bundle.estimated_usd
                    ),
                    findings: Vec::new(),
                    adr_assessments: Vec::new(),
                    prompt_bytes,
                    estimated_usd: bundle.estimated_usd,
                    receipt: None,
                    gate: gate_outcome,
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
                && score.rounded >= bundle.agent.pass_score
                && !any_adr_fail;
            Ok(AgentResult {
                agent: bundle.agent.id.clone(),
                title: bundle.agent.title.clone(),
                blocking: bundle.agent.blocking,
                api: bundle.agent.api,
                model: bundle.effective_model.clone(),
                worker_pid: pid,
                status: "completed".into(),
                verdict: if passed { "PASS" } else { "FAIL" }.into(),
                score: Some(score.rounded),
                pass_score: bundle.agent.pass_score,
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
                gate: gate_outcome,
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
