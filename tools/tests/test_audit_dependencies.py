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
    def test_runs_audit_without_command_line_exceptions_from_repository(self):
        repo = Path(audit.__file__).resolve().parents[1]
        with mock.patch.object(
            audit.subprocess, "run", return_value=mock.Mock(returncode=0)
        ) as run:
            self.assertEqual(audit.main(), 0)
        run.assert_called_once_with(["cargo", "audit"], cwd=repo, check=False)

    def test_propagates_audit_exit_status(self):
        for returncode in (1, 7, -15):
            with self.subTest(returncode=returncode), mock.patch.object(
                audit.subprocess, "run", return_value=mock.Mock(returncode=returncode)
            ) as run:
                self.assertEqual(audit.main(), returncode)
                self.assertEqual(run.call_count, 1)

    def test_subprocess_failure_is_not_swallowed(self):
        with mock.patch.object(
            audit.subprocess, "run", side_effect=FileNotFoundError("cargo")
        ) as run, self.assertRaises(FileNotFoundError):
            audit.main()
        self.assertEqual(run.call_count, 1)


if __name__ == "__main__":
    unittest.main()
