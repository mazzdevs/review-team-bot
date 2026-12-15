use review_team_bot::cost::{self, Price, DEFAULT_BUDGET, MAX_BUDGET};
use review_team_bot::evidence::{parse_local_dir, parse_pr, Evidence, PrRef};
use review_team_bot::model::{model_name, validate_api_key};
use review_team_bot::persona::{
    default_personas_dir, load_selected_personas, PersonaApi, PersonaBundle,
};
use review_team_bot::report::TeamReport;
use review_team_bot::worker::{
    build_chat_prompts, build_decisions_payload, run_worker, PersonaResult,
};
use review_team_bot::{
    ensure_private_dir, private_dir, read_bounded, save, save_json, LockFile, Result,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};

fn usage() {
    eprintln!(
        "review-team-bot — parallel multi-persona Rust PR review CLI\n\n\
        USAGE:\n  \
          review-team-bot review --pr <owner/repo#num|url> --output <dir> [OPTIONS]\n  \
          review-team-bot personas list [--personas-dir <dir>]\n  \
          review-team-bot personas validate [--personas-dir <dir>] [--persona <name|path>]\n\n\
        REVIEW OPTIONS:\n  \
          --pr <ref>                  PR to review (repeatable: owner/repo#123 or GitHub PR URL)\n  \
          --output <dir>              Fresh 0700 directory for run artifacts and team reports\n  \
          --persona <name|path>       Persona name or JSON path (repeatable; default: all in personas dir)\n  \
          --personas-dir <dir>        Directory of persona JSON files (default: ./personas)\n  \
          --model <provider/id>       Override OpenRouter model for all selected personas\n  \
          --model-for <name=id>       Override OpenRouter model for one persona (repeatable)\n  \
          --local-dir <[repo=]path>   Overlay uncommitted/untracked local working-tree edits\n  \
          --context <[repo::]path>    Additional repository file to include in the evidence packet\n  \
          --budget-usd <usd>          Estimated admission budget (default 0.49, max 1.00)\n  \
          --timeout-seconds <sec>     Per-worker OpenRouter timeout in seconds (default 180, 30..=1800)\n  \
          --state-dir <dir>           Directory for active.lock (default ~/.local/state/review-team-bot)\n  \
          --dry-run                   Resolve PR + personas + pricing and spawn dry-run workers (0 paid calls)\n"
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
        "personas" => cmd_personas(&args[1..]),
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

fn cmd_personas(args: &[String]) -> Result<u8> {
    let sub = args.first().map(String::as_str).unwrap_or("list");
    let mut personas_dir = default_personas_dir();
    let mut specs = Vec::new();
    let mut i = if matches!(sub, "list" | "validate") {
        1
    } else {
        0
    };
    while i < args.len() {
        match args[i].as_str() {
            "--personas-dir" => {
                personas_dir = PathBuf::from(next_arg(args, &mut i, "--personas-dir")?)
            }
            "--persona" => specs.push(next_arg(args, &mut i, "--persona")?),
            other => return Err(format!("unknown personas option '{other}'")),
        }
        i += 1;
    }

    let loaded = load_selected_personas(&specs, &personas_dir)?;
    match sub {
        "validate" => {
            println!("Validated {} persona(s) cleanly:", loaded.len());
            for (cfg, _) in &loaded {
                println!(
                    "  - {} (api={:?}, model={}, skills={}, adrs={}, blocking={})",
                    cfg.name,
                    cfg.api,
                    cfg.preferred_model.as_deref().unwrap_or("<env/cli>"),
                    cfg.skills.len(),
                    cfg.adrs.len(),
                    cfg.blocking
                );
            }
            Ok(0)
        }
        _ => {
            for (cfg, _) in &loaded {
                let adr_list: Vec<&str> = cfg.adrs.iter().map(|a| a.id.as_str()).collect();
                println!(
                    "{}\t{}\tmodel={}\tadrs=[{}]\t{}",
                    cfg.name,
                    cfg.title,
                    cfg.preferred_model.as_deref().unwrap_or("<env/cli>"),
                    adr_list.join(","),
                    cfg.description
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
    bundle: PersonaBundle,
    worker_dir: PathBuf,
    child: Child,
}

fn cmd_review(args: &[String]) -> Result<u8> {
    let mut pr_refs: Vec<PrRef> = Vec::new();
    let mut persona_specs: Vec<String> = Vec::new();
    let mut personas_dir = default_personas_dir();
    let mut global_model: Option<String> = None;
    let mut per_persona_models: HashMap<String, String> = HashMap::new();
    let mut local_dirs: Vec<(Option<String>, PathBuf)> = Vec::new();
    let mut contexts: Vec<String> = Vec::new();
    let mut output: Option<PathBuf> = None;
    let mut budget_usd = DEFAULT_BUDGET;
    let mut timeout_seconds: u64 = 180;
    let mut state_dir = default_state_dir();
    let mut dry_run = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--pr" => pr_refs.push(parse_pr(&next_arg(args, &mut i, "--pr")?)?),
            "--persona" => persona_specs.push(next_arg(args, &mut i, "--persona")?),
            "--personas-dir" => {
                personas_dir = PathBuf::from(next_arg(args, &mut i, "--personas-dir")?)
            }
            "--model" => {
                let m = next_arg(args, &mut i, "--model")?;
                if !model_name(&m) {
                    return Err(format!("invalid --model '{m}'"));
                }
                global_model = Some(m);
            }
            "--model-for" => {
                let raw = next_arg(args, &mut i, "--model-for")?;
                let (name, m) = raw
                    .split_once('=')
                    .ok_or("expected --model-for <persona>=<provider/model>")?;
                if !model_name(m) {
                    return Err(format!("invalid model '{m}' in --model-for"));
                }
                per_persona_models.insert(name.to_owned(), m.to_owned());
            }
            "--local-dir" => {
                local_dirs.push(parse_local_dir(&next_arg(args, &mut i, "--local-dir")?)?)
            }
            "--context" => contexts.push(next_arg(args, &mut i, "--context")?),
            "--output" => output = Some(PathBuf::from(next_arg(args, &mut i, "--output")?)),
            "--budget-usd" => {
                budget_usd = next_arg(args, &mut i, "--budget-usd")?
                    .parse::<f64>()
                    .map_err(|_| "invalid --budget-usd")?;
            }
            "--timeout-seconds" => {
                timeout_seconds = next_arg(args, &mut i, "--timeout-seconds")?
                    .parse::<u64>()
                    .map_err(|_| "invalid --timeout-seconds")?;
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
    if !budget_usd.is_finite() || budget_usd <= 0.0 || budget_usd > MAX_BUDGET {
        return Err(format!("--budget-usd must be > 0.0 and <= {MAX_BUDGET:.2}"));
    }
    if !(30..=1800).contains(&timeout_seconds) {
        return Err("--timeout-seconds must be in 30..=1800".into());
    }

    // Fail fast on missing OpenRouter key before acquiring active.lock or creating artifacts.
    if !dry_run {
        let _ = validate_api_key()?;
    }

    let loaded_personas = load_selected_personas(&persona_specs, &personas_dir)?;
    let lock = LockFile::acquire(&state_dir)?;
    let run_result = run_team_review(
        &pr_refs,
        &contexts,
        &local_dirs,
        &loaded_personas,
        global_model.as_deref(),
        &per_persona_models,
        &out_dir,
        budget_usd,
        timeout_seconds,
        dry_run,
    );
    let _ = lock.release();
    run_result
}

#[allow(clippy::too_many_arguments)]
fn run_team_review(
    pr_refs: &[PrRef],
    contexts: &[String],
    local_dirs: &[(Option<String>, PathBuf)],
    loaded_personas: &[(review_team_bot::persona::PersonaConfig, PathBuf)],
    global_model: Option<&str>,
    per_persona_models: &HashMap<String, String>,
    out_dir: &Path,
    budget_usd: f64,
    timeout_seconds: u64,
    dry_run: bool,
) -> Result<u8> {
    private_dir(out_dir)?;

    // 1. Fetch PR evidence once and share across all persona worker processes.
    let evidence = Evidence::snapshot_with_local(pr_refs, contexts, local_dirs)?;
    let evidence_path = out_dir.join("evidence.json");
    save_json(&evidence_path, &evidence)?;

    // 2. Resolve each persona's model, skills, and pinned ADRs once.
    let mut chat_catalog = None;
    let mut decisions_catalog = None;
    let mut bundles: Vec<PersonaBundle> = Vec::with_capacity(loaded_personas.len());
    let mut total_estimated_usd = 0.0;

    for (cfg, base_dir) in loaded_personas {
        let effective_model = cfg.resolve_model(global_model, per_persona_models)?;
        let (skills, adrs) = cfg.resolve_docs(base_dir)?;
        let mut bundle = PersonaBundle {
            config: cfg.clone(),
            effective_model: effective_model.clone(),
            skills,
            adrs,
            estimated_usd: 0.0,
            budget_usd,
            timeout_seconds,
            dry_run,
        };

        let estimate = match cfg.api {
            PersonaApi::Chat => {
                if chat_catalog.is_none() {
                    chat_catalog = Some(cost::catalog()?);
                }
                let price = Price::from_catalog(
                    chat_catalog.as_ref().ok_or("missing chat catalog")?,
                    &effective_model,
                )?;
                let (system, user) = build_chat_prompts(&bundle, &evidence)?;
                price.estimate(&system, &user, cfg.max_output_tokens)?
            }
            PersonaApi::Decisions => {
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

        bundle.estimated_usd = estimate.estimated_usd;
        total_estimated_usd += estimate.estimated_usd;
        bundles.push(bundle);
    }

    if total_estimated_usd > budget_usd + 1e-9 {
        return Err(format!(
            "team estimate ${total_estimated_usd:.4} across {} persona(s) exceeds --budget-usd ${budget_usd:.2}; no paid workers spawned",
            bundles.len()
        ));
    }

    // 3. Spawn one independent Rust child process per persona in parallel.
    let exe = std::env::current_exe().map_err(|_| "cannot locate review-team-bot binary")?;
    let workers_root = out_dir.join("workers");
    ensure_private_dir(&workers_root)?;
    let worker_deadline = timeout_seconds.saturating_add(20);

    let mut spawned: Vec<SpawnedWorker> = Vec::with_capacity(bundles.len());
    for bundle in bundles {
        let worker_dir = workers_root.join(&bundle.config.name);
        ensure_private_dir(&worker_dir)?;
        let bundle_path = worker_dir.join("bundle.json");
        save_json(&bundle_path, &bundle)?;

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
                "failed to spawn worker process for persona '{}': {e}",
                bundle.config.name
            )
        })?;
        spawned.push(SpawnedWorker {
            bundle,
            worker_dir,
            child,
        });
    }

    // 4. Reap all child processes and collect structured results (fail-closed on crash/timeout).
    let mut results: Vec<PersonaResult> = Vec::with_capacity(spawned.len());
    for worker in spawned {
        let pid = worker.child.id();
        let output = worker.child.wait_with_output();
        let result_path = worker.worker_dir.join("result.json");
        let parsed = read_bounded(&result_path, 2 * 1024 * 1024)
            .ok()
            .and_then(|raw| serde_json::from_str::<PersonaResult>(&raw).ok());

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
                results.push(PersonaResult {
                    persona: worker.bundle.config.name,
                    title: worker.bundle.config.title,
                    blocking: worker.bundle.config.blocking,
                    api: worker.bundle.config.api,
                    model: worker.bundle.effective_model,
                    worker_pid: pid,
                    status: "failed".into(),
                    verdict: "ERROR".into(),
                    score: None,
                    pass_score: worker.bundle.config.pass_score,
                    summary: format!("Worker exited ({}) without writing result.json", out.status),
                    findings: Vec::new(),
                    adr_assessments: Vec::new(),
                    prompt_bytes: 0,
                    estimated_usd: worker.bundle.estimated_usd,
                    receipt: None,
                    error: Some(if stderr_snippet.is_empty() {
                        format!("worker process exited with {}", out.status)
                    } else {
                        stderr_snippet
                    }),
                });
            }
            (Err(err), _) => {
                results.push(PersonaResult {
                    persona: worker.bundle.config.name,
                    title: worker.bundle.config.title,
                    blocking: worker.bundle.config.blocking,
                    api: worker.bundle.config.api,
                    model: worker.bundle.effective_model,
                    worker_pid: pid,
                    status: "failed".into(),
                    verdict: "ERROR".into(),
                    score: None,
                    pass_score: worker.bundle.config.pass_score,
                    summary: "Failed to wait for worker process".into(),
                    findings: Vec::new(),
                    adr_assessments: Vec::new(),
                    prompt_bytes: 0,
                    estimated_usd: worker.bundle.estimated_usd,
                    receipt: None,
                    error: Some(err.to_string()),
                });
            }
        }
    }

    // 5. Deterministically merge all worker results into team-report.json and team-report.md.
    let report = TeamReport::merge(evidence.prs, results, evidence.limitations, dry_run);
    let report_json_path = out_dir.join("team-report.json");
    let report_md_path = out_dir.join("team-report.md");
    save_json(&report_json_path, &report)?;
    save(&report_md_path, report.to_markdown(out_dir).as_bytes())?;

    println!("Verdict: {}", report.verdict);
    for p in &report.personas {
        let score = p
            .score
            .map(|s| format!("{s}/10"))
            .unwrap_or_else(|| "-".into());
        println!(
            "  - {} [{}] pid={} status={} verdict={} score={} findings={}",
            p.persona,
            p.model,
            p.worker_pid,
            p.status,
            p.verdict,
            score,
            p.findings.len()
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
