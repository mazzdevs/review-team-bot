# Review Team Manifest Standard (`schema_version: 1`)

A **Review Team Manifest** is a single JSON file (`review-team.json` by default) that defines an entire parallel PR review team: team identity, admission budget, shared agent defaults, and the ordered `agents` array that `review-team-bot` deploys as independent parallel Rust worker processes.

Machine-readable JSON Schema: [`schema/review-team.schema.json`](../schema/review-team.schema.json).

## 1. Loading & Pinning

A manifest may be loaded from either:

1. **Local file path:** `--manifest path/to/review-team.json` (default: `./review-team.json`).
2. **Pinned GitHub file:** `--manifest github:<owner>/<repo>@<40-char-commit-sha>:<path/to/review-team.json>`.

Mutable Git references (`main`, tags, short SHAs) are rejected. Remote GitHub manifests **must not** contain `source.kind = "file"` references (so a remote manifest cannot read local files).

Maximum manifest size: `256 KiB`. Unknown fields are rejected at every object level (`additionalProperties: false` / `#[serde(deny_unknown_fields)]`).

## 2. Top-Level Object

| Field | Type | Required | Default | Constraints |
|---|---|---|---|---|
| `$schema` | `string` | No | — | Optional JSON Schema URI for editor validation; ignored at runtime. |
| `schema_version` | `integer` | Yes | — | Must be `1`. |
| `name` | `string` | Yes | — | Lowercase ASCII slug: `^[a-z][a-z0-9_-]{0,63}$`. |
| `description` | `string` | Yes | — | Non-empty summary of the team's review scope. |
| `budget_usd` | `number` | No | `4.0` | Pre-flight estimated admission budget across all deployed agents (`0 < x <= 4.0`). Not a provider-enforced billing cap. |
| `defaults` | `object` | No | `{}` | Shared defaults inherited by every agent unless overridden on that agent. |
| `agents` | `array<Agent>` | Yes | — | `1..=16` agent definitions with unique `id` slugs. Preserves declaration order. |

## 3. `defaults` Object

Every field in `defaults` is optional:

| Field | Type | Built-in Default | Constraints |
|---|---|---|---|
| `api` | `string` | `"chat"` | `"chat"` (OpenRouter Chat Completions strict JSON Schema) or `"decisions"` (OpenRouter Decisions API). |
| `model` | `string` | — | OpenRouter `provider/model-id` (e.g., `z-ai/glm-5.4`, `anthropic/claude-sonnet-5.5`, `google/gemini-3.8-flash`). |
| `reasoning_effort` | `string` | — | `"none"`, `"minimal"`, `"low"`, `"medium"`, or `"high"`. |
| `max_output_tokens` | `integer` | `4000` | `256..=16000`. |
| `pass_score` | `integer` | `8` | `1..=10`. |
| `blocking` | `boolean` | `true` | If `true`, an agent verdict of `FAIL` causes team verdict `FAIL` (exit `2`). |
| `timeout_seconds` | `integer` | `180` | `30..=1800` per-agent OpenRouter call timeout. |

## 4. `agents[]` Entry

