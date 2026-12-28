//! Root-cause extraction from failed check outputs (per-tool parsers).

use super::*;

// ── Root-cause extraction ──────────────────────────────────────────

pub(crate) struct RootCause {
    pub(crate) cause: String,
    pub(crate) evidence: String,
    pub(crate) hint: String,
}

pub(crate) fn extract_root_cause(check: &CheckResult) -> Option<RootCause> {
    let output = &check.output;
    let name_lower = check.name.to_lowercase();

    // A check stopped at its time limit produced no result at all. Say that,
    // with the limit and the command, before any parser reads the (absent)
    // output as a failure of its own kind.
    if let Some(secs) = crate::checks::timed_out_limit_secs(check) {
        return Some(RootCause {
            cause: format!("Timed out after {secs}s, no result"),
            evidence: check
                .provenance
                .as_ref()
                .map(|prov| format!("Limit: {secs}s; command: {}", prov.command))
                .unwrap_or_else(|| format!("Limit: {secs}s")),
            hint: "The command was stopped at its time limit, so this check has no result: it is neither a pass nor a quality finding. Re-run with more time, or find what makes it slow".into(),
        });
    }

    if name_lower.contains("cargo test")
        && let Some(root_cause) = extract_cargo_test_root_cause(output)
    {
        return Some(root_cause);
    }

    // Pytest progress and parameterized test names can contain words such as
    // "failed", "error", or "timed out" even when that test passed. Its
    // structured diagnostics must take precedence over generic signatures.
    if name_lower.contains("pytest") {
        return extract_pytest_root_cause(check);
    }

    // Timeout detection (universal)
    if let Some(ref prov) = check.provenance
        && (prov.exit_code == Some(-1)
            || output.contains("killed (>")
            || output.contains("timed out"))
    {
        return Some(RootCause {
            cause: "Process timed out".into(),
            evidence: format!("Exit code: {:?}", prov.exit_code),
            hint: "Consider increasing timeout or investigating infinite loops".into(),
        });
    }

    // Hard-fail signature detection (universal)
    if let Some(ref prov) = check.provenance
        && !prov.hard_fail_signatures.is_empty()
    {
        return Some(RootCause {
            cause: format!("Hard failure detected: {}", prov.hard_fail_signatures[0]),
            evidence: prov.hard_fail_signatures.join(", "),
            hint: "This indicates a crash or unhandled exception, not a normal check failure"
                .into(),
        });
    }

    // Cargo check / Clippy: parse error[EXXXX] + --> file:line
    if name_lower.contains("cargo")
        && !name_lower.contains("test")
        && !name_lower.contains("audit")
        && !name_lower.contains("geiger")
        || name_lower.contains("clippy")
    {
        return extract_rust_compiler_root_cause(output);
    }

    // Cargo audit: parse vulnerability info
    if name_lower.contains("audit") {
        return extract_cargo_audit_root_cause(output);
    }

    // Cargo geiger: typically timeout
    if name_lower.contains("geiger") {
        return Some(RootCause {
            cause: "Cargo geiger analysis issue".into(),
            evidence: output
                .lines()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("(empty output)")
                .to_string(),
            hint: "Geiger scans can be slow on large dependency trees".into(),
        });
    }

    // TypeScript: parse TS\d{4}
    if name_lower.contains("typescript") || name_lower == "tsc" {
        return extract_typescript_root_cause(output);
    }

    // ESLint: parse "X problems"
    if name_lower.contains("eslint") {
        return extract_eslint_root_cause(output);
    }

    // Stylelint
    if name_lower.contains("stylelint") {
        let violation_count = output
            .lines()
            .filter(|l| l.contains("✖") || l.contains("error") || l.contains("warning"))
            .count();
        return Some(RootCause {
            cause: format!("{} style violation(s)", violation_count),
            evidence: output
                .lines()
                .find(|l| l.contains("✖") || l.contains("error"))
                .unwrap_or("")
                .to_string(),
            hint: "Run stylelint --fix to auto-fix what's possible".into(),
        });
    }

    // Vitest / tests (JS)
    if name_lower.contains("vitest")
        || (name_lower.contains("test")
            && !name_lower.contains("cargo")
            && !name_lower.contains("pytest"))
    {
        return extract_vitest_root_cause(output);
    }

    // Rustfmt
    if name_lower.contains("rustfmt") || name_lower.contains("fmt") {
        let diff_files: Vec<&str> = output
            .lines()
            .filter(|l| l.starts_with("Diff in ") || l.starts_with("--- ") || l.contains(".rs"))
            .take(3)
            .collect();
        return Some(RootCause {
            cause: "Formatting differences detected".into(),
            evidence: if diff_files.is_empty() {
                output
                    .lines()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or("")
                    .to_string()
            } else {
                diff_files.join("; ")
            },
            hint: "Run cargo fmt to auto-fix".into(),
        });
    }

    // Ruff (Python)
    if name_lower.contains("ruff") {
        let error_count = output
            .lines()
            .filter(|l| l.contains(" error") || l.contains(" E"))
            .count();
        let first_error = output
            .lines()
            .find(|l| l.contains(":") && (l.contains(" E") || l.contains(" error")));
        return Some(RootCause {
            cause: format!("{} linting issue(s)", error_count.max(1)),
            evidence: first_error.unwrap_or("").to_string(),
            hint: "Run ruff check --fix to auto-fix what's possible".into(),
        });
    }

    // Mypy (Python)
    if name_lower.contains("mypy") {
        // Missing tool: the failure is "could not launch mypy", not type errors.
        // Use the raw-output detector (narrow), not the runner-string one, so a
        // real type error mentioning "no such file or directory" is not mislabelled.
        if crate::checks::tool_spawn_failure_in_output(output) {
            let evidence = output
                .lines()
                .find(|l| {
                    let lower = l.to_ascii_lowercase();
                    lower.contains("failed to spawn") || lower.contains("no such file or directory")
                })
                .or_else(|| output.lines().find(|l| !l.trim().is_empty()))
                .unwrap_or("")
                .to_string();
            return Some(RootCause {
                cause: "mypy not installed / could not be launched".into(),
                evidence,
                hint: "Install mypy (e.g. `uv add --dev mypy` or `pip install mypy`) or scope it out of this run".into(),
            });
        }
        let error_line = output.lines().find(|l| l.contains(": error:"));
        let summary = output.lines().find(|l| l.starts_with("Found "));
        return Some(RootCause {
            cause: summary.unwrap_or("Type checking errors").to_string(),
            evidence: error_line.unwrap_or("").to_string(),
            hint: "Fix type annotations or add type: ignore comments".into(),
        });
    }

    // Fallback: first non-empty line
    let first_line = output
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("No output");
    Some(RootCause {
        cause: "Check failed".into(),
        evidence: first_line.to_string(),
        hint: format!(
            "See full log: 20_quality/{}.log",
            check_id_from_name(&check.name)
        ),
    })
}

