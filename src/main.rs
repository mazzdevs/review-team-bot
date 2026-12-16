use review_team_bot::cost::{self, Price};
use review_team_bot::evidence::{parse_local_dir, parse_pr, Evidence, PrRef};
use review_team_bot::manifest::{AgentApi, AgentBundle, LoadedManifest, ResolvedAgent};
use review_team_bot::model::{model_name, validate_api_key};
use review_team_bot::report::TeamReport;
use review_team_bot::worker::{
    build_chat_prompts, build_decisions_payload, build_gate_payload, run_worker, AgentResult,
};
use review_team_bot::{
    ensure_private_dir, private_dir, read_bounded, save, save_json, LockFile, Result,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};

fn usage() {
    eprintln!(
        "review-team-bot — parallel multi-agent Rust PR review CLI\n\n\
        USAGE:\n  \
          review-team-bot review --pr <owner/repo#num|url> --output <dir> [OPTIONS]\n  \
          review-team-bot manifest list [--manifest <path|github:repo@sha:path>] [--all]\n  \
          review-team-bot manifest validate [--manifest <path|github:repo@sha:path>] [--agent <id>]\n\n\
        REVIEW OPTIONS:\n  \
          --pr <ref>                  PR to review (repeatable: owner/repo#123 or GitHub PR URL)\n  \
          --output <dir>              Fresh 0700 directory for run artifacts and team reports\n  \
          --manifest <path|github:..> Single-JSON team manifest (default: ./review-team.json)\n  \
          --agent <id>                Agent id from manifest to deploy (repeatable; default: all enabled)\n  \
          --model <provider/id>       Override OpenRouter model for all deployed agents\n  \
          --model-for <id=model>      Override OpenRouter model for one agent (repeatable)\n  \
          --local-dir <[repo=]path>   Overlay uncommitted/untracked local working-tree edits\n  \
          --context <[repo::]path>    Additional repository file to include in the evidence packet\n  \
          --budget-usd <usd>          Override manifest admission budget (default from manifest or 4.00, max 4.00)\n  \
          --timeout-seconds <sec>     Override per-agent OpenRouter timeout in seconds (30..=1800)\n  \
          --state-dir <dir>           Directory for active.lock (default ~/.local/state/review-team-bot)\n  \
          --dry-run                   Resolve PR + manifest + pricing and spawn dry-run workers (0 paid calls)\n"
    );
}

fn default_state_dir() -> PathBuf {
    if let Ok(home) = std::env::var("HOME") {
        PathBuf::from(home).join(".local/state/review-team-bot")
    } else {
        PathBuf::from(".review-team-bot-state")
    }
}

fn next_arg(args: &[String], index: &mut usize, flag: &str) -> Result<String> {
    *index += 1;
    args.get(*index)
        .cloned()
        .ok_or_else(|| format!("missing value for {flag}"))
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first().map(String::as_str) else {
        usage();
        return ExitCode::from(1);
    };

    let code = match cmd {
        "-h" | "--help" | "help" => {
            usage();
            Ok(0)
        }
        "manifest" => cmd_manifest(&args[1..]),
        "review" => cmd_review(&args[1..]),
        "_worker" => cmd_worker(&args[1..]),
        other => Err(format!("unknown subcommand '{other}'; run --help")),
    };

    match code {
        Ok(c) => ExitCode::from(c),
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::from(1)
        }
    }
}

