"""Schema-3.0 provenance contract tests for `tools/validate_merge_gate.py`.

Every fixture here is a REAL `MERGE_GATE.json` emitted by prview (schema 3.0),
mutated in exactly one way. `valid_base.json` is the unmutated control: if a
change to the validator makes it fail, the validator rejects artifacts the tool
actually writes.

The four negatives are the shapes an earlier validator certified as clean while
the contract in `docs/contracts/merge_gate.md` forbids them: a 3.0 gate with no
`provenance_contradictions` field at all, a contradiction with no review signal,
signals that count correctly but name the wrong rows, and a row attributed to a
check the gate never emitted.
"""

from __future__ import annotations

import copy
import json
import tempfile
import importlib.util
import pathlib
import unittest


TOOLS = pathlib.Path(__file__).resolve().parents[1]
SCRIPT = TOOLS / "validate_merge_gate.py"
FIXTURES = TOOLS / "fixtures" / "merge-gate"
SPEC = importlib.util.spec_from_file_location("validate_merge_gate", SCRIPT)
assert SPEC is not None and SPEC.loader is not None
MODULE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MODULE)


def validate(name: str) -> list[str]:
    return MODULE.validate(FIXTURES / f"{name}.json")


def validate_with_scope(scope: object, check_name: str = "Cargo test") -> list[str]:
    """Validate the real control gate with one `scope` object grafted on."""
    import json
    import tempfile

    gate = json.loads((FIXTURES / "valid_base.json").read_text(encoding="utf-8"))
    row = next(check for check in gate["checks"] if check["name"] == check_name)
    row["scope"] = scope
    with tempfile.TemporaryDirectory() as temp:
        path = pathlib.Path(temp) / "MERGE_GATE.json"
        path.write_text(json.dumps(gate), encoding="utf-8")
        return MODULE.validate(path)


class ProvenanceContradictionContractTests(unittest.TestCase):
    def test_real_gate_without_contradictions_validates(self) -> None:
        # The control. A validator that cannot pass this rejects live packs.
        self.assertEqual(validate("valid_base"), [])

    def test_missing_root_array_is_an_issue(self) -> None:
        # 3.0 requires the array even when empty: omitting it is how a
        # contradiction disappears without anything noticing.
        issues = validate("missing_root")
        self.assertTrue(
            any("provenance_contradictions" in issue for issue in issues),
            issues,
        )

    def test_contradiction_without_any_review_signal_is_an_issue(self) -> None:
        # `decision.review_caveats` absent while a row stands: the gate names
        # the disagreement in one field and hides it from the one a reviewer
        # reads.
        issues = validate("missing_signals")
        self.assertTrue(
            any("review_caveats" in issue for issue in issues),
            issues,
        )

    def test_duplicated_signal_does_not_cover_a_second_row(self) -> None:
        # Two rows, two signals, both announcing the FIRST row. Counting alone
        # called this correspondence; the second contradiction is unannounced
        # and the extra signal is unsupported.
        issues = validate("duplicate_signal")
        self.assertTrue(
            any("missing" in issue for issue in issues),
            issues,
        )
        self.assertTrue(
            any("no provenance_contradictions row supports" in issue for issue in issues),
            issues,
        )

    def test_row_attributed_to_an_unemitted_check_is_an_issue(self) -> None:
        # `check_id` is the same value as `checks[].id`; a row pointing outside
        # that set is evidence no reader can follow back to anything.
        issues = validate("unknown_check")
        self.assertTrue(
            any("check_id" in issue for issue in issues),
            issues,
        )