pub(crate) fn extract_rust_compiler_root_cause(output: &str) -> Option<RootCause> {
    // Find first error[EXXXX]: message
    let error_line = output
        .lines()
        .find(|l| l.contains("error[E") || (l.starts_with("error") && l.contains("aborting")));
    // Find first --> file:line:col
    let location = output.lines().find(|l| l.trim_start().starts_with("-->"));

    let cause = error_line.unwrap_or("Compilation error");
    let evidence = location.map(|l| l.trim().to_string()).unwrap_or_default();

    Some(RootCause {
        cause: cause.to_string(),
        evidence,
        hint: "Fix the compilation error(s) listed above".into(),
    })
}

pub(crate) fn extract_cargo_test_root_cause(output: &str) -> Option<RootCause> {
    let failures = parsers::cargo_test::parse_cargo_test_failures(output);
    let failed_tests: Vec<&str> = failures
        .tests
        .iter()
        .map(|test| test.name.as_str())
        .collect();

    // The summaries of this run's own binaries, as the parser read them: a
    // `test result:` replayed in a test's captured output belongs to a nested
    // run and must not stand for this one. The first failing summary wins,
    // the last summary is the fallback.
    let summaries = if failures.summary_lines.is_empty() {
        &failures.unattributed_summary_lines
    } else {
        &failures.summary_lines
    };
    let failed_summary = summaries
        .iter()
        .find(|line| line.contains("FAILED"))
        .map(String::as_str);
    let last_summary = summaries.last().map(String::as_str);

    if failures.count == 0 {
        let error_line = output.lines().find(|line| {
            let trimmed = line.trim();
            trimmed.starts_with("error:")
                || trimmed.starts_with("error[")
                || trimmed.contains(": error:")
        });

        return error_line.map(|line| RootCause {
            cause: "cargo test failed before named test failures were reported".to_string(),
            evidence: line.trim().to_string(),
            hint: failed_summary
                .or(last_summary)
                .unwrap_or("Inspect cargo_test.log for compiler or doctest output")
                .to_string(),
        });
    }

    let at_least = if failures.is_lower_bound() {
        "at least "
    } else {
        ""
    };
    let cause = if failures.count == 1 && failed_tests.len() == 1 {
        format!("{at_least}1 test failed: {}", failed_tests[0])
    } else if failures.count == 1 {
        format!("{at_least}1 test failed")
    } else {
        format!("{at_least}{} tests failed", failures.count)
    };

    // Each test binary prints its own summary; quoting only the first one
    // under a multi-binary failure read as the whole run's total.
    let hint = if failures.failed_binaries > 1 {
        format!(
            "{} test binaries reported failures; each binary's `test result:` line is in cargo_test.log",
            failures.failed_binaries
        )
    } else {
        failed_summary
            .or(last_summary)
            .unwrap_or("Run cargo test to reproduce")
            .to_string()
    };
    let plural = |n: usize, one: &'static str, many: &'static str| if n == 1 { one } else { many };
    let mut hint = hint;
    if failures.unfinished_binaries > 0 {
        hint.push_str(&format!(
            "; {} test binar{} stopped before printing {} result, so {} failures may be uncounted",
            failures.unfinished_binaries,
            plural(failures.unfinished_binaries, "y", "ies"),
            plural(failures.unfinished_binaries, "its", "their"),
            plural(failures.unfinished_binaries, "its", "their"),
        ));
    }
    if failures.unaccounted_failed_targets > 0 {
        hint.push_str(&format!(
            "; cargo reported {} more failed test target{} that printed no test list (custom harness, or stopped before its tests ran), so {} failures are not counted",
            failures.unaccounted_failed_targets,
            plural(failures.unaccounted_failed_targets, "", "s"),
            plural(failures.unaccounted_failed_targets, "its", "their"),
        ));
    }

    let unnamed = failures.count.saturating_sub(failed_tests.len());
    let mut evidence = if failed_tests.len() <= 3 {
        failed_tests.join(", ")
    } else {
        format!(
            "{}, ... and {} more",
            failed_tests[..3].join(", "),
            failed_tests.len() - 3
        )
    };
    if unnamed > 0 {
        if !evidence.is_empty() {
            evidence.push_str("; ");
        }
        evidence.push_str(&format!(
            "{unnamed} failed test{} not named in the log",
            if unnamed == 1 { "" } else { "s" }
        ));
    }

    Some(RootCause {
        cause,
        evidence,
        hint,
    })
}

