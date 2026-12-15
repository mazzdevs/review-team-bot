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

if model == "anthropic/claude-sonnet-5.5":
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

    def run_bot(self, args: list[str], *, api_key: str | None = "test-openrouter-key-123456", extra_env: dict[str, str] | None = None) -> subprocess.CompletedProcess[str]:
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

    def test_parallel_workers_merge_and_byok_cost(self) -> None:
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
        self.assertEqual(report["totals"]["workers_spawned"], 2)
        self.assertEqual(report["totals"]["workers_completed"], 2)
        self.assertEqual(report["totals"]["workers_failed"], 0)
        self.assertEqual(report["totals"]["blocking_failures"], 1)
        self.assertAlmostEqual(report["totals"]["reported_cost_usd"], 0.009, places=6)
        self.assertAlmostEqual(report["totals"]["upstream_cost_usd"], 0.014, places=6)

        # Two separate OS worker PIDs
        pids = [p["worker_pid"] for p in report["personas"]]
        self.assertEqual(len(set(pids)), 2)

        # Deterministic severity sorting: HIGH conciseness finding first, LOW correctness second
        self.assertEqual(report["merged_findings"][0]["persona"], "conciseness")
        self.assertEqual(report["merged_findings"][0]["severity"], "high")
        self.assertEqual(report["merged_findings"][0]["adr_id"], "0005")
        self.assertEqual(report["merged_findings"][1]["persona"], "correctness")
        self.assertEqual(report["merged_findings"][1]["severity"], "low")

        # Conciseness bundle has all 3 ADRs pinned and resolved
        bundle = json.loads((out_dir / "workers" / "conciseness" / "bundle.json").read_text())
        self.assertEqual([a["id"] for a in bundle["adrs"]], ["0003", "0004", "0005"])

        # Private permissions 0700 dir / 0600 files and active.lock released
        self.assertEqual(stat.S_IMODE(out_dir.stat().st_mode), 0o700)
        self.assertEqual(stat.S_IMODE((out_dir / "team-report.json").stat().st_mode), 0o600)
        self.assertFalse((self.state_dir / "active.lock").exists())

        # Markdown report includes BYOK upstream cost and persona badges
        md = (out_dir / "team-report.md").read_text()
        self.assertIn("BYOK upstream `$0.0140`", md)
        self.assertIn("ADR 0005", md)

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
        self.assertEqual(len({p["worker_pid"] for p in report["personas"]}), 2)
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
        self.assertIn("exceeds --budget-usd", res.stderr)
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

    def test_decisions_api_persona_and_refusal_fail_closed(self) -> None:
        custom = self.root / "decisions-persona.json"
        custom.write_text(json.dumps({
            "schema_version": 1,
            "name": "fast-gate",
            "title": "Decisions API Gate",
            "description": "Fast Decisions API persona",
            "api": "decisions",
            "preferred_model": "google/gemini-decision-1",
            "system_prompt": "Check ADR 0005.",
            "adrs": [{
                "id": "0005",
                "title": "No over-guarding",
                "source": {
                    "kind": "github",
                    "repo": "mazzdevs/mazzdevs-swe-preferences",
                    "revision": ADR_SHA,
                    "path": "adr/0005-do-not-re-check-an-invariant-an-upstream-gate-already-guarantees.md"
                }
            }]
        }))
        out_dir = self.root / "run-decisions"
        res = self.run_bot([
            "review",
            "--pr", "acme/web#42",
            "--persona", str(custom),
            "--output", str(out_dir),
            "--state-dir", str(self.state_dir),
        ])
        self.assertEqual(res.returncode, 2)
        report = json.loads((out_dir / "team-report.json").read_text())
        self.assertEqual(report["verdict"], "FAIL")
        self.assertEqual(report["personas"][0]["score"], 5)
        self.assertEqual(report["personas"][0]["adr_assessments"][0]["status"], "FAIL")

        # Refusal must fail closed as ERROR
        self.install_shims(decisions_refusal=True)
        out_dir2 = self.root / "run-decisions-refusal"
        res2 = self.run_bot([
            "review",
            "--pr", "acme/web#42",
            "--persona", str(custom),
            "--output", str(out_dir2),
            "--state-dir", str(self.state_dir),
        ])
        self.assertEqual(res2.returncode, 2)
        report2 = json.loads((out_dir2 / "team-report.json").read_text())
        self.assertEqual(report2["verdict"], "ERROR")

    def test_missing_api_key_fails_fast_without_creating_lock(self) -> None:
        out_dir = self.root / "run-nokey"
        res = self.run_bot(
            ["review", "--pr", "acme/web#42", "--output", str(out_dir), "--state-dir", str(self.state_dir)],
            api_key=None,
        )
        self.assertEqual(res.returncode, 1)
        self.assertIn("OPENROUTER_API_KEY", res.stderr)
        self.assertFalse((self.state_dir / "active.lock").exists())

    def test_credential_leak_in_diff_refuses_before_paid_call(self) -> None:
        secret = "SUPER_SECRET_TEST_TOKEN_987654321"
        self.install_shims(diff_body=f"diff --git a/a.ts b/a.ts\n+{secret}\n")
        out_dir = self.root / "run-secret"
        res = self.run_bot(
            ["review", "--pr", "acme/web#42", "--output", str(out_dir), "--state-dir", str(self.state_dir)],
            extra_env={"MY_TEST_SECRET": secret},
        )
        self.assertEqual(res.returncode, 1)
        self.assertIn("credential", res.stderr.lower())
        self.assertNotIn("/chat/completions", self.log_file.read_text())

    def test_model_for_override_and_local_file_skill(self) -> None:
        pdir = self.root / "custom-personas"
        pdir.mkdir()
        (pdir / "checklist.md").write_text("Check for dead branches.\n", encoding="utf-8")
        (pdir / "local.json").write_text(json.dumps({
            "schema_version": 1,
            "name": "local-reviewer",
            "title": "Local File Skill Reviewer",
            "description": "Uses a local markdown skill file",
            "preferred_model": "z-ai/glm-5.4",
            "system_prompt": "Review cleanly.",
            "skills": [{
                "id": "dead-branch-check",
                "source": {"kind": "file", "path": "checklist.md"}
            }],
            "adrs": []
        }), encoding="utf-8")
        out_dir = self.root / "run-override"
        res = self.run_bot([
            "review",
            "--pr", "acme/web#42",
            "--personas-dir", str(pdir),
            "--persona", "local",
            "--model-for", "local-reviewer=google/gemini-3.8-flash",
            "--output", str(out_dir),
            "--state-dir", str(self.state_dir),
            "--dry-run",
        ], api_key=None)
        self.assertEqual(res.returncode, 0, res.stderr)
        bundle = json.loads((out_dir / "workers" / "local-reviewer" / "bundle.json").read_text())
        self.assertEqual(bundle["effective_model"], "google/gemini-3.8-flash")
        self.assertEqual(bundle["skills"][0]["source_ref"], "file:checklist.md")
        self.assertIn("dead branches", bundle["skills"][0]["content"])


if __name__ == "__main__":
    unittest.main()
