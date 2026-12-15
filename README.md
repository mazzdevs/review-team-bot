# review-team-bot

Parallel multi-persona Rust PR review CLI backed by OpenRouter.

Instead of one monolithic prompt, `review-team-bot` snapshots a PR once and launches **one independent Rust child worker process per persona** in parallel. Each persona is defined by a JSON file with its own preferred OpenRouter model, API mode (`chat` or `decisions`), focus areas, skills, and pinned ADRs. When all workers finish, the parent process deterministically merges every finding and cost receipt into `team-report.md` and `team-report.json`.

## Default Personas

| Persona | Default Model | API | Attached ADRs | Focus |
|---|---|---|---|---|
| `correctness` | `z-ai/glm-5.4` | `chat` | — | Logic bugs, unsafe casts, stale-state hazards, error handling, behavioral regressions |
| `conciseness` | `anthropic/claude-sonnet-5.5` | `chat` | `0003`, `0004`, `0005` (`mazzdevs/mazzdevs-swe-preferences`) | Over-guarding (redundant invariants already guaranteed upstream), defensive-test bloat, query-cache patching, effect-based form syncing |

Preferred fast/value OpenRouter models for additional or overridden personas: `google/gemini-3.8-flash`, `z-ai/glm-5.4`, and `anthropic/claude-sonnet-5.5`.

## Requirements

- Rust 1.89+ (`cargo`, `rustc`) — dependencies are `serde` and `serde_json` only
- `gh` (authenticated for GitHub PRs and pinned ADR fetches), `curl`, GNU `timeout`, `sha256sum`, `git` (for `--local-dir`)
- `OPENROUTER_API_KEY` in the environment (not required for `--dry-run` or `personas`)

## Quick Start

```bash
cargo build --release --locked

# List or validate persona JSON files
./target/release/review-team-bot personas list
./target/release/review-team-bot personas validate

# Zero-cost dry run (fetches PR + ADRs + OpenRouter pricing and spawns dry-run Rust workers)
./target/release/review-team-bot review \
  --pr owner/repo#123 \
  --output /tmp/review-dry-run \
  --dry-run

# Live multi-persona review
export OPENROUTER_API_KEY="<your-openrouter-api-key>"
./target/release/review-team-bot review \
  --pr owner/repo#123 \
  --output /tmp/review-run
```

### Common Options

- `--persona <name|path.json>` — run specific persona(s); omit to run all `.json` files in `--personas-dir`
- `--personas-dir <dir>` — directory containing persona JSON files (default `./personas`)
- `--model <provider/id>` — override OpenRouter model for all selected personas
- `--model-for <persona>=<provider/id>` — override OpenRouter model for one persona (repeatable)
- `--local-dir <[owner/repo=]path>` — overlay uncommitted/untracked local working-tree edits on top of the PR head
- `--context <[owner/repo::]path>` — include extra repository files in the shared evidence packet
- `--budget-usd <usd>` — pre-flight estimated admission budget across all personas (default `4.00`, max `4.00`)
- `--timeout-seconds <sec>` — per-worker OpenRouter timeout (default `180`, range `30..=1800`)

## Writing a Persona JSON

Place a `<name>.json` file in `personas/` (or pass its path via `--persona`). Skills and ADRs each accept three source kinds:

- `{"kind": "inline", "content": "..."}`
- `{"kind": "file", "path": "relative/path.md"}`
- `{"kind": "github", "repo": "owner/repo", "revision": "<40-char commit SHA>", "path": "adr/0005.md"}`

Set `"api": "decisions"` (e.g. with `"preferred_model": "google/gemini-decision-1"`) to grade via OpenRouter's Decisions API (`/api/alpha/decisions`) instead of Chat Completions.

## Safety & Accounting

- **Pre-flight budget gate:** fetches OpenRouter public catalogs and estimates total team spend before spawning any paid worker; estimates are not provider-enforced caps.
- **No automatic retries:** failed workers are recorded fail-closed as `ERROR` and never treated as `PASS`.
- **Transparent BYOK receipts:** every worker saves `0600` `receipt.json` with both OpenRouter `reported_cost_usd` and `upstream_cost_usd` when present.
- **Private artifacts & lockfile:** run directories are `0700`, files are `0600`, `OPENROUTER_API_KEY` is stripped from `gh`/`git` calls, and an `O_EXCL` `active.lock` prevents overlapping runs.
- **Exit codes:** `0` = `PASS` / `DRY_RUN`, `1` = CLI/budget/runtime error, `2` = blocking persona `FAIL` or worker `ERROR`.