pub(crate) fn extract_cargo_audit_root_cause(output: &str) -> Option<RootCause> {
    let findings = parse_cargo_audit_findings(output);
    if !findings.is_empty() {
        return Some(RootCause {
            cause: cargo_audit_summary_cause(&findings),
            evidence: cargo_audit_advisory_ids(&findings, 3),
            hint: "Update the affected crates and refresh `Cargo.lock` (for example with `cargo update -p <crate>` or a dependency bump)".into(),
        });
    }

    if let Some(infra) = classify_cargo_audit_infra_failure(output) {
        let evidence = cargo_audit_diagnostic_line(output);
        return Some(match infra {
            CargoAuditInfraKind::AdvisoryDatabaseUnavailable => RootCause {
                cause: "Cargo audit scanner unavailable: failed to fetch or load the RustSec advisory database (audit result unknown)".into(),
                evidence,
                hint: "Verify network connectivity or local RustSec advisory-db availability and inspect `20_quality/cargo_audit.log`; retry once the scanner database is reachable.".into(),
            },
            CargoAuditInfraKind::UnreadableReport => RootCause {
                cause: "Cargo audit did not produce a readable advisory report (audit result unknown)".into(),
                evidence,
                hint: "Inspect `20_quality/cargo_audit.log` and verify cargo-audit, `Cargo.lock`, and advisory database availability.".into(),
            },
        });
    }

    let vuln_line = cargo_audit_plain_text_vulnerability_line(output);
    let advisory = output.lines().find(|l| l.contains("RUSTSEC-"));

    Some(RootCause {
        cause: vuln_line
            .or(advisory)
            .unwrap_or("Security vulnerabilities found")
            .trim()
            .to_string(),
        evidence: advisory.unwrap_or("").trim().to_string(),
        hint: "Run cargo audit fix or update affected dependencies".into(),
    })
}

