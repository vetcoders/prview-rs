"""Contracts for the repository's merge checks and Gate Shadow workflow."""

from __future__ import annotations

import json
import os
import pathlib
import re
import subprocess
import textwrap
import unittest


ROOT = pathlib.Path(__file__).resolve().parents[2]
WORKFLOW = ROOT / ".github" / "workflows" / "gate.yml"
CI = WORKFLOW.with_name("ci.yml")


class GateWorkflowContractTests(unittest.TestCase):
    def test_action_examples_pair_strict_mode_with_execution_consent(self) -> None:
        for path in ("README.md", "docs/usage.md", "docs/gate-playbook.md"):
            text = (ROOT / path).read_text(encoding="utf-8")
            examples = re.findall(
                r"^([ \t]*)- uses: vetcoders/prview-rs@[^\n]+\n(.*?)(?=^\1- |^```)",
                text,
                re.MULTILINE | re.DOTALL,
            )
            self.assertTrue(examples, path)
            for _, step in examples:
                with self.subTest(path=path, step=step):
                    strict = re.search(r'(?m)^\s*strict: "(true|false)"\s*$', step)
                    self.assertIsNotNone(strict)
                    if strict.group(1) == "true":
                        self.assertRegex(
                            step, r"(?m)^\s*args: [^\n]*--allow-project-execution\b"
                        )

    def test_only_the_same_pull_request_can_supersede_a_run(self) -> None:
        for path, prefix in ((CI, "prview-ci"), (WORKFLOW, "prview-gate")):
            with self.subTest(workflow=path.name):
                group = path.read_text(encoding="utf-8").split("\nconcurrency:\n", 1)[1]
                group = " ".join(group.split("\n\n", 1)[0].split())
                self.assertEqual(
                    group,
                    "group: >- " + prefix + "-${{ github.event_name == 'pull_request' && "
                    "github.event.pull_request.number && "
                    "(github.event.action == 'opened' || github.event.action == 'synchronize') && "
                    "github.run_attempt == '1' && "
                    "!startsWith(github.head_ref, 'release/') && "
                    "format('pr-{0}', github.event.pull_request.number) || "
                    "format('run-{0}-{1}', github.run_id, github.run_attempt) }} "
                    "cancel-in-progress: ${{ github.event_name == 'pull_request' && "
                    "github.event.action == 'synchronize' }}",
                )

    def test_required_checks_fail_closed(self) -> None:
        workflow = CI.read_text(encoding="utf-8")
        job = re.split(
            r"^  [\w-]+:\s*$",
            workflow.split("\n  required:\n", 1)[1],
            maxsplit=1,
            flags=re.M,
        )[0]
        self.assertIn("name: CI required", job)
        self.assertIn("if: ${{ always() }}", job)
        self.assertIn("permissions: {}", job)
        self.assertIn("CHECKS: ${{ toJSON(needs) }}", job)
        self.assertNotIn("continue-on-error", job)
        self.assertNotIn("uses:", job)
        required = [
            "clippy", "fmt", "installer-linux", "installer-macos", "release-automation",
            "security", "test-linux", "test-macos", "windows-process-tree",
        ]
        self.assertIn("needs: [" + ", ".join(required) + "]", job)
        for name in ("test", "installer"):
            for platform, runner, anchor in (("linux", "ubuntu", "&"), ("macos", "macos", "*")):
                node = workflow.split(f"\n  {name}-{platform}:\n", 1)[1].split("\n\n", 1)[0]
                self.assertIn(f"runs-on: {runner}-latest", node)
                self.assertIn(f"steps: {anchor}{name}-steps", node)
                self.assertNotIn("continue-on-error", node)

        # Exercise the actual final step with controlled job results.
        script = textwrap.dedent(job.split("        run: |\n", 1)[1])

        def passes(results: dict) -> bool:
            return subprocess.run(
                ["bash", "-eo", "pipefail", "-c", script],
                env={"PATH": os.environ["PATH"], "CHECKS": json.dumps(results)},
                capture_output=True,
                timeout=5,
            ).returncode == 0

        good = {key: {"result": "success"} for key in required}
        self.assertTrue(passes(good))
        self.assertFalse(passes({}))
        for key in required:
            with self.subTest(job=key):
                missing = {k: v for k, v in good.items() if k != key}
                self.assertFalse(passes(missing))
                self.assertFalse(passes({**missing, "unexpected": {"result": "success"}}))
                for status in ("failure", "cancelled", "skipped"):
                    self.assertFalse(passes({**good, key: {"result": status}}))

    def test_windows_process_tree_job_and_step_timeouts(self) -> None:
        workflow = CI.read_text(encoding="utf-8")
        job = re.split(
            r"^  [\w-]+:\s*$",
            workflow.split("\n  windows-process-tree:\n", 1)[1],
            maxsplit=1,
            flags=re.M,
        )[0]
        self.assertEqual(re.findall(r"^    timeout-minutes: (.+)$", job, re.M), ["25"])

        steps = re.split(r"^      - ", job, flags=re.M)[1:]
        step_timeouts = [
            (step.splitlines()[0], timeout)
            for step in steps
            for timeout in re.findall(r"^        timeout-minutes: (.+)$", step, re.M)
        ]
        self.assertEqual(
            step_timeouts,
            [
                ("name: Prove owned Git transport on Windows", "3"),
                ("name: Prove caller output accounting on Windows", "3"),
                ("name: Prove cancellation owns first and late process trees", "2"),
                ("name: Prove Tokio root-exit ownership", "2"),
                ("name: Prove synchronous root-exit ownership", "2"),
                ("name: Prove pipeline root-exit ownership repeatedly", "2"),
                ("name: Prove context root-exit ownership", "2"),
                ("name: Prove the Windows contract scanner invocation", "3"),
            ],
        )

    def test_gate_shadow_explicitly_opts_in_at_its_gate_invocation(self) -> None:
        workflow = WORKFLOW.read_text(encoding="utf-8")

        gate_invocations = [
            line.strip()
            for line in workflow.splitlines()
            if line.strip().startswith("./target/release/prview gate ")
        ]
        self.assertEqual(
            gate_invocations,
            [
                './target/release/prview gate "${gate_args[@]}" '
                '--allow-project-execution --json > "$json_path"'
            ],
        )
        self.assertIn("permissions:\n  contents: read", workflow)
        self.assertIn("persist-credentials: false", workflow)
        self.assertIn("  pull_request:\n", workflow)
        self.assertNotIn("pull_request_target:", workflow)
        self.assertNotIn("secrets.", workflow)


if __name__ == "__main__":
    unittest.main()