fn cmd_manifest(args: &[String]) -> Result<u8> {
    let sub = args.first().map(String::as_str).unwrap_or("list");
    let mut manifest_spec: Option<String> = None;
    let mut requested_agents: Vec<String> = Vec::new();
    let mut show_all = false;
    let mut i = if matches!(sub, "list" | "validate") {
        1
    } else {
        0
    };
    while i < args.len() {
        match args[i].as_str() {
            "--manifest" => manifest_spec = Some(next_arg(args, &mut i, "--manifest")?),
            "--agent" => requested_agents.push(next_arg(args, &mut i, "--agent")?),
            "--all" => show_all = true,
            other => return Err(format!("unknown manifest option '{other}'")),
        }
        i += 1;
    }

    let loaded = LoadedManifest::load(manifest_spec.as_deref())?;
    let budget = loaded.manifest.effective_budget(None)?;
    match sub {
        "validate" => {
            let selected = loaded.manifest.select_agents(&requested_agents)?;
            println!(
                "Validated manifest '{}' ({}, sha256 {}, budget=${:.2}) — {} agent(s) selected:",
                loaded.info.name,
                loaded.info.source_ref,
                &loaded.info.sha256[..12],
                budget,
                selected.len()
            );
            for a in &selected {
                let gate_str = a
                    .applicability_gate
                    .as_ref()
                    .map(|g| format!(", gate={}", g.model))
                    .unwrap_or_default();
                println!(
                    "  - {} (enabled={}, api={:?}, model={}, skills={}, adrs={}, blocking={}, timeout={}s{})",
                    a.id,
                    a.enabled,
                    a.api,
                    a.model.as_deref().unwrap_or("<env/cli>"),
                    a.skills.len(),
                    a.adrs.len(),
                    a.blocking,
                    a.timeout_seconds,
                    gate_str
                );
            }
            Ok(0)
        }
        _ => {
            let agents: Vec<ResolvedAgent> = if show_all {
                loaded.manifest.resolve_all_agents()
            } else {
                loaded.manifest.select_agents(&requested_agents)?
            };
            for a in &agents {
                let adr_list: Vec<&str> = a.adrs.iter().map(|d| d.id.as_str()).collect();
                println!(
                    "{}\tenabled={}\t{}\tmodel={}\tadrs=[{}]\t{}",
                    a.id,
                    a.enabled,
                    a.title,
                    a.model.as_deref().unwrap_or("<env/cli>"),
                    adr_list.join(","),
                    a.description
                );
            }
            Ok(0)
        }
    }
}

fn cmd_worker(args: &[String]) -> Result<u8> {
    let mut bundle = None;
    let mut evidence = None;
    let mut out_dir = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--bundle" => bundle = Some(PathBuf::from(next_arg(args, &mut i, "--bundle")?)),
            "--evidence" => evidence = Some(PathBuf::from(next_arg(args, &mut i, "--evidence")?)),
            "--out-dir" => out_dir = Some(PathBuf::from(next_arg(args, &mut i, "--out-dir")?)),
            other => return Err(format!("unknown _worker option '{other}'")),
        }
        i += 1;
    }
    let bundle = bundle.ok_or("_worker requires --bundle")?;
    let evidence = evidence.ok_or("_worker requires --evidence")?;
    let out_dir = out_dir.ok_or("_worker requires --out-dir")?;
    run_worker(&bundle, &evidence, &out_dir)?;
    Ok(0)
}

struct SpawnedWorker {
    bundle: AgentBundle,
    worker_dir: PathBuf,
    child: Child,
}

