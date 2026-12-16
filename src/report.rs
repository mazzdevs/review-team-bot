use crate::evidence::PrSnapshot;
use crate::manifest::{AgentApi, ManifestInfo};
use crate::worker::{AgentResult, Severity};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamFinding {
    pub agent: String,
    pub severity: Severity,
    pub title: String,
    pub file: String,
    pub line: Option<u32>,
    pub adr_id: Option<String>,
    pub evidence: String,
    pub suggestion: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamTotals {
    pub workers_spawned: usize,
    pub workers_completed: usize,
    #[serde(default)]
    pub workers_skipped: usize,
    pub workers_failed: usize,
    pub blocking_failures: usize,
    pub total_findings: usize,
    pub estimated_usd: f64,
    pub reported_cost_usd: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_cost_usd: Option<f64>,
    pub total_tokens: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamReport {
    pub schema_version: u8,
    pub manifest: ManifestInfo,
    pub verdict: String,
    pub prs: Vec<PrSnapshot>,
    pub agents: Vec<AgentResult>,
    pub merged_findings: Vec<TeamFinding>,
    pub totals: TeamTotals,
    pub limitations: Vec<String>,
}

impl TeamReport {
    pub fn merge(
        manifest: ManifestInfo,
        prs: Vec<PrSnapshot>,
        agents: Vec<AgentResult>,
        limitations: Vec<String>,
        dry_run: bool,
    ) -> Self {
        let workers_spawned = agents.len();
        let workers_failed = agents.iter().filter(|a| a.status == "failed").count();
        let workers_skipped = agents.iter().filter(|a| a.status == "skipped").count();
        let workers_completed = agents
            .iter()
            .filter(|a| a.status == "completed" || a.status == "dry_run")
            .count();
        let blocking_failures = agents
            .iter()
            .filter(|a| a.blocking && a.verdict == "FAIL")
            .count();

        let mut merged_findings = Vec::new();
        let mut estimated_usd = 0.0;
        let mut reported_cost_usd = 0.0;
        let mut upstream_sum = 0.0;
        let mut has_upstream = false;
        let mut total_tokens = 0_u64;

        for a in &agents {
            estimated_usd += a.estimated_usd;
            let receipts = [
                a.gate.as_ref().and_then(|g| g.receipt.as_ref()),
                a.receipt.as_ref(),
            ];
            for receipt in receipts.into_iter().flatten() {
                reported_cost_usd += receipt.reported_cost_usd.unwrap_or(0.0);
                if let Some(up) = receipt.upstream_cost_usd {
                    upstream_sum += up;
                    has_upstream = true;
                }
                total_tokens = total_tokens.saturating_add(receipt.total_tokens.unwrap_or(0));
            }
            for f in &a.findings {
                merged_findings.push(TeamFinding {
                    agent: a.agent.clone(),
                    severity: f.severity,
                    title: f.title.clone(),
                    file: f.file.clone(),
                    line: f.line,
                    adr_id: f.adr_id.clone(),
                    evidence: f.evidence.clone(),
                    suggestion: f.suggestion.clone(),
                });
            }
        }

        merged_findings.sort_by(|a, b| {
            a.severity
                .rank()
                .cmp(&b.severity.rank())
                .then_with(|| a.file.cmp(&b.file))
                .then_with(|| a.line.unwrap_or(0).cmp(&b.line.unwrap_or(0)))
                .then_with(|| a.agent.cmp(&b.agent))
                .then_with(|| a.title.cmp(&b.title))
        });

        let verdict = if workers_failed > 0 {
            "ERROR"
        } else if dry_run {
            "DRY_RUN"
        } else if blocking_failures > 0 {
            "FAIL"
        } else {
            "PASS"
        }
        .to_owned();

        let totals = TeamTotals {
            workers_spawned,
            workers_completed,
            workers_skipped,
            workers_failed,
            blocking_failures,
            total_findings: merged_findings.len(),
            estimated_usd,
            reported_cost_usd,
            upstream_cost_usd: has_upstream.then_some(upstream_sum),
            total_tokens,
        };

        Self {
            schema_version: 1,
            manifest,
            verdict,
            prs,
            agents,
            merged_findings,
            totals,
            limitations,
        }
    }

    pub fn to_markdown(&self, run_dir: &Path) -> String {
        let mut md = String::new();
        md.push_str(&format!("# Review Team Report — **{}**\n\n", self.verdict));
        md.push_str(&format!(
            "**Manifest:** `{}` (`{}`, sha256 `{}`)\n\n",
            self.manifest.name,
            self.manifest.source_ref,
            &self.manifest.sha256[..self.manifest.sha256.len().min(12)]
        ));

        md.push_str("## Pull Requests\n");
        for pr in &self.prs {
            md.push_str(&format!(
                "- `{}#{}` — {} (head `{}`, {} files, {} changed lines)\n",
                pr.reference.repo,
                pr.reference.number,
                pr.title,
                &pr.head[..pr.head.len().min(12)],
                pr.changed_files,
                pr.changed_lines
            ));
        }

        md.push_str("\n## Review Agents\n\n");
        md.push_str("| Agent | Model | API | PID | Status | Verdict | Score | Findings | Cost (OpenRouter) | Upstream (BYOK) | Duration |\n");
        md.push_str("|---|---|---|---|---|---|---:|---:|---:|---:|---:|\n");
        for a in &self.agents {
            let api = match a.api {
                AgentApi::Chat => "chat",
                AgentApi::Decisions => "decisions",
            };
            let score = a
                .score
                .map(|s| format!("{s}/10"))
                .unwrap_or_else(|| "—".into());
            let receipts: Vec<_> = [
                a.gate.as_ref().and_then(|g| g.receipt.as_ref()),
                a.receipt.as_ref(),
            ]
            .into_iter()
            .flatten()
            .collect();
            let cost = if receipts.iter().any(|r| r.reported_cost_usd.is_some()) {
                let sum: f64 = receipts.iter().filter_map(|r| r.reported_cost_usd).sum();
                format!("${sum:.4}")
            } else {
                format!("est ${:.4}", a.estimated_usd)
            };
            let upstream = if receipts.iter().any(|r| r.upstream_cost_usd.is_some()) {
                let sum: f64 = receipts.iter().filter_map(|r| r.upstream_cost_usd).sum();
                format!("${sum:.4}")
            } else {
                "—".into()
            };
            let dur = if !receipts.is_empty() {
                let sum: u64 = receipts.iter().map(|r| r.duration_ms).sum();
                format!("{sum} ms")
            } else {
                "—".into()
            };
            let role_tag = if a.blocking {
                a.agent.clone()
            } else {
                format!("{} *(advisory)*", a.agent)
            };
            md.push_str(&format!(
                "| `{role_tag}` | `{}` | `{api}` | {} | {} | **{}** | {} | {} | {} | {} | {} |\n",
                a.model,
                a.worker_pid,
                a.status,
                a.verdict,
                score,
                a.findings.len(),
                cost,
                upstream,
                dur
            ));
        }

        md.push_str(&format!(
            "\n**Totals:** {} workers ({} completed, {} skipped, {} failed) · {} findings · OpenRouter `${:.4}`",
            self.totals.workers_spawned,
            self.totals.workers_completed,
            self.totals.workers_skipped,
            self.totals.workers_failed,
            self.totals.total_findings,
            self.totals.reported_cost_usd
        ));
        if let Some(up) = self.totals.upstream_cost_usd {
            md.push_str(&format!(" · BYOK upstream `${up:.4}`"));
        }
        md.push_str(&format!(
            " · est. `${:.4}` · {} tokens\n",
            self.totals.estimated_usd, self.totals.total_tokens
        ));

        md.push_str("\n## Merged Findings\n\n");
        if self.merged_findings.is_empty() {
            md.push_str("_No findings reported._\n");
        } else {
            for (idx, f) in self.merged_findings.iter().enumerate() {
                let loc = match f.line {
                    Some(l) => format!("`{}:{}`", f.file, l),
                    None => format!("`{}`", f.file),
                };
                let adr = f
                    .adr_id
                    .as_deref()
                    .map(|id| format!(" · **ADR {id}**"))
                    .unwrap_or_default();
                md.push_str(&format!(
                    "### {}. [{}] `{}` — {}{}\n\n- **Location:** {}\n- **Evidence:** `{}`\n- **Suggestion:** {}\n\n",
                    idx + 1,
                    f.severity.label(),
                    f.agent,
                    f.title,
                    adr,
                    loc,
                    f.evidence.replace('\n', " "),
                    f.suggestion
                ));
            }
        }

        md.push_str("\n## Agent Notes & ADR Assessments\n\n");
        for a in &self.agents {
            md.push_str(&format!(
                "### `{}` — {} ({})\n\n{}\n\n",
                a.agent, a.title, a.verdict, a.summary
            ));
            if let Some(gate) = &a.gate {
                md.push_str(&format!(
                    "- **Applicability gate (`{}`):** `{}` — {}\n\n",
                    gate.model, gate.choice, gate.summary
                ));
            }
            if let Some(err) = &a.error {
                md.push_str(&format!("- **Error:** {err}\n\n"));
            }
            if !a.adr_assessments.is_empty() {
                for adr in &a.adr_assessments {
                    md.push_str(&format!(
                        "- **ADR {}:** `{}` — {}\n",
                        adr.adr_id, adr.status, adr.basis
                    ));
                }
                md.push('\n');
            }
        }

        md.push_str("## Limitations & Artifacts\n\n");
        for lim in &self.limitations {
            md.push_str(&format!("- {lim}\n"));
        }
        md.push_str(&format!("- Run directory: `{}`\n", run_dir.display()));
        md
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::Finding;

    fn sample_manifest_info() -> ManifestInfo {
        ManifestInfo {
            name: "default-review-team".into(),
            source_ref: "review-team.json".into(),
            sha256: "a".repeat(64),
        }
    }

    fn sample_agent(id: &str, verdict: &str, severity: Severity) -> AgentResult {
        AgentResult {
            agent: id.into(),
            title: id.into(),
            blocking: true,
            api: AgentApi::Chat,
            model: "a/b".into(),
            worker_pid: 100,
            status: "completed".into(),
            verdict: verdict.into(),
            score: Some(if verdict == "PASS" { 9 } else { 6 }),
            pass_score: 8,
            summary: "summary".into(),
            findings: vec![Finding {
                severity,
                title: format!("{id} issue"),
                file: "src/a.ts".into(),
                line: Some(10),
                adr_id: Some("0005".into()),
                evidence: "if (redundant)".into(),
                suggestion: "remove guard".into(),
            }],
            adr_assessments: Vec::new(),
            prompt_bytes: 1000,
            estimated_usd: 0.01,
            receipt: None,
            gate: None,
            error: None,
        }
    }

    #[test]
    fn deterministic_merge_orders_severity_and_fails_on_blocking_fail() {
        let a1 = sample_agent("correctness", "PASS", Severity::Low);
        let a2 = sample_agent("conciseness", "FAIL", Severity::High);
        let report = TeamReport::merge(
            sample_manifest_info(),
            Vec::new(),
            vec![a1, a2],
            Vec::new(),
            false,
        );
        assert_eq!(report.verdict, "FAIL");
        assert_eq!(report.merged_findings.len(), 2);
        assert_eq!(report.merged_findings[0].agent, "conciseness");
        assert_eq!(report.merged_findings[0].severity, Severity::High);
    }

    #[test]
    fn worker_failure_always_produces_error_verdict() {
        let mut a = sample_agent("correctness", "ERROR", Severity::Info);
        a.status = "failed".into();
        a.findings.clear();
        let report = TeamReport::merge(
            sample_manifest_info(),
            Vec::new(),
            vec![a],
            Vec::new(),
            false,
        );
        assert_eq!(report.verdict, "ERROR");
        assert_eq!(report.totals.workers_failed, 1);
    }

    #[test]
    fn skipped_agent_does_not_fail_team_and_rolls_up_gate_cost() {
        use crate::model::Receipt;
        use crate::worker::GateOutcome;

        let a1 = sample_agent("correctness", "PASS", Severity::Low);
        let mut skipped = sample_agent("snowflake-quality", "NOT_APPLICABLE", Severity::Info);
        skipped.status = "skipped".into();
        skipped.score = None;
        skipped.findings.clear();
        skipped.gate = Some(GateOutcome {
            model: "google/gemini-decision-1".into(),
            applicable: false,
            choice: "not_applicable".into(),
            summary: "not_applicable (p=0.98; conf=0.96)".into(),
            receipt: Some(Receipt {
                api: "decisions".into(),
                requested_model: "google/gemini-decision-1".into(),
                returned_model: "google/gemini-decision-1".into(),
                finish_reason: "stop".into(),
                reported_cost_usd: Some(0.0),
                upstream_cost_usd: Some(0.0004),
                total_tokens: Some(900),
                prompt_tokens: Some(890),
                completion_tokens: Some(10),
                reasoning_tokens: None,
                duration_ms: 350,
            }),
        });

        let report = TeamReport::merge(
            sample_manifest_info(),
            Vec::new(),
            vec![a1, skipped],
            Vec::new(),
            false,
        );
        assert_eq!(report.verdict, "PASS");
        assert_eq!(report.totals.workers_completed, 1);
        assert_eq!(report.totals.workers_skipped, 1);
        assert_eq!(report.totals.workers_failed, 0);
        assert_eq!(report.totals.upstream_cost_usd, Some(0.0004));
        assert_eq!(report.totals.total_tokens, 900);
    }
}