class ScopeObjectContractTests(unittest.TestCase):
    """`scope` describes a command that ran. It may not contradict itself."""

    def test_an_honest_narrowed_scope_validates(self) -> None:
        self.assertEqual(
            validate_with_scope(
                {
                    "mode": "change-scoped",
                    "reason": "change-scoped selection",
                    "inputs": 3,
                    "selected": 2,
                    "universe": 4,
                    "selector": "-p app -p core",
                }
            ),
            [],
        )

    def test_an_honest_full_scope_validates(self) -> None:
        self.assertEqual(
            validate_with_scope(
                {
                    "mode": "full",
                    "reason": "unsupported input: src/limits.yaml",
                    "inputs": 3,
                    "selected": None,
                    "universe": None,
                    "selector": None,
                }
            ),
            [],
        )

    def test_a_full_run_may_not_publish_a_selector(self) -> None:
        # The one shape that makes the pack contradict itself: the mode says
        # the whole suite ran, the selector says a fragment of it did.
        issues = validate_with_scope(
            {
                "mode": "full",
                "reason": "unsupported input: src/limits.yaml",
                "selector": "-p core",
            }
        )
        self.assertTrue(
            any("selector must be null when mode is 'full'" in issue for issue in issues),
            issues,
        )

    def test_a_full_run_may_not_publish_a_selection_count(self) -> None:
        issues = validate_with_scope(
            {"mode": "full", "reason": "why", "selected": 2}
        )
        self.assertTrue(
            any("selected must be null when mode is 'full'" in issue for issue in issues),
            issues,
        )

    def test_an_empty_selection_is_a_valid_narrowing(self) -> None:
        # Nothing to run is a real answer, and the row that carries it is a
        # `skipped` one. It must not need a selector to be valid.
        self.assertEqual(
            validate_with_scope(
                {
                    "mode": "change-scoped",
                    "reason": "change-scoped selection",
                    "inputs": 1,
                    "selected": 0,
                    "universe": 2,
                    "selector": None,
                }
            ),
            [],
        )