fn cmd_review(args: &[String]) -> Result<u8> {
    let mut pr_refs: Vec<PrRef> = Vec::new();
    let mut manifest_spec: Option<String> = None;
    let mut requested_agents: Vec<String> = Vec::new();
    let mut global_model: Option<String> = None;
    let mut per_agent_models: HashMap<String, String> = HashMap::new();
    let mut local_dirs: Vec<(Option<String>, PathBuf)> = Vec::new();
    let mut contexts: Vec<String> = Vec::new();
    let mut output: Option<PathBuf> = None;
    let mut budget_override: Option<f64> = None;
    let mut timeout_override: Option<u64> = None;
    let mut state_dir = default_state_dir();
    let mut dry_run = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--pr" => pr_refs.push(parse_pr(&next_arg(args, &mut i, "--pr")?)?),
            "--manifest" => manifest_spec = Some(next_arg(args, &mut i, "--manifest")?),
            "--agent" => requested_agents.push(next_arg(args, &mut i, "--agent")?),
            "--model" => {
                let m = next_arg(args, &mut i, "--model")?;
                if !model_name(&m) {
                    return Err(format!("invalid --model '{m}'"));
                }
                global_model = Some(m);
            }
            "--model-for" => {
                let raw = next_arg(args, &mut i, "--model-for")?;
                let (id, m) = raw
                    .split_once('=')
                    .ok_or("expected --model-for <agent_id>=<provider/model>")?;
                if !model_name(m) {
                    return Err(format!("invalid model '{m}' in --model-for"));
                }
                per_agent_models.insert(id.to_owned(), m.to_owned());
            }
            "--local-dir" => {
                local_dirs.push(parse_local_dir(&next_arg(args, &mut i, "--local-dir")?)?)
            }
            "--context" => contexts.push(next_arg(args, &mut i, "--context")?),
            "--output" => output = Some(PathBuf::from(next_arg(args, &mut i, "--output")?)),
            "--budget-usd" => {
                budget_override = Some(
                    next_arg(args, &mut i, "--budget-usd")?
                        .parse::<f64>()
                        .map_err(|_| "invalid --budget-usd")?,
                );
            }
            "--timeout-seconds" => {
                let secs = next_arg(args, &mut i, "--timeout-seconds")?
                    .parse::<u64>()
                    .map_err(|_| "invalid --timeout-seconds")?;
                if !(30..=1800).contains(&secs) {
                    return Err("--timeout-seconds must be in 30..=1800".into());
                }
                timeout_override = Some(secs);
            }
            "--state-dir" => state_dir = PathBuf::from(next_arg(args, &mut i, "--state-dir")?),
            "--dry-run" => dry_run = true,
            other => return Err(format!("unknown review option '{other}'")),
        }
        i += 1;
    }

    if pr_refs.is_empty() {
        return Err("at least one --pr is required".into());
    }
    let out_dir = output.ok_or("--output <fresh-dir> is required")?;

    // Fail fast on missing OpenRouter key before acquiring active.lock or creating artifacts.
    if !dry_run {
        let _ = validate_api_key()?;
    }

    let loaded = LoadedManifest::load(manifest_spec.as_deref())?;
    let budget_usd = loaded.manifest.effective_budget(budget_override)?;
    let selected_agents = loaded.manifest.select_agents(&requested_agents)?;

    let lock = LockFile::acquire(&state_dir)?;
    let run_result = run_team_review(
        &loaded,
        &selected_agents,
        &pr_refs,
        &contexts,
        &local_dirs,
        global_model.as_deref(),
        &per_agent_models,
        &out_dir,
        budget_usd,
        timeout_override,
        dry_run,
    );
    let _ = lock.release();
    run_result
}

