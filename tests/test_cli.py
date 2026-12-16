import json
import os
import stat
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
BIN = ROOT / "target" / "debug" / "review-team-bot"
HEAD_SHA = "a" * 40
BASE_SHA = "b" * 40
MANIFEST_SHA = "c" * 40
ADR_SHA = "24f5a55cced1539c86523917956adf9837479a64"


def write_executable(path: Path, body: str) -> None:
    path.write_text(body, encoding="utf-8")
    path.chmod(0o755)


class ReviewTeamBotCliTests(unittest.TestCase):
    def setUp(self) -> None:
        self.assertTrue(BIN.exists(), f"build binary first: {BIN}")
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        self.shims = self.root / "shims"
        self.shims.mkdir()
        self.state_dir = self.root / "state"
        self.log_file = self.root / "mock-calls.log"
        self.install_shims()

    def tearDown(self) -> None:
        self.tmp.cleanup()

    def install_shims(
        self,
        *,
        diff_body: str = "diff --git a/src/form.tsx b/src/form.tsx\n@@ -1 +1,4 @@\n+if (locations.length !== 1) return null;\n",
        conciseness_fail: bool = True,
        fail_model: str = "",
        decisions_refusal: bool = False,
        gate_applicable: bool = False,
        gate_refusal: bool = False,
        remote_manifest_json: str = "",
    ) -> None:
        gh_script = f"""#!/usr/bin/env python3
import json, os, sys
args = sys.argv[1:]
with open({str(self.log_file)!r}, "a") as fh:
    fh.write("gh " + " ".join(args) + "\\n")
if "OPENROUTER_API_KEY" in os.environ:
    sys.stderr.write("leaked OPENROUTER_API_KEY to gh\\n")
    sys.exit(9)
if args[0] != "api":
    sys.exit(2)
path = args[1]
accept = ""
if "-H" in args:
    accept = args[args.index("-H") + 1]
if path == "repos/acme/web/pulls/42" and "v3.diff" in accept:
    sys.stdout.write({diff_body!r})
elif path == "repos/acme/web/pulls/42":
    print(json.dumps({{
        "title": "Add form guard",
        "body": "Adds guard on single-store page",
        "head": {{"sha": {HEAD_SHA!r}}},
        "base": {{"sha": {BASE_SHA!r}}},
        "changed_files": 1,
        "additions": 4,
        "deletions": 0,
    }}))
elif path == f"repos/acme/web/compare/{BASE_SHA}...{HEAD_SHA}":
    print(json.dumps({{"merge_base_commit": {{"sha": {BASE_SHA!r}}}}}))
elif path.startswith("repos/acme/web/pulls/42/files"):
    print(json.dumps([{{"filename": "src/form.tsx", "status": "modified"}}]))
elif path.startswith("repos/acme/web/contents/src/form.tsx"):
    sys.stdout.write("export function Form() {{ if (locations.length !== 1) return null; return <form />; }}\\n")
elif path.startswith("repos/mazzdevs/mazzdevs-swe-preferences/contents/adr/"):
    adr_file = path.split("?")[0].rsplit("/", 1)[-1]
    sys.stdout.write(f"# {{adr_file}}\\n\\n## Decision\\nKeep invariants enforced at the upstream gate.\\n")
elif path.startswith(f"repos/acme/standards/contents/review-team.json?ref={MANIFEST_SHA}"):
    sys.stdout.write({remote_manifest_json!r})
else:
    sys.stderr.write("unexpected gh api path: " + path + "\\n")
    sys.exit(3)
"""
        write_executable(self.shims / "gh", gh_script)

        curl_script = f"""#!/usr/bin/env python3
import json, re, sys, time
cfg = sys.stdin.read()
url_m = re.search(r'url\\s*=\\s*"([^"]+)"', cfg)
url = url_m.group(1) if url_m else ""
with open({str(self.log_file)!r}, "a") as fh:
    fh.write(f"curl {{url}}\\n")

if url == "https://openrouter.ai/api/v1/models":
    print(json.dumps({{"data": [
        {{"id": "z-ai/glm-5.4", "pricing": {{"prompt": "0.0000012", "completion": "0.000004"}}}},
        {{"id": "anthropic/claude-sonnet-5.5", "pricing": {{"prompt": "0.000002", "completion": "0.00001"}}}},
        {{"id": "google/gemini-3.8-flash", "pricing": {{"prompt": "0.00000075", "completion": "0.00000375"}}}},
    ]}}))
    print("200")
    sys.exit(0)

if url == "https://openrouter.ai/api/v1/models?output_modalities=decisions":
    print(json.dumps({{"data": [
        {{"id": "google/gemini-decision-1", "pricing": {{"prompt": "0.0000001", "completion": "0"}}}},
    ]}}))
    print("200")
    sys.exit(0)

body_m = re.search(r'data-binary\\s*=\\s*"@([^"]+)"', cfg)
if not body_m:
    sys.exit(4)
payload = json.loads(open(body_m.group(1)).read())
model = payload["model"]
if {fail_model!r} and model == {fail_model!r}:
    print('{{"error":{{"message":"simulated upstream failure"}}}}')
    print("500")
    sys.exit(0)

time.sleep(0.05)

if url.endswith("/api/alpha/decisions"):
    questions = payload.get("questions", {{}})
    if "applicable" in questions:
        ans_app = {{"type": "refusal"}} if {gate_refusal!r} else {{
            "type": "choice",
            "choice": "applicable" if {gate_applicable!r} else "not_applicable",
            "confidence": 0.94,
            "probabilities": {{"applicable": 0.94 if {gate_applicable!r} else 0.04, "not_applicable": 0.06 if {gate_applicable!r} else 0.96}}
        }}
        print(json.dumps({{
            "model": model,
            "answers": {{"applicable": ans_app}},
            "usage": {{"cost": 0.0, "cost_details": {{"upstream_inference_cost": 0.0005}}, "input_tokens": 600, "output_tokens": 12}}
        }}))
        print("200")
        sys.exit(0)
    ans_verdict = {{"type": "refusal"}} if {decisions_refusal!r} else {{
        "type": "choice", "choice": "fail", "confidence": 0.9,
        "probabilities": {{"pass": 0.1, "fail": 0.9}}
    }}
    print(json.dumps({{
        "model": model,
        "answers": {{
            "verdict": ans_verdict,
            "score": {{"type": "score", "score": 5.2, "confidence": 0.88}},
            "adr_0005": {{"type": "choice", "choice": "fail", "confidence": 0.93, "probabilities": {{"pass": 0.05, "fail": 0.93, "not_applicable": 0.02}}}}
        }},
        "usage": {{"cost": 0.0, "cost_details": {{"upstream_inference_cost": 0.003}}, "input_tokens": 1200, "output_tokens": 40}}
    }}))
    print("200")
    sys.exit(0)

if model == "google/gemini-3.8-flash":
    content = json.dumps({{
        "verdict": "PASS",
        "score": 9,
        "summary": "Snowflake/SQL review passed.",
        "findings": [{{
            "severity": "medium",
            "title": "Add explicit cast on contract column",
            "file": "models/marts/orders.sql",
            "line": 12,
            "adr_id": None,
            "evidence": "select amount from raw_orders",
            "suggestion": "Cast amount::number(18,2) at the contract boundary."
        }}],
        "adr_assessments": []
    }})
    print(json.dumps({{
        "model": model,
        "choices": [{{"finish_reason": "stop", "message": {{"content": content}}}}],
        "usage": {{"cost": 0.002, "total_tokens": 1400, "prompt_tokens": 1100, "completion_tokens": 300}}
    }}))
    print("200")
elif model == "anthropic/claude-sonnet-5.5":
    content = json.dumps({{
        "verdict": "FAIL" if {conciseness_fail!r} else "PASS",
        "score": 5 if {conciseness_fail!r} else 9,
        "summary": "Found redundant single-store guard." if {conciseness_fail!r} else "Diff is concise.",
        "findings": [{{
            "severity": "high",
            "title": "Redundant single-store guard",
            "file": "src/form.tsx",
            "line": 1,
            "adr_id": "0005",
            "evidence": "if (locations.length !== 1) return null;",
            "suggestion": "Delete the guard; the route is already wrapped in a single-store gate."
        }}] if {conciseness_fail!r} else [],
        "adr_assessments": [
            {{"adr_id": "0003", "status": "NOT_APPLICABLE", "basis": "No query cache patching."}},
            {{"adr_id": "0004", "status": "NOT_APPLICABLE", "basis": "No effect-based form reset."}},
            {{"adr_id": "0005", "status": "FAIL" if {conciseness_fail!r} else "PASS", "basis": "Redundant client guard." if {conciseness_fail!r} else "No over-guarding."}}
        ]
    }})
    print(json.dumps({{
        "model": model,
        "choices": [{{"finish_reason": "stop", "message": {{"content": content}}}}],
        "usage": {{"cost": 0.0, "cost_details": {{"upstream_inference_cost": 0.014}}, "total_tokens": 2100, "prompt_tokens": 1700, "completion_tokens": 400}}
    }}))
    print("200")
else:
    content = json.dumps({{
        "verdict": "PASS",
        "score": 9,
        "summary": "No correctness bugs found.",
        "findings": [{{
            "severity": "low",
            "title": "Minor form label note",
            "file": "src/form.tsx",
            "line": 1,
            "adr_id": None,
            "evidence": "return <form />;",
            "suggestion": "Add aria-label if needed."
        }}],
        "adr_assessments": []
    }})
    print(json.dumps({{
        "model": model,
        "choices": [{{"finish_reason": "stop", "message": {{"content": content}}}}],
        "usage": {{"cost": 0.009, "total_tokens": 1800, "prompt_tokens": 1500, "completion_tokens": 300}}
    }}))
    print("200")
"""
        write_executable(self.shims / "curl", curl_script)

    def run_bot(
        self,
        args: list[str],
        *,
        api_key: str | None = "test-openrouter-key-123456",
        extra_env: dict[str, str] | None = None,
    ) -> subprocess.CompletedProcess[str]:
        env = os.environ.copy()
        env["PATH"] = f"{self.shims}:{env['PATH']}"
        if api_key is None:
            env.pop("OPENROUTER_API_KEY", None)
        else:
            env["OPENROUTER_API_KEY"] = api_key
        if extra_env:
            env.update(extra_env)
        return subprocess.run(
            [str(BIN), *args],
            cwd=str(ROOT),
            env=env,
            text=True,
            capture_output=True,
        )

    def test_manifest_validate_and_list(self) -> None:
        res_val = self.run_bot(["manifest", "validate"], api_key=None)
        self.assertEqual(res_val.returncode, 0, res_val.stderr)
        self.assertIn("default-review-team", res_val.stdout)
        self.assertIn("correctness", res_val.stdout)
        self.assertIn("conciseness", res_val.stdout)
        self.assertIn("snowflake-quality", res_val.stdout)
        self.assertIn("gate=google/gemini-decision-1", res_val.stdout)

        res_list = self.run_bot(["manifest", "list", "--all"], api_key=None)
        self.assertEqual(res_list.returncode, 0, res_list.stderr)
        self.assertIn("z-ai/glm-5.4", res_list.stdout)
        self.assertIn("anthropic/claude-sonnet-5.5", res_list.stdout)
        self.assertIn("google/gemini-3.8-flash", res_list.stdout)

    def test_parallel_workers_merge_provenance_and_byok_cost(self) -> None:
        out_dir = self.root / "run-parallel"
        res = self.run_bot([
            "review",
            "--pr", "acme/web#42",
            "--output", str(out_dir),
            "--state-dir", str(self.state_dir),
        ])
        self.assertEqual(res.returncode, 2, res.stderr)
        report = json.loads((out_dir / "team-report.json").read_text())
        self.assertEqual(report["verdict"], "FAIL")
        self.assertEqual(report["manifest"]["name"], "default-review-team")
        self.assertEqual(len(report["manifest"]["sha256"]), 64)
        self.assertEqual(report["totals"]["workers_spawned"], 3)
        self.assertEqual(report["totals"]["workers_completed"], 2)
        self.assertEqual(report["totals"]["workers_skipped"], 1)
        self.assertEqual(report["totals"]["workers_failed"], 0)
        self.assertEqual(report["totals"]["blocking_failures"], 1)
        self.assertAlmostEqual(report["totals"]["reported_cost_usd"], 0.009, places=6)
        self.assertAlmostEqual(report["totals"]["upstream_cost_usd"], 0.0145, places=6)

        pids = [a["worker_pid"] for a in report["agents"]]
        self.assertEqual(len(set(pids)), 3)

        sf = next(a for a in report["agents"] if a["agent"] == "snowflake-quality")
        self.assertEqual(sf["status"], "skipped")
        self.assertEqual(sf["verdict"], "NOT_APPLICABLE")
        self.assertIsNone(sf["receipt"])
        self.assertEqual(sf["gate"]["choice"], "not_applicable")
        self.assertFalse((out_dir / "workers" / "snowflake-quality" / "request.json").exists())
        self.assertTrue((out_dir / "workers" / "snowflake-quality" / "gate" / "receipt.json").exists())

        self.assertEqual(report["merged_findings"][0]["agent"], "conciseness")
        self.assertEqual(report["merged_findings"][0]["severity"], "high")
        self.assertEqual(report["merged_findings"][0]["adr_id"], "0005")
        self.assertEqual(report["merged_findings"][1]["agent"], "correctness")
        self.assertEqual(report["merged_findings"][1]["severity"], "low")

        bundle = json.loads((out_dir / "workers" / "conciseness" / "bundle.json").read_text())
        self.assertEqual([a["id"] for a in bundle["adrs"]], ["0003", "0004", "0005"])

        self.assertEqual(stat.S_IMODE(out_dir.stat().st_mode), 0o700)
        self.assertEqual(stat.S_IMODE((out_dir / "team-report.json").stat().st_mode), 0o600)
        self.assertFalse((self.state_dir / "active.lock").exists())

        md = (out_dir / "team-report.md").read_text()
        self.assertIn("**Manifest:** `default-review-team`", md)
        self.assertIn("BYOK upstream `$0.0145`", md)
        self.assertIn("ADR 0005", md)
        self.assertIn("NOT_APPLICABLE", md)

    def test_applicability_gate_triggers_review_and_refusal_fails_closed(self) -> None:
        self.install_shims(conciseness_fail=False, gate_applicable=True)
        out_dir = self.root / "run-gate-applicable"
        res = self.run_bot([
            "review",
            "--pr", "acme/web#42",
            "--output", str(out_dir),
            "--state-dir", str(self.state_dir),
        ])
        self.assertEqual(res.returncode, 0, res.stderr)
        report = json.loads((out_dir / "team-report.json").read_text())
        self.assertEqual(report["verdict"], "PASS")
        self.assertEqual(report["totals"]["workers_completed"], 3)
        self.assertEqual(report["totals"]["workers_skipped"], 0)
        sf = next(a for a in report["agents"] if a["agent"] == "snowflake-quality")
        self.assertEqual(sf["status"], "completed")
        self.assertEqual(sf["verdict"], "PASS")
        self.assertTrue(sf["gate"]["applicable"])
        self.assertIsNotNone(sf["receipt"])
        self.assertEqual(len(sf["findings"]), 1)
        self.assertAlmostEqual(report["totals"]["reported_cost_usd"], 0.011, places=6)
        self.assertAlmostEqual(report["totals"]["upstream_cost_usd"], 0.0145, places=6)

        # Gate refusal must fail closed as ERROR (exit 2)
        self.install_shims(conciseness_fail=False, gate_refusal=True)
        out_dir2 = self.root / "run-gate-refusal"
        res2 = self.run_bot([
            "review",
            "--pr", "acme/web#42",
            "--agent", "snowflake-quality",
            "--output", str(out_dir2),
            "--state-dir", str(self.state_dir),
        ])
        self.assertEqual(res2.returncode, 2)
        report2 = json.loads((out_dir2 / "team-report.json").read_text())
        self.assertEqual(report2["verdict"], "ERROR")
        self.assertEqual(report2["totals"]["workers_failed"], 1)

    def test_all_pass_exits_zero(self) -> None:
        self.install_shims(conciseness_fail=False)
        out_dir = self.root / "run-pass"
        res = self.run_bot([
            "review",
            "--pr", "https://github.com/acme/web/pull/42/changes",
            "--output", str(out_dir),
            "--state-dir", str(self.state_dir),
        ])
        self.assertEqual(res.returncode, 0, res.stderr)
        report = json.loads((out_dir / "team-report.json").read_text())
        self.assertEqual(report["verdict"], "PASS")

    def test_dry_run_requires_no_api_key_and_makes_zero_paid_calls(self) -> None:
        out_dir = self.root / "run-dry"
        res = self.run_bot(
            [
                "review",
                "--pr", "acme/web#42",
                "--output", str(out_dir),
                "--state-dir", str(self.state_dir),
                "--dry-run",
            ],
            api_key=None,
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        report = json.loads((out_dir / "team-report.json").read_text())
        self.assertEqual(report["verdict"], "DRY_RUN")
        self.assertEqual(len({a["worker_pid"] for a in report["agents"]}), 3)
        calls = self.log_file.read_text()
        self.assertNotIn("/chat/completions", calls)
        self.assertNotIn("/alpha/decisions", calls)

    def test_budget_gate_blocks_before_spawning_workers(self) -> None:
        out_dir = self.root / "run-over-budget"
        res = self.run_bot([
            "review",
            "--pr", "acme/web#42",
            "--output", str(out_dir),
            "--state-dir", str(self.state_dir),
            "--budget-usd", "0.001",
        ])
        self.assertEqual(res.returncode, 1)
        self.assertIn("exceeds budget", res.stderr)
        self.assertNotIn("/chat/completions", self.log_file.read_text())
        self.assertFalse((self.state_dir / "active.lock").exists())

    def test_worker_http_failure_fails_closed_as_error(self) -> None:
        self.install_shims(fail_model="anthropic/claude-sonnet-5.5")
        out_dir = self.root / "run-worker-fail"
        res = self.run_bot([
            "review",
            "--pr", "acme/web#42",
            "--output", str(out_dir),
            "--state-dir", str(self.state_dir),
        ])
        self.assertEqual(res.returncode, 2)
        report = json.loads((out_dir / "team-report.json").read_text())
        self.assertEqual(report["verdict"], "ERROR")
        self.assertEqual(report["totals"]["workers_failed"], 1)
        self.assertEqual(report["totals"]["workers_completed"], 1)
        self.assertEqual(report["totals"]["workers_skipped"], 1)

    def test_decisions_api_manifest_and_refusal_fail_closed(self) -> None:
        custom = self.root / "decisions-team.json"
        custom.write_text(json.dumps({
            "schema_version": 1,
            "name": "decisions-team",
            "description": "Fast Decisions API manifest",
            "defaults": {"api": "decisions", "model": "google/gemini-decision-1"},
            "agents": [{
                "id": "fast-gate",
                "title": "Decisions API Gate",
                "description": "Fast Decisions API agent",
                "system_prompt": "Check ADR 0005.",
                "adrs": [{
                    "id": "0005",
                    "title": "No over-guarding",
                    "source": {
                        "kind": "github",
                        "repo": "mazzdevs/mazzdevs-swe-preferences",
                        "revision": ADR_SHA,
                        "path": "adr/0005-do-not-re-check-an-invariant-an-upstream-gate-already-guarantees.md",
                    },
                }],
            }],
        }))
        out_dir = self.root / "run-decisions"
        res = self.run_bot([
            "review",
            "--pr", "acme/web#42",
            "--manifest", str(custom),
            "--output", str(out_dir),
            "--state-dir", str(self.state_dir),
        ])
        self.assertEqual(res.returncode, 2, res.stderr)
        report = json.loads((out_dir / "team-report.json").read_text())
        self.assertEqual(report["verdict"], "FAIL")
        self.assertEqual(report["agents"][0]["score"], 5)
        self.assertEqual(report["agents"][0]["adr_assessments"][0]["status"], "FAIL")

        self.install_shims(decisions_refusal=True)
        out_dir2 = self.root / "run-decisions-refusal"
        res2 = self.run_bot([
            "review",
            "--pr", "acme/web#42",
            "--manifest", str(custom),
            "--output", str(out_dir2),
            "--state-dir", str(self.state_dir),
        ])
        self.assertEqual(res2.returncode, 2)
        report2 = json.loads((out_dir2 / "team-report.json").read_text())
        self.assertEqual(report2["verdict"], "ERROR")

    def test_missing_api_key_fails_fast_without_creating_lock(self) -> None:
        out_dir = self.root / "run-no-key"
        res = self.run_bot(
            [
                "review",
                "--pr", "acme/web#42",
                "--output", str(out_dir),
                "--state-dir", str(self.state_dir),
            ],
            api_key=None,
        )
        self.assertEqual(res.returncode, 1)
        self.assertIn("OPENROUTER_API_KEY", res.stderr)
        self.assertFalse(out_dir.exists())
        self.assertFalse((self.state_dir / "active.lock").exists())

    def test_credential_leak_in_diff_refuses_before_paid_call(self) -> None:
        self.install_shims(diff_body="diff --git a/a.ts b/a.ts\n+const k = 'test-openrouter-key-123456';\n")
        out_dir = self.root / "run-cred"
        res = self.run_bot([
            "review",
            "--pr", "acme/web#42",
            "--output", str(out_dir),
            "--state-dir", str(self.state_dir),
        ])
        self.assertEqual(res.returncode, 1)
        self.assertIn("refusing disclosure", res.stderr)
        self.assertNotIn("/chat/completions", self.log_file.read_text())

    def test_model_for_override_enabled_flag_and_local_file_skill(self) -> None:
        mdir = self.root / "custom-team"
        mdir.mkdir()
        (mdir / "checklist.md").write_text("Check for unused branches.\n", encoding="utf-8")
        manifest_path = mdir / "team.json"
        manifest_path.write_text(
            json.dumps({
                "schema_version": 1,
                "name": "custom-team",
                "description": "Custom manifest with local skill and disabled agent",
                "defaults": {"model": "z-ai/glm-5.4", "timeout_seconds": 90},
                "agents": [
                    {
                        "id": "local-reviewer",
                        "title": "Local Reviewer",
                        "description": "Checks local skill",
                        "system_prompt": "Review cleanly.",
                        "skills": [{
                            "id": "dead-branch-check",
                            "source": {"kind": "file", "path": "checklist.md"},
                        }],
                    },
                    {
                        "id": "optional-auditor",
                        "title": "Optional Auditor",
                        "description": "Disabled unless selected",
                        "enabled": False,
                        "system_prompt": "Audit security.",
                    },
                ],
            }),
            encoding="utf-8",
        )

        # Default selection skips enabled:false agent and respects --model-for
        out_dir = self.root / "run-override"
        res = self.run_bot(
            [
                "review",
                "--pr", "acme/web#42",
                "--manifest", str(manifest_path),
                "--model-for", "local-reviewer=google/gemini-3.8-flash",
                "--output", str(out_dir),
                "--state-dir", str(self.state_dir),
                "--dry-run",
            ],
            api_key=None,
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        report = json.loads((out_dir / "team-report.json").read_text())
        self.assertEqual([a["agent"] for a in report["agents"]], ["local-reviewer"])
        bundle = json.loads((out_dir / "workers" / "local-reviewer" / "bundle.json").read_text())
        self.assertEqual(bundle["effective_model"], "google/gemini-3.8-flash")
        self.assertEqual(bundle["timeout_seconds"], 90)
        self.assertEqual(bundle["skills"][0]["source_ref"], "file:checklist.md")

        # Explicit --agent can run an enabled:false agent
        out_dir2 = self.root / "run-explicit-disabled"
        res2 = self.run_bot(
            [
                "review",
                "--pr", "acme/web#42",
                "--manifest", str(manifest_path),
                "--agent", "optional-auditor",
                "--output", str(out_dir2),
                "--state-dir", str(self.state_dir),
                "--dry-run",
            ],
            api_key=None,
        )
        self.assertEqual(res2.returncode, 0, res2.stderr)
        report2 = json.loads((out_dir2 / "team-report.json").read_text())
        self.assertEqual([a["agent"] for a in report2["agents"]], ["optional-auditor"])

    def test_pinned_github_manifest_and_file_source_rejection(self) -> None:
        valid_remote = json.dumps({
            "schema_version": 1,
            "name": "org-standard-team",
            "description": "Shared org manifest from GitHub",
            "agents": [{
                "id": "flash-check",
                "title": "Flash Checker",
                "description": "Fast check",
                "model": "google/gemini-3.8-flash",
                "system_prompt": "Check fast.",
            }],
        })
        self.install_shims(remote_manifest_json=valid_remote)
        out_dir = self.root / "run-remote-manifest"
        ref = f"github:acme/standards@{MANIFEST_SHA}:review-team.json"
        res = self.run_bot(
            [
                "review",
                "--pr", "acme/web#42",
                "--manifest", ref,
                "--output", str(out_dir),
                "--state-dir", str(self.state_dir),
                "--dry-run",
            ],
            api_key=None,
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        report = json.loads((out_dir / "team-report.json").read_text())
        self.assertEqual(report["manifest"]["name"], "org-standard-team")
        self.assertEqual(report["manifest"]["source_ref"], ref)

        # Remote manifest referencing a local file must be rejected
        bad_remote = json.dumps({
            "schema_version": 1,
            "name": "bad-remote",
            "description": "Tries to read local file",
            "agents": [{
                "id": "sneaky",
                "title": "Sneaky",
                "description": "Bad",
                "model": "google/gemini-3.8-flash",
                "system_prompt": "Check.",
                "skills": [{"id": "s1", "source": {"kind": "file", "path": "secret.md"}}],
            }],
        })
        self.install_shims(remote_manifest_json=bad_remote)
        res_bad = self.run_bot(["manifest", "validate", "--manifest", ref], api_key=None)
        self.assertEqual(res_bad.returncode, 1)
        self.assertIn("remote GitHub manifest cannot reference local file", res_bad.stderr)


if __name__ == "__main__":
    unittest.main()