class EvidenceScopeContractTests(unittest.TestCase):
    """3.2 evidence cannot disappear or contradict its stated measurement kind."""

    def setUp(self) -> None:
        self.gate = json.loads((FIXTURES / "valid_base.json").read_text())
        self.gate.update({
            "schema_version": "3.2",
            "security_scope": {
                "requested": "extended", "source": "recorded_check_results",
                "checks": [{"id": "semgrep_scan", "name": "Semgrep scan",
                            "execution": "executed", "status": "passed", "reason": None}],
            },
            "coverage_evidence": {
                "kind": "source_test_change_match", "execution_coverage_measured": False,
                "measured_field_meaning": "heuristic_evaluated", "weak_match_count": 0,
            },
            "loctree_evidence": {
                "scope": "whole_repository", "comparison_kind": "not_available",
                "finding_identities_compared": False, "net_counts_unchanged": None,
                "count_deltas": None, "base_sha": None, "target_sha": None,
            },
        })

    def issues(self, gate: dict) -> list[str]:
        with tempfile.TemporaryDirectory() as temp:
            path = pathlib.Path(temp) / "MERGE_GATE.json"
            path.write_text(json.dumps(gate))
            return MODULE.validate(path)

    def test_valid_evidence_and_recorded_security_states(self) -> None:
        self.assertEqual(self.issues(self.gate), [])
        for execution, status in [("executed", "passed"), ("cached", "passed"),
                                  ("error", "error"), ("skipped_at_runtime", "skipped"),
                                  ("not_executed", "skipped")]:
            with self.subTest(execution=execution):
                row = self.gate["security_scope"]["checks"][0]
                row.update(execution=execution, status=status, reason="observed reason")
                self.assertEqual(self.issues(self.gate), [])
        self.gate["security_scope"].update(requested="disabled", checks=[])
        self.assertEqual(self.issues(self.gate), [])

    def test_all_three_objects_are_required_only_from_3_2(self) -> None:
        for name in ("security_scope", "coverage_evidence", "loctree_evidence"):
            for bad in ("missing", None, [], "scope", True):
                with self.subTest(name=name, bad=bad):
                    gate = copy.deepcopy(self.gate)
                    if bad == "missing":
                        del gate[name]
                    else:
                        gate[name] = bad
                    self.assertTrue(any(name in issue for issue in self.issues(gate)))
        for version in ("3.0", "3.1"):
            gate = copy.deepcopy(self.gate)
            gate["schema_version"] = version
            for name in ("security_scope", "coverage_evidence", "loctree_evidence"):
                del gate[name]
            self.assertEqual(self.issues(gate), [])

    def test_every_evidence_member_is_required_including_nullable_members(self) -> None:
        for name in ("security_scope", "coverage_evidence", "loctree_evidence"):
            for field in self.gate[name]:
                with self.subTest(name=name, field=field):
                    gate = copy.deepcopy(self.gate)
                    del gate[name][field]
                    self.assertTrue(any(f"{name}" in issue and field in issue
                                        for issue in self.issues(gate)))

    def test_security_metadata_and_rows_reject_malformed_values(self) -> None:
        for field, bad in [("requested", "complete"), ("requested", []),
                           ("source", "assumed"), ("checks", {}), ("checks", None),
                           ("checks", [None])]:
            with self.subTest(field=field, bad=bad):
                gate = copy.deepcopy(self.gate)
                gate["security_scope"][field] = bad
                self.assertTrue(self.issues(gate))
        for field, bad in [("id", ""), ("name", ""), ("execution", "assumed"),
                           ("execution", {}), ("status", "PASS"), ("status", []),
                           ("reason", 1)]:
            gate = copy.deepcopy(self.gate)
            gate["security_scope"]["checks"][0][field] = bad
            self.assertTrue(self.issues(gate), (field, bad))
        for field in self.gate["security_scope"]["checks"][0]:
            gate = copy.deepcopy(self.gate)
            del gate["security_scope"]["checks"][0][field]
            self.assertTrue(self.issues(gate), field)

    def test_security_execution_status_pairs_follow_recorded_results(self) -> None:
        for execution, statuses in [
            ("not_executed", ["passed", "failed", "warnings", "error"]),
            ("skipped_at_runtime", ["passed", "failed", "warnings", "error"]),
            ("error", ["passed", "failed", "warnings", "skipped"]),
            ("executed", ["skipped", "error"]),
        ]:
            for status in statuses:
                with self.subTest(execution=execution, status=status):
                    gate = copy.deepcopy(self.gate)
                    gate["security_scope"]["checks"][0].update(execution=execution, status=status)
                    self.assertTrue(self.issues(gate))
        # The producer records cache provenance before inspecting status. Do
        # not silently redefine a cached result as necessarily successful.
        for status in ["passed", "failed", "warnings", "skipped", "error"]:
            gate = copy.deepcopy(self.gate)
            gate["security_scope"]["checks"][0].update(execution="cached", status=status)
            self.assertEqual(self.issues(gate), [])

    def test_coverage_kind_and_integer_weak_count_are_explicit(self) -> None:
        for field, bad in [("kind", "line_coverage"), ("kind", {}),
                           ("execution_coverage_measured", True),
                           ("execution_coverage_measured", 0),
                           ("measured_field_meaning", "execution"),
                           *(('weak_match_count', value) for value in [True, -1, 0.5, "0", None])]:
            with self.subTest(field=field, bad=bad):
                gate = copy.deepcopy(self.gate)
                gate["coverage_evidence"][field] = bad
                self.assertTrue(self.issues(gate))

    def test_loctree_zero_and_nonzero_deltas_remain_count_evidence(self) -> None:
        evidence = self.gate["loctree_evidence"]
        evidence.update(comparison_kind="net_count_delta", base_sha="base", target_sha="target",
                        count_deltas={"dead_exports": 0, "cycles": 0, "unused_symbols": 0},
                        net_counts_unchanged=True)
        self.assertEqual(self.issues(self.gate), [])
        evidence["count_deltas"]["dead_exports"] = -1
        evidence["net_counts_unchanged"] = False
        self.assertEqual(self.issues(self.gate), [])
        evidence["net_counts_unchanged"] = True
        self.assertTrue(self.issues(self.gate))
        evidence["net_counts_unchanged"] = False
        for field in ("dead_exports", "cycles", "unused_symbols"):
            for bad in [None, True, 1.5, "1"]:
                gate = copy.deepcopy(self.gate)
                gate["loctree_evidence"]["count_deltas"][field] = bad
                self.assertTrue(self.issues(gate), (field, bad))
        for field in ("base_sha", "target_sha"):
            gate = copy.deepcopy(self.gate)
            gate["loctree_evidence"][field] = None
            self.assertTrue(self.issues(gate))
        del evidence["count_deltas"]["cycles"]
        self.assertTrue(self.issues(self.gate))

    def test_unavailable_loctree_may_not_claim_a_measured_delta(self) -> None:
        for field, bad in [("scope", "diff"), ("comparison_kind", "identical_findings"),
                           ("comparison_kind", []), ("finding_identities_compared", True),
                           ("finding_identities_compared", 0), ("net_counts_unchanged", True),
                           ("count_deltas", {}), ("base_sha", "base"), ("target_sha", 42)]:
            gate = copy.deepcopy(self.gate)
            gate["loctree_evidence"][field] = bad
            self.assertTrue(self.issues(gate), (field, bad))