#[allow(clippy::too_many_arguments)]
fn run_team_review(
    loaded: &LoadedManifest,
    selected_agents: &[ResolvedAgent],
    pr_refs: &[PrRef],
    contexts: &[String],
    local_dirs: &[(Option<String>, PathBuf)],
    global_model: Option<&str>,
    per_agent_models: &HashMap<String, String>,
    out_dir: &Path,
    budget_usd: f64,
    timeout_override: Option<u64>,
    dry_run: bool,
) -> Result<u8> {
    private_dir(out_dir)?;

    // 1. Fetch PR evidence once and share across all agent worker processes.
    let evidence = Evidence::snapshot_with_local(pr_refs, contexts, local_dirs)?;
    let evidence_path = out_dir.join("evidence.json");
    save_json(&evidence_path, &evidence)?;

    // 2. Resolve each agent's model, skills, pinned ADRs, and pre-flight cost estimate.
    let mut chat_catalog = None;
    let mut decisions_catalog = None;
    let mut bundles: Vec<AgentBundle> = Vec::with_capacity(selected_agents.len());
    let mut total_estimated_usd = 0.0;

    for agent in selected_agents {
        let effective_model = agent.resolve_model(global_model, per_agent_models)?;
        let (skills, adrs) = agent.resolve_docs(loaded.base_dir.as_deref())?;
        let effective_timeout = timeout_override.unwrap_or(agent.timeout_seconds);
        let mut bundle = AgentBundle {
            agent: agent.clone(),
            effective_model: effective_model.clone(),
            skills,
            adrs,
            gate_estimated_usd: 0.0,
            estimated_usd: 0.0,
            budget_usd,
            timeout_seconds: effective_timeout,
            dry_run,
        };

        if let Some(gate) = &agent.applicability_gate {
            if decisions_catalog.is_none() {
                decisions_catalog = Some(cost::decisions_catalog()?);
            }
            let price = Price::from_catalog(
                decisions_catalog
                    .as_ref()
                    .ok_or("missing decisions catalog")?,
                &gate.model,
            )?;
            let (state, questions) = build_gate_payload(agent, gate, &evidence)?;
            let bytes = serde_json::to_string(&serde_json::json!({
                "model": gate.model,
                "state": state,
                "questions": questions
            }))
            .map_err(|_| "cannot serialize gate decisions estimate payload")?
            .len();
            bundle.gate_estimated_usd = price.estimate_bytes(bytes, 64)?.estimated_usd;
        }

        let estimate = match agent.api {
            AgentApi::Chat => {
                if chat_catalog.is_none() {
                    chat_catalog = Some(cost::catalog()?);
                }
                let price = Price::from_catalog(
                    chat_catalog.as_ref().ok_or("missing chat catalog")?,
                    &effective_model,
                )?;
                let (system, user) = build_chat_prompts(&bundle, &evidence)?;
                price.estimate(&system, &user, agent.max_output_tokens)?
            }
            AgentApi::Decisions => {
                if decisions_catalog.is_none() {
                    decisions_catalog = Some(cost::decisions_catalog()?);
                }
                let price = Price::from_catalog(
                    decisions_catalog
                        .as_ref()
                        .ok_or("missing decisions catalog")?,
                    &effective_model,
                )?;
                let (state, questions) = build_decisions_payload(&bundle, &evidence)?;
                let bytes = serde_json::to_string(&serde_json::json!({
                    "model": effective_model,
                    "state": state,
                    "questions": questions
                }))
                .map_err(|_| "cannot serialize decisions estimate payload")?
                .len();
                price.estimate_bytes(bytes, 256)?
            }
        };

        bundle.estimated_usd = bundle.gate_estimated_usd + estimate.estimated_usd;
        total_estimated_usd += bundle.estimated_usd;
        bundles.push(bundle);
    }

    if total_estimated_usd > budget_usd + 1e-9 {
        return Err(format!(
            "team estimate ${total_estimated_usd:.4} across {} agent(s) exceeds budget ${budget_usd:.2}; no paid workers spawned",
            bundles.len()
        ));
    }

    // 3. Spawn one independent Rust child process per agent in parallel.
    let exe = std::env::current_exe().map_err(|_| "cannot locate review-team-bot binary")?;
    let workers_root = out_dir.join("workers");
    ensure_private_dir(&workers_root)?;

    let mut spawned: Vec<SpawnedWorker> = Vec::with_capacity(bundles.len());
    for bundle in bundles {
        let worker_dir = workers_root.join(&bundle.agent.id);
        ensure_private_dir(&worker_dir)?;
        let bundle_path = worker_dir.join("bundle.json");
        save_json(&bundle_path, &bundle)?;

        let gate_extra = bundle
            .agent
            .applicability_gate
            .as_ref()
            .map(|g| g.timeout_seconds)
            .unwrap_or(0);
        let worker_deadline = bundle
            .timeout_seconds
            .saturating_add(gate_extra)
            .saturating_add(20);
        let mut cmd = Command::new("timeout");
        cmd.args(["--kill-after=10s", &format!("{worker_deadline}s")])
            .arg(&exe)
            .arg("_worker")
            .arg("--bundle")
            .arg(&bundle_path)
            .arg("--evidence")
            .arg(&evidence_path)
            .arg("--out-dir")
            .arg(&worker_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());

        let child = cmd.spawn().map_err(|e| {
            format!(
                "failed to spawn worker process for agent '{}': {e}",
                bundle.agent.id
            )
        })?;
        spawned.push(SpawnedWorker {
            bundle,
            worker_dir,
            child,
        });
    }

    // 4. Reap all child processes and collect structured results (fail-closed on crash/timeout).
    let mut results: Vec<AgentResult> = Vec::with_capacity(spawned.len());
    for worker in spawned {
        let pid = worker.child.id();
        let output = worker.child.wait_with_output();
        let result_path = worker.worker_dir.join("result.json");
        let parsed = read_bounded(&result_path, 2 * 1024 * 1024)
            .ok()
            .and_then(|raw| serde_json::from_str::<AgentResult>(&raw).ok());

        match (output, parsed) {
            (Ok(out), Some(res)) if out.status.success() && res.status != "failed" => {
                results.push(res);
            }
            (Ok(_), Some(mut res)) => {
                res.status = "failed".into();
                res.verdict = "ERROR".into();
                results.push(res);
            }
            (Ok(out), None) => {
                let stderr_snippet = String::from_utf8_lossy(&out.stderr)
                    .trim()
                    .chars()
                    .take(240)
                    .collect::<String>();
                results.push(AgentResult {
                    agent: worker.bundle.agent.id,
                    title: worker.bundle.agent.title,
                    blocking: worker.bundle.agent.blocking,
                    api: worker.bundle.agent.api,
                    model: worker.bundle.effective_model,
                    worker_pid: pid,
                    status: "failed".into(),
                    verdict: "ERROR".into(),
                    score: None,
                    pass_score: worker.bundle.agent.pass_score,
                    summary: format!("Worker exited ({}) without writing result.json", out.status),
                    findings: Vec::new(),
                    adr_assessments: Vec::new(),
                    prompt_bytes: 0,
                    estimated_usd: worker.bundle.estimated_usd,
                    receipt: None,
                    gate: None,
                    error: Some(if stderr_snippet.is_empty() {
                        format!("worker process exited with {}", out.status)
                    } else {
                        stderr_snippet
                    }),
                });
            }
            (Err(err), _) => {
                results.push(AgentResult {
                    agent: worker.bundle.agent.id,
                    title: worker.bundle.agent.title,
                    blocking: worker.bundle.agent.blocking,
                    api: worker.bundle.agent.api,
                    model: worker.bundle.effective_model,
                    worker_pid: pid,
                    status: "failed".into(),
                    verdict: "ERROR".into(),
                    score: None,
                    pass_score: worker.bundle.agent.pass_score,
                    summary: "Failed to wait for worker process".into(),
                    findings: Vec::new(),
                    adr_assessments: Vec::new(),
                    prompt_bytes: 0,
                    estimated_usd: worker.bundle.estimated_usd,
                    receipt: None,
                    gate: None,
                    error: Some(err.to_string()),
                });
            }
        }
    }

    // 5. Deterministically merge all worker results into team-report.json and team-report.md.
    let report = TeamReport::merge(
        loaded.info.clone(),
        evidence.prs,
        results,
        evidence.limitations,
        dry_run,
    );
    let report_json_path = out_dir.join("team-report.json");
    let report_md_path = out_dir.join("team-report.md");
    save_json(&report_json_path, &report)?;
    save(&report_md_path, report.to_markdown(out_dir).as_bytes())?;

    println!(
        "Verdict: {} (manifest: {})",
        report.verdict, report.manifest.name
    );
    for a in &report.agents {
        let score = a
            .score
            .map(|s| format!("{s}/10"))
            .unwrap_or_else(|| "-".into());
        println!(
            "  - {} [{}] pid={} status={} verdict={} score={} findings={}",
            a.agent,
            a.model,
            a.worker_pid,
            a.status,
            a.verdict,
            score,
            a.findings.len()
        );
    }
    println!(
        "Cost: reported=${:.4} upstream={} estimated=${:.4}",
        report.totals.reported_cost_usd,
        report
            .totals
            .upstream_cost_usd
            .map(|u| format!("${u:.4}"))
            .unwrap_or_else(|| "n/a".into()),
        report.totals.estimated_usd
    );
    println!("Markdown report: {}", report_md_path.display());
    println!("JSON report:     {}", report_json_path.display());

    match report.verdict.as_str() {
        "PASS" | "DRY_RUN" => Ok(0),
        _ => Ok(2),
    }
}
