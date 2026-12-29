"""Contracts for the repository's merge checks and Gate Shadow workflow."""

from __future__ import annotations

import json
import os
import pathlib
import re
import signal
import subprocess
import sys
import tempfile
import textwrap
import time
import unittest


ROOT = pathlib.Path(__file__).resolve().parents[2]
WORKFLOW = ROOT / ".github" / "workflows" / "gate.yml"
CI = WORKFLOW.with_name("ci.yml")
BOUNDED_TEST_RUNNER = ROOT / "tools" / "run_bounded_cargo_test.py"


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

    def test_test_jobs_use_bounded_full_cargo_test_and_preserve_logs(self) -> None:
        workflow = CI.read_text(encoding="utf-8")
        for job_name in ("test-linux", "test-macos"):
            with self.subTest(job=job_name):
                job = re.split(
                    r"^  [\w-]+:\s*$",
                    workflow.split(f"\n  {job_name}:\n", 1)[1],
                    maxsplit=1,
                    flags=re.M,
                )[0]
                self.assertEqual(
                    re.findall(r"^    timeout-minutes: (.+)$", job, re.M),
                    ["25"],
                )

        test_linux_job = re.split(
            r"^  [\w-]+:\s*$",
            workflow.split("\n  test-linux:\n", 1)[1],
            maxsplit=1,
            flags=re.M,
        )[0]
        self.assertIn("steps: &test-steps", test_linux_job)
        self.assertIn("python3 tools/run_bounded_cargo_test.py", test_linux_job)
        timeout_match = re.search(r"--timeout-seconds\s+(\d+)", test_linux_job)
        self.assertIsNotNone(timeout_match)
        timeout_seconds = int(timeout_match.group(1))
        self.assertGreater(timeout_seconds, 0)
        self.assertLess(timeout_seconds, 25 * 60)
        self.assertIn('--log-file "${{ runner.temp }}/cargo-test.log"', test_linux_job)
        self.assertIn("-- cargo test", test_linux_job)
        self.assertNotIn("--skip", test_linux_job)
        self.assertIn("if: failure() || cancelled()", test_linux_job)
        self.assertIn("uses: actions/upload-artifact@v7", test_linux_job)
        self.assertIn("path: ${{ runner.temp }}/cargo-test.log", test_linux_job)

    def test_bounded_cargo_test_runner_reports_all_four_outcomes(self) -> None:
        self.assertTrue(BOUNDED_TEST_RUNNER.exists())
        with tempfile.TemporaryDirectory() as tmpdir:
            tmp = pathlib.Path(tmpdir)

            pass_log = tmp / "pass.log"
            res_pass = subprocess.run(
                [
                    sys.executable,
                    str(BOUNDED_TEST_RUNNER),
                    "--timeout-seconds",
                    "5",
                    "--log-file",
                    str(pass_log),
                    "--",
                    sys.executable,
                    "-c",
                    "print('synthetic-pass-output', flush=True)",
                ],
                capture_output=True,
                text=True,
                timeout=10,
            )
            self.assertEqual(res_pass.returncode, 0, res_pass.stdout + res_pass.stderr)
            pass_text = pass_log.read_text(encoding="utf-8")
            self.assertIn("synthetic-pass-output", pass_text)
            self.assertIn("outcome=pass", pass_text)

            fail_log = tmp / "fail.log"
            res_fail = subprocess.run(
                [
                    sys.executable,
                    str(BOUNDED_TEST_RUNNER),
                    "--timeout-seconds",
                    "5",
                    "--log-file",
                    str(fail_log),
                    "--",
                    sys.executable,
                    "-c",
                    "import sys; print('synthetic-fail-output', flush=True); sys.exit(7)",
                ],
                capture_output=True,
                text=True,
                timeout=10,
            )
            self.assertEqual(res_fail.returncode, 7, res_fail.stdout + res_fail.stderr)
            fail_text = fail_log.read_text(encoding="utf-8")
            self.assertIn("synthetic-fail-output", fail_text)
            self.assertIn("outcome=fail", fail_text)

            timeout_log = tmp / "timeout.log"
            res_timeout = subprocess.run(
                [
                    sys.executable,
                    str(BOUNDED_TEST_RUNNER),
                    "--timeout-seconds",
                    "0.4",
                    "--log-file",
                    str(timeout_log),
                    "--",
                    sys.executable,
                    "-c",
                    "import time; print('synthetic-timeout-output', flush=True); time.sleep(30)",
                ],
                capture_output=True,
                text=True,
                timeout=10,
            )
            self.assertEqual(
                res_timeout.returncode, 124, res_timeout.stdout + res_timeout.stderr
            )
            timeout_text = timeout_log.read_text(encoding="utf-8")
            self.assertIn("synthetic-timeout-output", timeout_text)
            self.assertIn("outcome=timeout", timeout_text)

            cancel_log = tmp / "cancel.log"
            proc = subprocess.Popen(
                [
                    sys.executable,
                    str(BOUNDED_TEST_RUNNER),
                    "--timeout-seconds",
                    "30",
                    "--log-file",
                    str(cancel_log),
                    "--",
                    sys.executable,
                    "-c",
                    "import time; print('synthetic-cancel-ready', flush=True); time.sleep(30)",
                ],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            deadline = time.monotonic() + 5.0
            while time.monotonic() < deadline:
                if cancel_log.exists() and "synthetic-cancel-ready" in cancel_log.read_text(
                    encoding="utf-8"
                ):
                    break
                time.sleep(0.05)
            proc.send_signal(signal.SIGTERM)
            stdout, stderr = proc.communicate(timeout=10)
            self.assertEqual(proc.returncode, 143, stdout + stderr)
            cancel_text = cancel_log.read_text(encoding="utf-8")
            self.assertIn("synthetic-cancel-ready", cancel_text)
            self.assertIn("outcome=cancelled", cancel_text)

    # The two tests below were written during a read-only review of PR #132.
    # NOT RUN as tests: no test command was allowed.

    def test_review132_killed_or_unstarted_command_is_never_green(self) -> None:
        """Control, expected to pass."""
        with tempfile.TemporaryDirectory() as tmpdir:
            for label, command in (
                (
                    "killed",
                    [
                        sys.executable,
                        "-c",
                        "import os, signal; os.kill(os.getpid(), signal.SIGKILL)",
                    ],
                ),
                ("never started", [str(pathlib.Path(tmpdir) / "missing-tool")]),
            ):
                with self.subTest(case=label):
                    result = subprocess.run(
                        [
                            sys.executable,
                            str(BOUNDED_TEST_RUNNER),
                            "--timeout-seconds",
                            "5",
                            "--log-file",
                            str(pathlib.Path(tmpdir) / "run.log"),
                            "--",
                            *command,
                        ],
                        capture_output=True,
                        text=True,
                        timeout=10,
                    )
                    self.assertNotEqual(result.returncode, 0, result.stdout)

    def test_review132_timeout_leaves_no_process_that_ignores_sigterm(self) -> None:
        """Expected to fail at dcc2e45: the runner returns once the leader exits."""
        with tempfile.TemporaryDirectory() as tmpdir:
            pid_file = pathlib.Path(tmpdir) / "child.pid"
            script = (
                "(trap '' TERM; exec sleep 20) >/dev/null 2>&1 & "
                f"echo $! > '{pid_file}'; wait"
            )
            result = subprocess.run(
                [
                    sys.executable,
                    str(BOUNDED_TEST_RUNNER),
                    "--timeout-seconds",
                    "1",
                    "--log-file",
                    str(pathlib.Path(tmpdir) / "run.log"),
                    "--",
                    "sh",
                    "-c",
                    script,
                ],
                capture_output=True,
                text=True,
                timeout=15,
            )
            self.assertEqual(result.returncode, 124, result.stdout)
            child = int(pid_file.read_text(encoding="utf-8"))
            try:
                os.kill(child, 0)
            except ProcessLookupError:
                return
            os.kill(child, signal.SIGKILL)
            self.fail("a child that ignores SIGTERM outlived the timed-out run")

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