class InlineFindingsNotRunContractTests(unittest.TestCase):
    """Schema >= 3.2 enforces not_run -> SKIP; legacy < 3.2 keeps not_run -> PASS readable."""

    def make_gate(
        self,
        *,
        status: str,
        effective_class: str,
        schema_version: str = "3.2",
        findings_count: int = 0,
        file_path: str | None = None,
        disposition: str = "clean",
    ) -> dict:
        gate = json.loads((FIXTURES / "valid_base.json").read_text(encoding="utf-8"))
        gate["schema_version"] = schema_version
        if schema_version == "3.2":
            gate.update({
                "security_scope": {
                    "requested": "disabled",
                    "source": "recorded_check_results",
                    "checks": [],
                },
                "coverage_evidence": {
                    "kind": "source_test_change_match",
                    "execution_coverage_measured": False,
                    "measured_field_meaning": "heuristic_evaluated",
                    "weak_match_count": 0,
                },
                "loctree_evidence": {
                    "scope": "whole_repository",
                    "comparison_kind": "not_available",
                    "finding_identities_compared": False,
                    "net_counts_unchanged": None,
                    "count_deltas": None,
                    "base_sha": None,
                    "target_sha": None,
                },
            })
        gate["inline_findings"] = {
            "file": file_path,
            "file_exists": file_path is not None,
            "status": status,
            "severity": "warn",
            "blocking": False,
            "effective_class": effective_class,
            "enforcement_disposition": disposition,
            "findings_count": findings_count,
            "introduced_count": 0,
            "preexisting_count": 0,
        }
        gate["files"]["inline_findings"] = file_path
        return gate

    def issues(self, gate: dict) -> list[str]:
        with tempfile.TemporaryDirectory() as temp:
            path = pathlib.Path(temp) / "MERGE_GATE.json"
            path.write_text(json.dumps(gate), encoding="utf-8")
            return MODULE.validate(path)

    def test_schema_3_2_not_run_with_skip_and_no_sarif_validates(self) -> None:
        gate = self.make_gate(
            schema_version="3.2", status="not_run", effective_class="SKIP"
        )
        self.assertEqual(self.issues(gate), [])

    def test_schema_3_2_not_run_with_pass_is_rejected(self) -> None:
        gate = self.make_gate(
            schema_version="3.2", status="not_run", effective_class="PASS"
        )
        issues = self.issues(gate)
        self.assertTrue(
            any("cannot accompany effective_class" in issue for issue in issues),
            issues,
        )

    def test_legacy_schema_3_0_and_3_1_not_run_with_pass_remains_valid(self) -> None:
        for version in ("3.0", "3.1"):
            with self.subTest(schema_version=version):
                gate = self.make_gate(
                    schema_version=version, status="not_run", effective_class="PASS"
                )
                self.assertEqual(self.issues(gate), [])

    def test_passed_with_skip_is_rejected(self) -> None:
        gate = self.make_gate(
            schema_version="3.2", status="passed", effective_class="SKIP"
        )
        issues = self.issues(gate)
        self.assertTrue(
            any("cannot accompany effective_class" in issue for issue in issues),
            issues,
        )

    def test_not_run_with_nonzero_findings_is_rejected(self) -> None:
        gate = self.make_gate(
            schema_version="3.2",
            status="not_run",
            effective_class="SKIP",
            findings_count=1,
            file_path="30_context/INLINE_FINDINGS.sarif",
        )
        issues = self.issues(gate)
        self.assertTrue(
            any("cannot accompany effective_class" in issue for issue in issues),
            issues,
        )