pub(crate) fn extract_typescript_root_cause(output: &str) -> Option<RootCause> {
    // Find TS error: file(line,col): error TSXXXX: message
    let ts_error = output
        .lines()
        .find(|l| l.contains("error TS") || l.contains(": error TS"));
    let error_count = output.lines().filter(|l| l.contains("error TS")).count();

    Some(RootCause {
        cause: format!("{} TypeScript error(s)", error_count.max(1)),
        evidence: ts_error.unwrap_or("").to_string(),
        hint: "Fix type errors or update tsconfig.json".into(),
    })
}

pub(crate) fn extract_eslint_root_cause(output: &str) -> Option<RootCause> {
    // Look for "X problems (Y errors, Z warnings)"
    let problems_line = output.lines().find(|l| l.contains(" problem"));
    let first_error = output
        .lines()
        .find(|l| l.contains("error") && l.contains(":") && !l.contains("problem"));

    Some(RootCause {
        cause: problems_line.unwrap_or("ESLint errors").to_string(),
        evidence: first_error.unwrap_or("").to_string(),
        hint: "Run eslint --fix to auto-fix what's possible".into(),
    })
}

pub(crate) fn extract_vitest_root_cause(output: &str) -> Option<RootCause> {
    let mut failed_tests = Vec::new();

    for line in output.lines() {
        let trimmed = line.trim();
        // Vitest uses FAIL or × for failed tests
        if trimmed.starts_with("FAIL") || trimmed.starts_with("×") || trimmed.contains("✗") {
            failed_tests.push(trimmed.to_string());
        }
    }

    let summary = output
        .lines()
        .find(|l| l.contains("Tests") && (l.contains("failed") || l.contains("passed")));

    let cause = if !failed_tests.is_empty() {
        format!("{} test(s) failed", failed_tests.len())
    } else {
        "Test suite failed".into()
    };

    Some(RootCause {
        cause,
        evidence: if failed_tests.len() <= 3 {
            failed_tests.join("; ")
        } else {
            format!(
                "{}, ... and {} more",
                failed_tests[..3].join("; "),
                failed_tests.len() - 3
            )
        },
        hint: summary.unwrap_or("Run test suite to reproduce").to_string(),
    })
}

