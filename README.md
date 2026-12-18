# review-team-bot

Parallel multi-agent PR review CLI in Rust (`serde` + `serde_json` only), driven by a **single JSON team manifest** (`review-team.json`) and backed by OpenRouter.

Instead of asking one prompt to do everything, `review-team-bot` reads one self-contained manifest defining the team's `agents[]` array, snapshots the PR evidence once, spawns **one independent OS Rust worker process per agent in parallel**, and deterministically merges all findings, ADR assessments, and OpenRouter/BYOK receipts into a unified `team-report.md` and `team-report.json`.

- **Visual Plain-English Guide (VAPE Page):** https://vape-pages.dutchie.dev/review-team-bot-guide/

## Manifest Standard (`schema_version: 1`)

- Formal specification: [`spec/manifest-v1.md`](spec/manifest-v1.md)
- Machine-readable JSON Schema (Draft 2020-12): [`schema/review-team.schema.json`](schema/review-team.schema.json)
- Bundled default manifest: [`review-team.json`](review-team.json)

### Default Team (`review-team.json`)

| Agent | Default Model | API | Applicability Gate | Attached ADRs | Focus |
|---|---|---|---|---|---|
| `correctness` | `z-ai/glm-5.4` | `chat` | Always runs | — | Logic bugs, unsafe casts, stale-state hazards, error handling, behavioral regressions |
| `conciseness` | `anthropic/claude-sonnet-5.5` | `chat` | Always runs | `0003`, `0004`, `0005` (`mazzdevs/mazzdevs-swe-preferences`) | Over-guarding (redundant invariants already guaranteed upstream), defensive-test bloat, query-cache patching, effect-based form syncing |
| `snowflake-quality` | `google/gemini-3.8-flash` | `chat` | `google/gemini-decision-1` (`decisions`) | `SF-0001` (inline: Kimball layers & Snowflake semantic views) + custom via `adrs[]` | Snowflake, dbt, Dagster, SQL contract casts, query cost, schema migrations, and database locking — skipped (`NOT_APPLICABLE`) on non-data PRs |

Preferred fast/value OpenRouter models for additional or overridden agents: `google/gemini-3.8-flash`, `z-ai/glm-5.4`, and `anthropic/claude-sonnet-5.5`. Conditional agents use `applicability_gate` (`google/gemini-decision-1` by default) to avoid paying for full reviews when a PR does not touch their domain.

### Loading a Manifest

```bash
# Default ./review-team.json
review-team-bot manifest validate
review-team-bot manifest list --all

# Custom local manifest
review-team-bot manifest validate --manifest path/to/team.json

# Pinned GitHub manifest (40-char commit SHA required; local file sources forbidden)
review-team-bot review \
  --pr owner/repo#123 \
  --manifest github:owner/standards@<40-char-sha>:review-team.json \
  --output /tmp/review-run
```

## Quick Start

Requires Rust 1.89+, `gh` (authenticated), `curl`, GNU `timeout`, `sha256sum`, and `OPENROUTER_API_KEY` (only for live runs; `--dry-run` makes zero paid calls).

```bash
cargo build --release --locked

# Validate the default manifest
./target/release/review-team-bot manifest validate

# Unpaid dry-run (verifies PR snapshot, manifest, ADRs, OpenRouter pricing, and parallel dry-run workers)
./target/release/review-team-bot review \
  --pr owner/repo#123 \
  --output /tmp/review-dry-run \
  --dry-run

# Live parallel multi-agent review
OPENROUTER_API_KEY=... ./target/release/review-team-bot review \
  --pr owner/repo#123 \
  --pr owner/other-repo#456 \
  --output /tmp/review-live
```

## CLI Options (`review`)

- `--pr <owner/repo#num|url>` — PR to review (repeatable for multi-PR sets)
- `--output <dir>` — fresh `0700` output directory for `evidence.json`, `workers/<agent>/`, `team-report.json`, and `team-report.md`
- `--manifest <path|github:owner/repo@sha:path>` — single-JSON team manifest (default: `./review-team.json`)
- `--agent <id>` — deploy only specific agent(s) from the manifest (repeatable; default: all `enabled: true` agents)
- `--model <provider/id>` — override OpenRouter model for all deployed agents
- `--model-for <id=provider/id>` — override OpenRouter model for one agent (repeatable)
- `--local-dir <[owner/repo=]path>` — overlay uncommitted/untracked working-tree edits onto the PR snapshot
- `--context <[owner/repo::]path>` — include extra repo files in the evidence packet
- `--budget-usd <usd>` — override pre-flight estimated admission budget across all agents (default from manifest or `4.00`, max `4.00`; not a provider-enforced billing cap)
- `--timeout-seconds <sec>` — override per-agent OpenRouter call timeout (`30..=1800`)
- `--state-dir <dir>` — lockfile directory (default: `~/.local/state/review-team-bot`)
- `--dry-run` — run full snapshot, manifest/ADR resolution, pricing estimate, and parallel dry-run worker processes without making any paid API calls

## Exit Codes

- `0` — `PASS` (all workers completed and all blocking agents passed) or `DRY_RUN`
- `1` — CLI, manifest, auth, credential-check, or pre-flight budget error before workers finished
- `2` — blocking agent `FAIL` or any worker `ERROR` (fail-closed)

## Security & Cost Guarantees

- **Zero credential leaks:** refuses to send diffs, manifests, skills, or ADRs containing detected credentials/tokens before any paid API call.
- **No automatic paid retries or silent model fallback:** failed/timed-out workers record `status: "failed"`, `verdict: "ERROR"`, and exit `2`.
- **BYOK-aware receipts:** reports both OpenRouter `reported_cost_usd` and BYOK `upstream_cost_usd` per worker and in team totals.
- **Private artifacts:** `0700` directories, `0600` files, `O_EXCL` `active.lock`.
- **Pinned external inputs:** all GitHub manifests, skills, and ADRs require immutable 40-char commit SHAs; remote manifests cannot read local `file` sources.

## Development

```bash
rustfmt --edition 2021 --check src/*.rs
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
python3 -m unittest discover -s tests -v
```