class QualityStatusAndChecksSummaryContractTests(unittest.TestCase):
    """3.0+ quality_status and checks_summary prevent empty/skipped runs from passing."""

    def setUp(self) -> None:
        self.base = json.loads((FIXTURES / "valid_base.json").read_text(encoding="utf-8"))

    def issues(self, gate: dict) -> list[str]:
        with tempfile.TemporaryDirectory() as temp:
            path = pathlib.Path(temp) / "MERGE_GATE.json"
            path.write_text(json.dumps(gate), encoding="utf-8")
            return MODULE.validate(path)

    def zero_executed_gate(self) -> dict:
        gate = copy.deepcopy(self.base)
        gate["checks"] = [
            {
                "id": f"check_{idx}",
                "name": f"Check {idx}",
                "status": "skipped",
                "execution_state": "skipped",
                "outcome": "skipped",
                "class": "SKIP",
                "severity": "warn",
                "policy_conclusion": "advisory",
                "confidence_impact": "degraded",
                "merge_impact": "review_required",
                "blocking": False,
                "duration_secs": 0.0,
                "cached": None,
                "reason": "fast remote-only preset",
                "evidence": "fast remote-only preset",
                "log": None,
            }
            for idx in range(12)
        ]
        gate["checks_summary"] = {
            "executed": 0,
            "passed": 0,
            "failed": 0,
            "warned": 0,
            "skipped": 12,
            "total": 12,
        }
        gate["inline_findings"] = {
            "file": None,
            "file_exists": False,
            "status": "not_run",
            "severity": "warn",
            "blocking": False,
            "effective_class": "SKIP",
            "enforcement_disposition": "clean",
            "findings_count": 0,
            "introduced_count": 0,
            "preexisting_count": 0,
        }
        gate["files"]["inline_findings"] = None
        gate["decision"].update(
            {
                "verdict": "CONDITIONAL",
                "allow_merge": False,
                "analysis_status": "degraded",
                "merge_recommendation": "review_required",
                "policy_allow_merge": True,
                "enforcement_disposition": "review_required",
                "quality_status": "not_evaluated",
                "quality_pass": False,
                "quality_failures": [],
                "introduced_quality_failures": [],
                "preexisting_quality_failures": [],
                "mixed_quality_failures": [],
                "unclassified_quality_failures": [],
                "quality_failure_details": [],
                "blocking_issues": [],
            }
        )
        return gate

    def test_zero_executed_twelve_skipped_not_evaluated_validates(self) -> None:
        self.assertEqual(self.issues(self.zero_executed_gate()), [])

    def test_zero_executed_degraded_pack_cannot_claim_quality_pass(self) -> None:
        gate = self.zero_executed_gate()
        gate["decision"]["quality_status"] = "passed"
        gate["decision"]["quality_pass"] = True
        issues = self.issues(gate)
        self.assertTrue(
            any("zero checks executed" in issue for issue in issues), issues
        )

        # Even if quality_status is omitted on a 3.x pack, 0 executed + degraded skips cannot pass.
        del gate["decision"]["quality_status"]
        issues = self.issues(gate)
        self.assertTrue(
            any("zero checks executed" in issue for issue in issues), issues
        )

    def test_incomplete_quality_status_validates_with_executed_check(self) -> None:
        gate = self.zero_executed_gate()
        gate["checks"] = [
            {
                "id": "semgrep_scan",
                "name": "Semgrep scan",
                "status": "passed",
                "execution_state": "executed",
                "outcome": "passed",
                "class": "PASS",
                "severity": "warn",
                "policy_conclusion": "satisfied",
                "confidence_impact": "complete",
                "merge_impact": "approve",
                "blocking": False,
                "duration_secs": 0.2,
                "cached": False,
                "reason": None,
                "evidence": "20_quality/semgrep_scan.result.json",
                "log": "20_quality/semgrep_scan.log",
            },
            {
                "id": "cargo_test",
                "name": "Cargo test",
                "status": "skipped",
                "execution_state": "skipped",
                "outcome": "skipped",
                "class": "SKIP",
                "severity": "warn",
                "policy_conclusion": "advisory",
                "confidence_impact": "incomplete",
                "merge_impact": "review_required",
                "blocking": False,
                "duration_secs": 0.0,
                "cached": None,
                "reason": "project execution not authorized; use --allow-project-execution (NOT_RUN)",
                "evidence": "project execution not authorized; use --allow-project-execution (NOT_RUN)",
                "log": None,
            },
        ]
        gate["checks_summary"] = {
            "executed": 1,
            "passed": 1,
            "failed": 0,
            "warned": 0,
            "skipped": 1,
            "total": 2,
        }
        gate["decision"]["analysis_status"] = "incomplete"
        gate["decision"]["quality_status"] = "incomplete"
        gate["decision"]["quality_pass"] = False
        self.assertEqual(self.issues(gate), [])

        # Reject not_evaluated when at least one check actually ran.
        gate["decision"]["quality_status"] = "not_evaluated"
        self.assertTrue(
            any("requires zero executed checks" in issue for issue in self.issues(gate))
        )

    def test_incomplete_rejected_when_zero_checks_executed(self) -> None:
        gate = self.zero_executed_gate()
        gate["decision"]["quality_status"] = "incomplete"
        issues = self.issues(gate)
        self.assertTrue(
            any("requires at least one executed check" in issue for issue in issues),
            issues,
        )

    def test_checks_summary_mismatch_is_rejected(self) -> None:
        gate = self.zero_executed_gate()
        gate["checks_summary"]["executed"] = 1
        gate["checks_summary"]["total"] = 13
        issues = self.issues(gate)
        self.assertTrue(any("checks_summary" in issue for issue in issues), issues)

    def test_incomplete_quality_status_requires_incomplete_analysis_status(self) -> None:
        gate = self.zero_executed_gate()
        gate["checks"] = [
            {
                "id": "semgrep_scan",
                "name": "Semgrep scan",
                "status": "passed",
                "execution_state": "executed",
                "outcome": "passed",
                "class": "PASS",
                "severity": "warn",
                "policy_conclusion": "satisfied",
                "confidence_impact": "complete",
                "merge_impact": "approve",
                "blocking": False,
                "duration_secs": 0.2,
                "cached": False,
                "reason": None,
                "evidence": "20_quality/semgrep_scan.result.json",
                "log": "20_quality/semgrep_scan.log",
            },
        ]
        gate["checks_summary"] = {
            "executed": 1,
            "passed": 1,
            "failed": 0,
            "warned": 0,
            "skipped": 0,
            "total": 1,
        }
        gate["decision"]["quality_status"] = "incomplete"
        gate["decision"]["quality_pass"] = False
        for bad_analysis in ("complete", "degraded"):
            with self.subTest(analysis_status=bad_analysis):
                mutated = copy.deepcopy(gate)
                mutated["decision"]["analysis_status"] = bad_analysis
                issues = self.issues(mutated)
                self.assertTrue(
                    any("analysis_status == 'incomplete'" in issue for issue in issues),
                    issues,
                )

    def test_not_evaluated_quality_status_rejects_complete_analysis_status(self) -> None:
        gate = self.zero_executed_gate()
        gate["decision"]["analysis_status"] = "complete"
        issues = self.issues(gate)
        self.assertTrue(
            any("analysis_status != 'complete'" in issue for issue in issues),
            issues,
        )

    def test_heuristics_only_with_degraded_code_skips_accepts_not_evaluated_and_rejects_passed(
        self,
    ) -> None:
        gate = self.zero_executed_gate()
        gate["checks"] = [
            {
                "id": "heuristics_loctree",
                "name": "heuristics_loctree",
                "status": "passed",
                "execution_state": "executed",
                "outcome": "passed",
                "class": "PASS",
                "severity": "warn",
                "policy_conclusion": "satisfied",
                "confidence_impact": "complete",
                "merge_impact": "approve",
                "blocking": False,
                "duration_secs": 0.0,
                "cached": False,
                "reason": None,
                "evidence": "20_quality/heuristics_loctree.result.json",
                "log": "20_quality/heuristics_loctree.log",
            },
            {
                "id": "cargo",
                "name": "Cargo check",
                "status": "skipped",
                "execution_state": "skipped",
                "outcome": "skipped",
                "class": "SKIP",
                "severity": "warn",
                "policy_conclusion": "advisory",
                "confidence_impact": "degraded",
                "merge_impact": "review_required",
                "blocking": False,
                "duration_secs": 0.0,
                "cached": None,
                "reason": "fast remote-only preset",
                "evidence": "fast remote-only preset",
                "log": None,
            },
        ]
        gate["checks_summary"] = {
            "executed": 1,
            "passed": 1,
            "failed": 0,
            "warned": 0,
            "skipped": 1,
            "total": 2,
        }
        gate["decision"]["analysis_status"] = "degraded"
        gate["decision"]["quality_status"] = "not_evaluated"
        gate["decision"]["quality_pass"] = False
        self.assertEqual(self.issues(gate), [])

        forged_pass = copy.deepcopy(gate)
        forged_pass["decision"]["quality_status"] = "passed"
        forged_pass["decision"]["quality_pass"] = True
        issues = self.issues(forged_pass)
        self.assertTrue(
            any("heuristics_loctree" in issue for issue in issues),
            issues,
        )

    def test_unhashable_quality_status_returns_validation_error_instead_of_type_error(
        self,
    ) -> None:
        for bad_value in ([], {}):
            with self.subTest(quality_status=bad_value):
                gate = self.zero_executed_gate()
                gate["decision"]["quality_status"] = bad_value
                issues = self.issues(gate)
                self.assertTrue(
                    any("decision.quality_status must be one of" in issue for issue in issues),
                    issues,
                )

    def test_ignored_unavailable_skip_does_not_block_passed_quality_status(self) -> None:
        for exec_state, outcome, reason in (
            ("unavailable", "unavailable", "semgrep not installed"),
            ("unknown", "unknown", "custom ignored skip"),
        ):
            with self.subTest(execution_state=exec_state):
                gate = self.zero_executed_gate()
                gate["checks"] = [
                    {
                        "id": "semgrep_scan",
                        "name": "Semgrep scan",
                        "status": "skipped",
                        "execution_state": exec_state,
                        "outcome": outcome,
                        "class": "SKIP",
                        "severity": "ignore",
                        "policy_conclusion": "satisfied",
                        "confidence_impact": "complete",
                        "merge_impact": "approve",
                        "blocking": False,
                        "duration_secs": 0.0,
                        "cached": None,
                        "reason": reason,
                        "evidence": reason,
                        "log": None,
                    },
                ]
                gate["checks_summary"] = {
                    "executed": 0,
                    "passed": 0,
                    "failed": 0,
                    "warned": 0,
                    "skipped": 1,
                    "total": 1,
                }
                gate["decision"].update(
                    {
                        "verdict": "PASS",
                        "allow_merge": True,
                        "analysis_status": "complete",
                        "merge_recommendation": "approve",
                        "policy_allow_merge": True,
                        "enforcement_disposition": "clean",
                        "quality_status": "passed",
                        "quality_pass": True,
                    }
                )
                self.assertEqual(self.issues(gate), [])

                # Adding a degraded/incomplete skip still rejects quality_status=passed.
                degraded = copy.deepcopy(gate)
                degraded["checks"].append(
                    {
                        "id": "cargo",
                        "name": "Cargo check",
                        "status": "skipped",
                        "execution_state": "skipped",
                        "outcome": "skipped",
                        "class": "SKIP",
                        "severity": "warn",
                        "policy_conclusion": "advisory",
                        "confidence_impact": "degraded",
                        "merge_impact": "review_required",
                        "blocking": False,
                        "duration_secs": 0.0,
                        "cached": None,
                        "reason": "fast remote-only preset",
                        "evidence": "fast remote-only preset",
                        "log": None,
                    }
                )
                degraded["checks_summary"]["skipped"] = 2
                degraded["checks_summary"]["total"] = 2
                degraded["decision"].update(
                    {
                        "verdict": "CONDITIONAL",
                        "allow_merge": False,
                        "analysis_status": "degraded",
                        "merge_recommendation": "review_required",
                        "enforcement_disposition": "review_required",
                    }
                )
                issues = self.issues(degraded)
                self.assertTrue(
                    any("zero checks executed" in issue for issue in issues),
                    issues,
                )


if __name__ == "__main__":
    unittest.main()
