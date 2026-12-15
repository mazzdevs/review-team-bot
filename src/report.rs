use crate::evidence::PrSnapshot;
use crate::worker::{PersonaResult, Severity};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamFinding {
    pub persona: String,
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
    pub verdict: String,
    pub prs: Vec<PrSnapshot>,
    pub personas: Vec<PersonaResult>,
    pub merged_findings: Vec<TeamFinding>,
    pub totals: TeamTotals,
    pub limitations: Vec<String>,
}

impl TeamReport {
    pub fn merge(
        prs: Vec<PrSnapshot>,
        personas: Vec<PersonaResult>,
        limitations: Vec<String>,
        dry_run: bool,
    ) -> Self {
        let workers_spawned = personas.len();
        let workers_failed = personas.iter().filter(|p| p.status == "failed").count();
        let workers_completed = personas
            .iter()
            .filter(|p| p.status == "completed" || p.status == "dry_run")
            .count();
        let blocking_failures = personas
            .iter()
            .filter(|p| p.blocking && p.verdict == "FAIL")
            .count();

        let mut merged_findings = Vec::new();
        let mut estimated_usd = 0.0;
        let mut reported_cost_usd = 0.0;
        let mut upstream_sum = 0.0;
        let mut has_upstream = false;
        let mut total_tokens = 0_u64;

        for p in &personas {
            estimated_usd += p.estimated_usd;
            if let Some(receipt) = &p.receipt {
                reported_cost_usd += receipt.reported_cost_usd.unwrap_or(0.0);
                if let Some(up) = receipt.upstream_cost_usd {
                    upstream_sum += up;
                    has_upstream = true;
                }
                total_tokens = total_tokens.saturating_add(receipt.total_tokens.unwrap_or(0));
            }
            for f in &p.findings {
                merged_findings.push(TeamFinding {
                    persona: p.persona.clone(),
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
                .then_with(|| a.persona.cmp(&b.persona))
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
            verdict,
            prs,
            personas,
            merged_findings,
            totals,
            limitations,
        }
    }

    pub fn to_markdown(&self, run_dir: &Path) -> String {
        let mut md = String::new();
        md.push_str(&format!("# Review Team Report — **{}**\n\n", self.verdict));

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

        md.push_str("\n## Persona Sub-Agents\n\n");
        md.push_str("| Persona | Model | API | PID | Status | Verdict | Score | Findings | Cost (OpenRouter) | Upstream (BYOK) | Duration |\n");
        md.push_str("|---|---|---|---|---|---|---:|---:|---:|---:|---:|\n");
        for p in &self.personas {
            let api = match p.api {
                crate::persona::PersonaApi::Chat => "chat",
                crate::persona::PersonaApi::Decisions => "decisions",
            };
            let score = p
                .score
                .map(|s| format!("{s}/10"))
                .unwrap_or_else(|| "—".into());
            let cost = p
                .receipt
                .as_ref()
                .and_then(|r| r.reported_cost_usd)
                .map(|c| format!("${c:.4}"))
                .unwrap_or_else(|| format!("est ${:.4}", p.estimated_usd));
            let upstream = p
                .receipt
                .as_ref()
                .and_then(|r| r.upstream_cost_usd)
                .map(|c| format!("${c:.4}"))
                .unwrap_or_else(|| "—".into());
            let dur = p
                .receipt
                .as_ref()
                .map(|r| format!("{} ms", r.duration_ms))
                .unwrap_or_else(|| "—".into());
            let role_tag = if p.blocking {
                p.persona.clone()
            } else {
                format!("{} *(advisory)*", p.persona)
            };
            md.push_str(&format!(
                "| `{role_tag}` | `{}` | `{api}` | {} | {} | **{}** | {} | {} | {} | {} | {} |\n",
                p.model,
                p.worker_pid,
                p.status,
                p.verdict,
                score,
                p.findings.len(),
                cost,
                upstream,
                dur
            ));
        }

        md.push_str(&format!(
            "\n**Totals:** {} workers ({} completed, {} failed) · {} findings · OpenRouter `${:.4}`",
            self.totals.workers_spawned,
            self.totals.workers_completed,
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
                    f.persona,
                    f.title,
                    adr,
                    loc,
                    f.evidence.replace('\n', " "),
                    f.suggestion
                ));
            }
        }

        md.push_str("\n## Persona Notes & ADR Assessments\n\n");
        for p in &self.personas {
            md.push_str(&format!(
                "### `{}` — {} ({})\n\n{}\n\n",
                p.persona, p.title, p.verdict, p.summary
            ));
            if let Some(err) = &p.error {
                md.push_str(&format!("- **Error:** {err}\n\n"));
            }
            if !p.adr_assessments.is_empty() {
                for a in &p.adr_assessments {
                    md.push_str(&format!(
                        "- **ADR {}:** `{}` — {}\n",
                        a.adr_id, a.status, a.basis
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
    use crate::persona::PersonaApi;
    use crate::worker::Finding;

    fn sample_persona(name: &str, verdict: &str, severity: Severity) -> PersonaResult {
        PersonaResult {
            persona: name.into(),
            title: name.into(),
            blocking: true,
            api: PersonaApi::Chat,
            model: "a/b".into(),
            worker_pid: 100,
            status: "completed".into(),
            verdict: verdict.into(),
            score: Some(if verdict == "PASS" { 9 } else { 6 }),
            pass_score: 8,
            summary: "summary".into(),
            findings: vec![Finding {
                severity,
                title: format!("{name} issue"),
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
            error: None,
        }
    }

    #[test]
    fn deterministic_merge_orders_severity_and_fails_on_blocking_fail() {
        let p1 = sample_persona("correctness", "PASS", Severity::Low);
        let p2 = sample_persona("conciseness", "FAIL", Severity::High);
        let report = TeamReport::merge(Vec::new(), vec![p1, p2], Vec::new(), false);
        assert_eq!(report.verdict, "FAIL");
        assert_eq!(report.merged_findings.len(), 2);
        assert_eq!(report.merged_findings[0].persona, "conciseness");
        assert_eq!(report.merged_findings[0].severity, Severity::High);
    }

    #[test]
    fn worker_failure_always_produces_error_verdict() {
        let mut p = sample_persona("correctness", "ERROR", Severity::Info);
        p.status = "failed".into();
        p.findings.clear();
        let report = TeamReport::merge(Vec::new(), vec![p], Vec::new(), false);
        assert_eq!(report.verdict, "ERROR");
        assert_eq!(report.totals.workers_failed, 1);
    }
}