| Field | Type | Required | Inheritance / Default | Constraints |
|---|---|---|---|---|
| `id` | `string` | Yes | — | Unique lowercase ASCII slug `^[a-z][a-z0-9_-]{0,63}$`. Used in `--agent`, `--model-for`, worker dirs (`workers/<id>/`), and reports. |
| `title` | `string` | Yes | — | Non-empty display title. |
| `description` | `string` | Yes | — | Non-empty role description. |
| `enabled` | `boolean` | No | `true` | Disabled agents are skipped by default unless explicitly requested with `--agent <id>`. |
| `api` | `string` | No | `defaults.api` → `"chat"` | `"chat"` or `"decisions"`. |
| `model` | `string` | No | `defaults.model` | OpenRouter `provider/model-id`. |
| `reasoning_effort` | `string` | No | `defaults.reasoning_effort` | `"none"`, `"minimal"`, `"low"`, `"medium"`, or `"high"`. |
| `max_output_tokens` | `integer` | No | `defaults.max_output_tokens` → `4000` | `256..=16000`. |
| `pass_score` | `integer` | No | `defaults.pass_score` → `8` | `1..=10`. |
| `blocking` | `boolean` | No | `defaults.blocking` → `true` | Blocking vs. advisory verdict impact. |
| `timeout_seconds` | `integer` | No | `defaults.timeout_seconds` → `180` | `30..=1800`. |
| `system_prompt` | `string` | Yes | — | Non-empty role instructions for the agent worker. |
| `focus` | `array<string>` | No | `[]` | Up to `24` focus bullets rendered into the worker prompt. |
| `skills` | `array<Skill>` | No | `[]` | Up to `16` skills with unique `id` per agent (`{ "id", "source" }`). |
| `adrs` | `array<Adr>` | No | `[]` | Up to `32` ADRs with unique `id` per agent (`{ "id", "title", "source", "strip_examples"? }`). |
| `applicability_gate` | `object` | No | — | Optional pre-review OpenRouter Decisions API gate (`{ "model"?, "prompt", "timeout_seconds"? }`). Defaults: `model: "google/gemini-decision-1"`, `timeout_seconds: 60` (`30..=300`). |

### Conditional Execution via `applicability_gate`

When an agent defines `applicability_gate`, its worker process first calls OpenRouter's Decisions API (`POST /api/alpha/decisions`) with a compact PR summary (PR titles, every changed file path, bounded PR descriptions, and bounded diff excerpts up to 32 KiB) asking a two-choice question: `["applicable", "not_applicable"]`.

- **`applicable`:** the worker immediately proceeds to the agent's main review (`chat` or `decisions`), recording both the gate receipt (`workers/<id>/gate/receipt.json`) and the main review receipt.
- **`not_applicable`:** the worker skips the main review model completely, exiting cleanly with `status: "skipped"` and `verdict: "NOT_APPLICABLE"`. Skipped agents never fail the team verdict, and their tiny gate cost still rolls up into `team-report.{json,md}` totals.
- **Refusal or HTTP error:** fails closed (`status: "failed"`, `verdict: "ERROR"`, exit `2`).
- **Pre-flight admission:** conservative budget admission counts **both** the gate estimate and the worst-case main review estimate before spawning workers. `--model` / `--model-for` override the agent's review model, not the Decisions gate model.

## 5. Content Sources (`skills[].source` and `adrs[].source`)

Each `source` is a tagged union discriminated by `kind` (max resolved size `64 KiB` per document):

- **Inline:** `{ "kind": "inline", "content": "..." }`
- **Local file (local manifests only):** `{ "kind": "file", "path": "relative/path.md" }` — resolved relative to the manifest's directory; path traversal (`..`) and secret-named files are rejected.
- **Pinned GitHub file:** `{ "kind": "github", "repo": "owner/repo", "revision": "<40-char-sha>", "path": "adr/0005.md" }`

For `adrs[]`, setting `"strip_examples": true` truncates content at the first `## Example` / `## Examples` heading to save prompt tokens.

## 6. Resolution & Precedence Rules

1. **Active agent selection:**
   - No `--agent` flags: deploy all agents where `enabled == true` (error if none are enabled).
   - Repeated `--agent <id>` flags: deploy only the requested IDs in manifest order (error on unknown ID; explicitly allows running an `enabled: false` agent).
2. **Model precedence (highest wins):**
   1. `--model-for <agent_id>=<provider/model>`
   2. `--model <provider/model>`
   3. `REVIEW_TEAM_MODEL` environment variable
   4. `agents[].model`
   5. `defaults.model`
   6. `PI_MODEL` (only when `PI_PROVIDER=openrouter`)
3. **Budget & timeout precedence:**
   - `--budget-usd` overrides `manifest.budget_usd` (both capped at `4.00`).
   - `--timeout-seconds` overrides `agents[].timeout_seconds` and `defaults.timeout_seconds`.
4. **Provenance:** Every `team-report.json` and `team-report.md` records the manifest `name`, `source_ref`, and `sha256` alongside each agent worker's PID, model, resolved docs, findings, and OpenRouter/BYOK receipts.
