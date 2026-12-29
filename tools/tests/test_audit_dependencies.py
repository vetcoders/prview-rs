import importlib.util
from pathlib import Path
import unittest
from unittest import mock

SPEC = importlib.util.spec_from_file_location(
    "audit_dependencies", Path(__file__).resolve().parents[1] / "audit_dependencies.py"
)
audit = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(audit)


class DependencyAuditTests(unittest.TestCase):
    def test_validates_locked_graph_before_audit_without_exceptions(self):
        repo = Path(audit.__file__).resolve().parents[1]
        with mock.patch.object(
            audit.subprocess, "run", return_value=mock.Mock(returncode=0)
        ) as run:
            self.assertEqual(audit.main(), 0)
        self.assertEqual(
            run.call_args_list,
            [
                mock.call(
                    ["cargo", "metadata", "--locked", "--format-version", "1"],
                    cwd=repo,
                    check=False,
                    stdout=audit.subprocess.DEVNULL,
                ),
                mock.call(["cargo", "audit"], cwd=repo, check=False),
            ],
        )

    def test_invalid_lockfile_cannot_reach_the_advisory_scan(self):
        with mock.patch.object(
            audit.subprocess, "run", return_value=mock.Mock(returncode=101)
        ) as run:
            self.assertEqual(audit.main(), 101)
        self.assertEqual(run.call_count, 1)
        self.assertEqual(run.call_args.args[0][:3], ["cargo", "metadata", "--locked"])

    def test_propagates_audit_exit_status(self):
        for returncode in (1, 7, -15):
            with self.subTest(returncode=returncode), mock.patch.object(
                audit.subprocess,
                "run",
                side_effect=[mock.Mock(returncode=0), mock.Mock(returncode=returncode)],
            ) as run:
                self.assertEqual(audit.main(), returncode)
                self.assertEqual(run.call_count, 2)

    def test_subprocess_failure_is_not_swallowed(self):
        with mock.patch.object(
            audit.subprocess, "run", side_effect=FileNotFoundError("cargo")
        ) as run, self.assertRaises(FileNotFoundError):
            audit.main()
        self.assertEqual(run.call_count, 1)


if __name__ == "__main__":
    unittest.main()