pub(crate) fn extract_pytest_root_cause(check: &CheckResult) -> Option<RootCause> {
    use regex::Regex;
    use std::sync::LazyLock;

    if !matches!(check.status, CheckStatus::Failed | CheckStatus::Error) {
        return None;
    }

    static RUNNER_TIMEOUT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:pytest|uv) timed out after [0-9]+s$").expect("pytest runner timeout regex")
    });
    if check.status == CheckStatus::Error && RUNNER_TIMEOUT.is_match(check.output.trim()) {
        return Some(RootCause {
            cause: "Process timed out".into(),
            evidence: check.output.trim().to_string(),
            hint: "Inspect the timeout budget and full Pytest log.".into(),
        });
    }

    if check.provenance.as_ref().and_then(|p| p.exit_code) == Some(-1) {
        return Some(RootCause {
            cause: "Process timed out".into(),
            evidence: "PrView recorded a runner timeout (exit code -1).".into(),
            hint: "Inspect the timeout budget and full Pytest log.".into(),
        });
    }

    static FAILURE_COUNT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?:^|,\s*)[1-9][0-9]* (?:failed|errors?)\b")
            .expect("pytest failure summary regex")
    });
    let output = &check.output;
    let excerpt = findings::pytest_failure_excerpt(output);
    let summary = output
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| {
            line.starts_with('=')
                && line.ends_with('=')
                && FAILURE_COUNT.is_match(line.trim_matches('=').trim())
        })
        .map(|line| line.trim_matches('=').trim());

    if excerpt.is_none() && summary.is_none() {
        let runner_errors: Vec<_> = output
            .lines()
            .map(str::trim)
            .filter(|line| line.starts_with("ERROR:"))
            .take(3)
            .collect();
        let no_tests = check.provenance.as_ref().and_then(|p| p.exit_code) == Some(5)
            && output
                .lines()
                .map(str::trim)
                .any(|line| line.trim_matches('=').trim().starts_with("no tests ran"));
        if !runner_errors.is_empty() || no_tests {
            return Some(RootCause {
                cause: if no_tests && runner_errors.is_empty() {
                    "Pytest collected no tests".into()
                } else {
                    "Pytest reported a runner error".into()
                },
                evidence: if runner_errors.is_empty() {
                    "No tests ran; Pytest exited with code 5.".into()
                } else {
                    runner_errors.join("\n")
                },
                hint: "Inspect test discovery, command arguments and Pytest configuration.".into(),
            });
        }
        let exit = check
            .provenance
            .as_ref()
            .and_then(|provenance| provenance.exit_code)
            .map(|code| format!(" (exit code {code})"))
            .unwrap_or_default();
        return Some(RootCause {
            cause: format!(
                "Pytest did not complete successfully{exit}. No failed-test diagnostic was captured; the cause is unknown."
            ),
            evidence: String::new(),
            hint: "Inspect the full Pytest log and runner details to determine why the process stopped. The exit code alone does not establish the cause."
                .into(),
        });
    }

    Some(RootCause {
        cause: summary
            .unwrap_or("Pytest reported test failure or error diagnostics")
            .to_string(),
        evidence: excerpt.unwrap_or_default(),
        hint: "Inspect the captured test diagnostics and their inputs in the full Pytest log before choosing a fix."
            .into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn interrupted_pytest() -> CheckResult {
        CheckResult {
            name: "Pytest".to_string(),
            status: crate::checks::CheckStatus::Failed,
            duration: std::time::Duration::from_secs(111),
            output: "===== test session starts =====\n\
                rootdir: /tmp/project\n\
                collecting ... collected 3293 items\n\
                tests/test_parser.py::test_failed_setup_is_reported PASSED [ 25%]\n\
                tests/test_parser.py::test_error[2026-02-30T00:00:00Z] PASSED [ 25%]\n\
                tests/test_parser.py::test_next_case "
                .to_string(),
            cached: false,
            provenance: Some(crate::checks::CheckProvenance {
                command: "uv run pytest -v".to_string(),
                tool_version: None,
                cwd: "/tmp/project".to_string(),
                target_sha: None,
                tree_state: None,
                exit_code: Some(137),
                started_at: String::new(),
                finished_at: String::new(),
                hard_fail_signatures: vec![],
                cache_key: None,
                executed_scope: None,
            }),
        }
    }

    #[test]
    fn pytest_runner_timeout_without_exit_code_is_explicit() {
        for launcher in ["pytest", "uv"] {
            let mut check = interrupted_pytest();
            check.status = CheckStatus::Error;
            check.provenance.as_mut().unwrap().exit_code = None;
            check.output = format!("{launcher} timed out after 600s");
            assert_eq!(
                extract_root_cause(&check).unwrap().cause,
                "Process timed out"
            );
            assert_eq!(findings::check_failure_excerpt(&check), check.output);
            check.output = format!("tests/test_x.py::test_{launcher} timed out after 600s PASSED");
            assert_ne!(
                extract_root_cause(&check).unwrap().cause,
                "Process timed out"
            );
        }
    }

    #[test]
    fn pytest_recorded_timeout_precedes_progress_text() {
        let mut check = interrupted_pytest();
        check.provenance.as_mut().unwrap().exit_code = Some(-1);
        let diagnostic = extract_root_cause(&check).unwrap();
        assert_eq!(diagnostic.cause, "Process timed out");
        assert!(findings::check_failure_excerpt(&check).contains("runner timeout"));
        check.provenance.as_mut().unwrap().exit_code = Some(137);
        check
            .output
            .push_str("\ntests/test_x.py::test_timed_out PASSED");
        assert!(
            extract_root_cause(&check)
                .unwrap()
                .cause
                .contains("unknown")
        );
    }

    #[test]
    fn pytest_retains_explicit_runner_diagnostics_without_inventing_test_failures() {
        for (code, output, expected) in [
            (5, "===== no tests ran in 0.01s =====", "No tests ran"),
            (
                4,
                "ERROR: usage: pytest [options]\nERROR: unrecognized arguments: --bad",
                "unrecognized arguments",
            ),
        ] {
            let mut check = interrupted_pytest();
            check.output = output.into();
            check.provenance.as_mut().unwrap().exit_code = Some(code);
            let diagnostic = extract_root_cause(&check).unwrap();
            assert!(!diagnostic.cause.contains("unknown"));
            assert!(diagnostic.evidence.contains(expected));
            assert!(findings::check_failure_excerpt(&check).contains(expected));
            assert!(findings::parse_pytest_failures(output).is_empty());
        }
        let mut check = interrupted_pytest();
        check.provenance.as_mut().unwrap().exit_code = Some(5);
        assert!(
            extract_root_cause(&check)
                .unwrap()
                .cause
                .contains("unknown")
        );
    }

    #[test]
    fn pytest_interrupted_process_does_not_invent_a_failed_test() {
        let check = interrupted_pytest();
        let diagnostic = extract_root_cause(&check).expect("process diagnostic");
        assert!(diagnostic.cause.contains("exit code 137"));
        assert!(
            diagnostic
                .cause
                .contains("No failed-test diagnostic was captured")
        );
        assert!(diagnostic.cause.contains("cause is unknown"));
        assert!(diagnostic.evidence.is_empty());
        assert!(!diagnostic.hint.contains("reported test failure"));
        assert!(!diagnostic.cause.contains("SIGKILL"));
        assert!(!diagnostic.cause.contains("memory"));
        assert_eq!(findings::check_failure_excerpt(&check), diagnostic.cause);
    }

    #[test]
    fn pytest_failure_summary_uses_diagnostics_and_plain_exit_code() {
        let tmp = tempfile::tempdir().expect("summary directory");
        crate::artifacts::generate_failures_summary(tmp.path(), &[interrupted_pytest()])
            .expect("failure summary");
        let summary = std::fs::read_to_string(tmp.path().join("FAILURES_SUMMARY.md")).unwrap();
        assert!(summary.contains("**Status:** failed"));
        assert!(summary.contains("**Exit code:** 137\n"));
        assert!(summary.contains("### Failure details"));
        assert!(summary.contains("cause is unknown"));
        for misleading in [
            "Some(137)",
            "Root Cause",
            "PASSED",
            "test_failed_setup_is_reported",
            "test_error[",
            "test session starts",
            "rootdir:",
            "reported test failure and its inputs",
        ] {
            assert!(
                !summary.contains(misleading),
                "unexpected {misleading}: {summary}"
            );
        }
    }

    #[test]
    fn pytest_dispatch_reports_python_evidence_and_final_summary() {
        let check = CheckResult {
            name: "Pytest".to_string(),
            status: crate::checks::CheckStatus::Failed,
            duration: std::time::Duration::ZERO,
            output: "===== test session starts =====\n\
                tests/test_parser.py::test_failed_input_is_handled PASSED\n\
                tests/test_parser.py::test_roundtrip FAILED\n\
                ===== FAILURES =====\n\
                _____ test_roundtrip _____\n\
                E   AssertionError: unexpected message\n\
                tests/test_parser.py:42: AssertionError\n\
                ===== short test summary info =====\n\
                FAILED tests/test_parser.py::test_roundtrip\n\
                ===== 1 failed, 12 passed in 0.10s ====="
                .to_string(),
            cached: false,
            provenance: None,
        };
        let diagnostic = extract_root_cause(&check).expect("diagnostic");
        assert_eq!(diagnostic.cause, "1 failed, 12 passed in 0.10s");
        assert!(
            diagnostic
                .evidence
                .contains("AssertionError: unexpected message")
        );
        assert!(diagnostic.evidence.contains("tests/test_parser.py:42"));
        assert!(!diagnostic.evidence.contains("test session starts"));
        assert!(!diagnostic.hint.contains("cargo"));
        assert!(!diagnostic.hint.contains("Run test suite"));
        let tmp = tempfile::tempdir().expect("summary directory");
        crate::artifacts::generate_failures_summary(tmp.path(), &[check]).expect("failure summary");
        let summary = std::fs::read_to_string(tmp.path().join("FAILURES_SUMMARY.md")).unwrap();
        assert!(summary.contains("tests/test_parser.py:42"));
        assert!(summary.contains("AssertionError: unexpected message"));
        assert!(!summary.contains("PASSED"));
        assert!(!summary.contains("test session starts"));
    }

    /// A test whose captured output replays a failing nested run: the hint
    /// quotes the outer binary's summary, not the first `FAILED` line.
    #[test]
    fn cargo_test_hint_skips_a_summary_replayed_in_captured_output() {
        let output = "\
running 1 test
test runs_fixture ... FAILED

failures:

---- runs_fixture stdout ----
running 2 tests
test runs_fixture ... FAILED
test fine ... ok

failures:
    runs_fixture

test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
thread 'runs_fixture' panicked at tests/fixture.rs:9:5:
fixture run failed

failures:
    runs_fixture

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.20s
";
        let root = extract_cargo_test_root_cause(output).expect("a named failure");
        assert_eq!(root.cause, "1 test failed: runs_fixture");
        assert_eq!(
            root.hint,
            "test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.20s"
        );
    }

    #[test]
    fn cargo_test_hint_does_not_quote_a_child_summary_when_the_outer_log_is_cut() {
        let output = "\
running 1 test
test runs_fixture ... FAILED

failures:

---- runs_fixture stdout ----
running 2 tests
test inner ... FAILED
test fine ... ok

failures:
    inner

test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
";
        let matching_totals = output
            .replace("running 2 tests", "running 1 test")
            .replace("test fine ... ok\n", "")
            .replace("1 passed; 1 failed", "0 passed; 1 failed");
        for output in [
            output.to_string(),
            format!("{output}\nfailures:\n    runs_fixture\n"),
            matching_totals,
        ] {
            let root = extract_cargo_test_root_cause(&output).expect("a named failure");
            assert_eq!(root.cause, "at least 1 test failed: runs_fixture");
            assert!(
                root.hint.starts_with("Run cargo test to reproduce"),
                "{}",
                root.hint
            );
            assert!(
                root.hint.contains("stopped before printing its result"),
                "{}",
                root.hint
            );
        }
    }

    /// `--nocapture` output the parser cannot attribute leaves the count a
    /// floor; the hint still quotes the log's own failing summary.
    #[test]
    fn cargo_test_hint_quotes_the_summary_of_an_unattributed_run() {
        let output = r##"
running 2 tests
test a ... hello from a
FAILED
test b ... FAILED

failures:

failures:
    a
    b

test result: FAILED. 0 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s

thread 'a' panicked at src/lib.rs:3:5:
a broke
thread 'b' panicked at src/lib.rs:8:5:
b broke
error: test failed, to rerun pass `--lib`
"##;
        let root = extract_cargo_test_root_cause(output).expect("a named failure");
        assert!(root.cause.starts_with("at least"), "{}", root.cause);
        assert!(
            root.hint
                .starts_with("test result: FAILED. 0 passed; 2 failed; 0 ignored"),
            "{}",
            root.hint
        );
    }

    #[test]
    fn cargo_audit_db_fetch_failure_reports_scanner_unavailability_without_vuln_copy() {
        let output = "\nerror: couldn't fetch advisory database: git operation failed: An IO error occurred when talking to the server\n\
Caused by:\n  -> An IO error occurred when talking to the server\n  -> error sending request for url (https://127.0.0.1:1/nonexistent.git/info/refs?service=git-upload-pack)\n";
        let check = CheckResult {
            name: "Cargo audit".to_string(),
            status: CheckStatus::Failed,
            duration: std::time::Duration::from_secs(1),
            output: output.to_string(),
            cached: false,
            provenance: None,
        };

        let rc = extract_root_cause(&check).expect("root cause for cargo audit infra failure");
        assert!(
            rc.cause.contains("unavailable") && rc.cause.contains("unknown"),
            "expected unavailable/unknown cause, got: {}",
            rc.cause
        );
        assert!(
            rc.evidence.contains("couldn't fetch advisory database"),
            "expected DB fetch error evidence, got: {}",
            rc.evidence
        );
        assert!(!rc.cause.contains("Security vulnerabilities found"));
        assert!(!rc.hint.contains("cargo audit fix"));
        assert!(!rc.hint.contains("update affected dependencies"));
    }

    #[test]
    fn cargo_audit_json_error_and_unreadable_output_never_claim_vulnerabilities() {
        for output in [
            r#"{"error":"database unavailable"}"#,
            "error: error loading advisory database: I/O operation failed: No such file or directory",
            r#"{"vulnerabilities":{"found":false,"count":0,"list":[]}}"#,
            "cargo audit failed before producing JSON",
            "",
        ] {
            let check = CheckResult {
                name: "Cargo audit".to_string(),
                status: CheckStatus::Failed,
                duration: std::time::Duration::from_secs(1),
                output: output.to_string(),
                cached: false,
                provenance: None,
            };
            let rc = extract_root_cause(&check).expect("root cause");
            assert!(
                rc.cause.contains("unknown") || rc.cause.contains("unavailable"),
                "expected unknown/unavailable cause for {output:?}, got: {}",
                rc.cause
            );
            assert!(!rc.cause.contains("Security vulnerabilities found"));
            assert!(!rc.hint.contains("cargo audit fix"));
        }
    }

    #[test]
    fn cargo_audit_real_vulnerabilities_still_report_advisories_and_remediation() {
        let output = r#"{
  "vulnerabilities": {
    "found": true,
    "count": 1,
    "list": [
      {
        "advisory": {
          "id": "RUSTSEC-2024-0001",
          "title": "Unsound transmute in example crate",
          "cvss": { "score": 9.8 }
        },
        "package": { "name": "example-crate", "version": "0.3.1" },
        "versions": { "patched": [">=0.3.2"] }
      }
    ]
  }
}"#;
        let check = CheckResult {
            name: "Cargo audit".to_string(),
            status: CheckStatus::Failed,
            duration: std::time::Duration::from_secs(1),
            output: output.to_string(),
            cached: false,
            provenance: None,
        };
        let rc = extract_root_cause(&check).expect("root cause");
        assert!(rc.cause.contains("1 security advisory"));
        assert!(rc.evidence.contains("RUSTSEC-2024-0001"));
        assert!(rc.hint.contains("cargo update"));
    }
}
