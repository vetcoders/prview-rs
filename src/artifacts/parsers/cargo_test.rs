use super::LintFinding;
use regex::Regex;
use serde::Serialize;
use std::collections::HashMap;
use std::sync::LazyLock;

/// `thread '<name>' panicked at <file>:<line>:<col>`, with the thread id that
/// newer toolchains print between the name and `panicked`
/// (`thread '<name>' (12345) panicked at …`).
static PANIC_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"thread '(.+?)'(?: \(\d+\))? panicked at (.+?):(\d+):(\d+)").unwrap()
});

/// libtest's per-binary summary: `test result: FAILED. 3 passed; 2 failed; …`.
static RESULT_FAILED_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^test result: \w+\..*?\b(\d+) failed\b").unwrap());

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct FailedTest {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub column: Option<u32>,
}

/// Every failed test of one `cargo test` run, across all of its test binaries.
///
/// `cargo test` runs one libtest binary per target (unit tests, each
/// integration test file, doc tests), and each prints its own `running N tests`
/// … `test result:` block. A failure is identified by its binary AND its name:
/// the same name failing in two binaries is two failures.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CargoTestFailures {
    /// One entry per failed test per binary, in output order.
    pub tests: Vec<FailedTest>,
    /// How many tests failed: per binary, the larger of the names found and the
    /// binary's own `N failed` summary, summed.
    pub count: usize,
    /// Test binaries that reported at least one failure.
    pub failed_binaries: usize,
    /// A binary started (`running N tests`) but its block has no `test result:`
    /// line — it crashed or the log was cut — so its failures may be uncounted.
    pub unfinished_binaries: usize,
}

impl CargoTestFailures {
    /// Whether every counted failure is also named in `tests`.
    pub fn all_named(&self) -> bool {
        self.tests.len() >= self.count
    }

    /// Whether the count is a floor rather than the total.
    pub fn is_lower_bound(&self) -> bool {
        self.unfinished_binaries > 0
    }
}

#[derive(Default)]
struct BinaryBlock {
    started: bool,
    finished: bool,
    names: Vec<String>,
    summary_failed: Option<usize>,
    panics: HashMap<String, (String, u32, u32)>,
}

/// `test <name> ... FAILED` → `<name>`, without libtest's ` - should panic`
/// decoration (the clean `failures:` list prints the bare name).
fn failed_progress_name(trimmed: &str) -> Option<&str> {
    let name = trimmed.strip_prefix("test ")?.strip_suffix(" ... FAILED")?;
    Some(name.strip_suffix(" - should panic").unwrap_or(name))
}

fn is_running_header(trimmed: &str) -> bool {
    trimmed
        .strip_prefix("running ")
        .and_then(|rest| {
            rest.strip_suffix(" tests")
                .or_else(|| rest.strip_suffix(" test"))
        })
        .is_some_and(|count| !count.is_empty() && count.bytes().all(|b| b.is_ascii_digit()))
}

/// Parse the failures of every test binary in `output`.
///
/// A binary's failures are taken from its `test <name> ... FAILED` progress
/// lines and its clean `failures:` list, so a log cut before the list still
/// names what it reported; its `N failed` summary keeps the count honest when
/// a name could not be read.
pub fn parse_cargo_test_failures(output: &str) -> CargoTestFailures {
    let mut blocks: Vec<BinaryBlock> = vec![BinaryBlock::default()];
    // Panic locations by test name across the whole output. Captured panics sit
    // inside their binary's block, but a panic printed to stderr (uncaptured
    // output, older toolchains) lands outside it — stderr follows all of
    // stdout in the combined log. A block's own location wins; this is the
    // fallback.
    let mut all_panics: HashMap<String, (String, u32, u32)> = HashMap::new();
    let lines: Vec<&str> = output.lines().collect();
    let mut idx = 0;
    // Inside the `---- <name> stdout ----` sections a test's captured output is
    // replayed verbatim; a test that itself runs `cargo test` prints `running`,
    // `... FAILED` and `test result:` lines there that belong to no binary of
    // this run. Only panic locations and the clean list are read in that span.
    let mut in_captured_output = false;
    while idx < lines.len() {
        let line = lines[idx];
        let trimmed = line.trim();
        idx += 1;

        if in_captured_output && trimmed != "failures:" {
            if let Some(caps) = PANIC_RE.captures(line) {
                let block = blocks.last_mut().expect("at least one block");
                all_panics.insert(
                    caps[1].to_string(),
                    (
                        caps[2].to_string(),
                        caps[3].parse().unwrap_or_default(),
                        caps[4].parse().unwrap_or_default(),
                    ),
                );
                block.panics.insert(
                    caps[1].to_string(),
                    (
                        caps[2].to_string(),
                        caps[3].parse().unwrap_or_default(),
                        caps[4].parse().unwrap_or_default(),
                    ),
                );
            }
            continue;
        }

        if is_running_header(trimmed) {
            blocks.push(BinaryBlock {
                started: true,
                ..BinaryBlock::default()
            });
            continue;
        }
        let block = blocks.last_mut().expect("at least one block");

        if let Some(caps) = PANIC_RE.captures(line) {
            all_panics.insert(
                caps[1].to_string(),
                (
                    caps[2].to_string(),
                    caps[3].parse().unwrap_or_default(),
                    caps[4].parse().unwrap_or_default(),
                ),
            );
            block.panics.insert(
                caps[1].to_string(),
                (
                    caps[2].to_string(),
                    caps[3].parse().unwrap_or_default(),
                    caps[4].parse().unwrap_or_default(),
                ),
            );
            continue;
        }
        if let Some(name) = failed_progress_name(trimmed) {
            if !block.names.iter().any(|known| known == name) {
                block.names.push(name.to_string());
            }
            continue;
        }
        if trimmed.starts_with("test result:") {
            // A test that runs a nested, uncaptured libtest prints a whole
            // `running …` / `test result:` pair inside its own binary's block.
            // A result line closes the innermost block still open, so the
            // outer binary's own result is not credited to the nested one.
            let summary_failed = RESULT_FAILED_RE
                .captures(trimmed)
                .and_then(|caps| caps[1].parse().ok());
            let open = blocks.iter_mut().rev().find(|block| !block.finished);
            if let Some(open) = open {
                open.finished = true;
                if summary_failed.is_some() {
                    open.summary_failed = summary_failed;
                }
            }
            continue;
        }
        if trimmed == "failures:" {
            // The clean list is a `failures:` header followed by indented bare
            // names; the other `failures:` header opens `---- <name> stdout ----`
            // sections whose captured output must not be read as names.
            let mut probe = idx;
            while probe < lines.len() && lines[probe].trim().is_empty() {
                probe += 1;
            }
            let is_clean_list = lines.get(probe).is_some_and(|next| {
                next.starts_with("    ") && !next.trim_start().starts_with("----")
            });
            if !is_clean_list {
                in_captured_output = true;
                continue;
            }
            in_captured_output = false;
            idx = probe;
            while idx < lines.len() {
                let entry = lines[idx];
                if entry.trim().is_empty() || !entry.starts_with("    ") {
                    break;
                }
                let name = entry.trim();
                if !block.names.iter().any(|known| known == name) {
                    block.names.push(name.to_string());
                }
                idx += 1;
            }
        }
    }

    let mut failures = CargoTestFailures::default();
    for block in blocks {
        let failed = block.names.len().max(block.summary_failed.unwrap_or(0));
        if failed > 0 {
            failures.failed_binaries += 1;
        }
        if block.started && !block.finished {
            failures.unfinished_binaries += 1;
        }
        failures.count += failed;
        for name in block.names {
            let location = block.panics.get(&name).or_else(|| all_panics.get(&name));
            failures.tests.push(FailedTest {
                file: location.map(|(file, _, _)| file.clone()),
                line: location.map(|(_, line, _)| *line).filter(|line| *line > 0),
                column: location.map(|(_, _, column)| *column),
                name,
            });
        }
    }
    failures
}

pub fn parse_cargo_test_output(output: &str) -> Vec<LintFinding> {
    parse_cargo_test_failures(output)
        .tests
        .into_iter()
        .map(|test| LintFinding {
            file: test.file.unwrap_or_else(|| "(test)".to_string()),
            line: test.line.unwrap_or(0),
            column: test.column,
            level: "error",
            message: format!("test {} failed", test.name),
            rule_id: None,
            source: "cargo_test",
        })
        .collect()
}

pub fn extract_failed_test_names(output: &str) -> Vec<String> {
    extract_failed_tests_with_locations(output)
        .into_iter()
        .map(|test| test.name)
        .collect()
}

pub fn extract_failed_tests_with_locations(output: &str) -> Vec<FailedTest> {
    parse_cargo_test_failures(output).tests
}

#[cfg(test)]
mod tests {
    use super::{
        FailedTest, extract_failed_test_names, extract_failed_tests_with_locations,
        parse_cargo_test_failures, parse_cargo_test_output,
    };

    #[test]
    fn parses_single_failure_with_panic_location() {
        let output = "\
running 2 tests
test tests::good ... ok
thread 'tests::bad' panicked at src/lib.rs:42:5:
assertion failed
test tests::bad ... FAILED

failures:

---- tests::bad stdout ----

failures:
    tests::bad

test result: FAILED. 1 passed; 1 failed
";
        let findings = parse_cargo_test_output(output);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].file, "src/lib.rs");
        assert_eq!(findings[0].line, 42);
        assert_eq!(findings[0].column, Some(5));
    }

    #[test]
    fn parses_multiple_failures() {
        let output = "\
failures:

---- a stdout ----
---- b stdout ----

failures:
    a
    b

test result: FAILED.
";
        let findings = parse_cargo_test_output(output);
        assert_eq!(findings.len(), 2);
        assert!(findings.iter().all(|finding| finding.level == "error"));
    }

    #[test]
    fn returns_empty_for_all_pass() {
        let output = "running 5 tests\ntest a ... ok\ntest b ... ok\n\ntest result: ok. 5 passed\n";
        assert!(parse_cargo_test_output(output).is_empty());
    }

    #[test]
    fn parses_doctest_failure_without_panic_location() {
        let output = "\
running 1 test
test src/lib.rs - demo (line 12) ... FAILED

failures:

---- src/lib.rs - demo (line 12) stdout ----

failures:
    src/lib.rs - demo (line 12)

test result: FAILED. 0 passed; 1 failed
";
        let findings = parse_cargo_test_output(output);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].file, "(test)");
        assert!(findings[0].message.contains("src/lib.rs - demo (line 12)"));
    }

    #[test]
    fn extracts_failed_test_names() {
        let output = "\
failures:

---- a stdout ----
---- b stdout ----

failures:
    a
    b

test result: FAILED.
";

        assert_eq!(
            extract_failed_test_names(output),
            vec!["a".to_string(), "b".to_string()]
        );
    }

    #[test]
    fn extracts_failed_tests_with_locations() {
        let output = "\
thread 'tests::bad' panicked at src/lib.rs:42:5:
assertion failed
test tests::bad ... FAILED

failures:

---- tests::bad stdout ----

failures:
    tests::bad

test result: FAILED. 0 passed; 1 failed
";

        assert_eq!(
            extract_failed_tests_with_locations(output),
            vec![FailedTest {
                name: "tests::bad".to_string(),
                file: Some("src/lib.rs".to_string()),
                line: Some(42),
                column: Some(5),
            }]
        );
    }

    #[test]
    fn returns_empty_failed_test_names_for_pass_run() {
        let output = "running 5 tests\ntest a ... ok\ntest b ... ok\n\ntest result: ok. 5 passed\n";
        assert!(extract_failed_test_names(output).is_empty());
    }

    /// Three binaries as `cargo test` prints them on stdout: unit tests,
    /// an integration test file and doc tests. `shared::name` fails in two
    /// binaries; the `Running …` lines go to stderr, after all of this.
    const MULTI_BINARY: &str = "\
running 3 tests
test shared::name ... FAILED
test unit::bad ... FAILED
test unit::good ... ok

failures:

---- shared::name stdout ----

thread 'shared::name' (4242) panicked at src/lib.rs:10:5:
left != right

---- unit::bad stdout ----

thread 'unit::bad' (4243) panicked at src/lib.rs:20:9:
boom

failures:
    shared::name
    unit::bad

test result: FAILED. 1 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s


running 2 tests
test shared::name ... FAILED
test it::should_have_panicked - should panic ... FAILED

failures:

---- shared::name stdout ----

thread 'shared::name' (4250) panicked at tests/api.rs:3:5:
nope
---- it::should_have_panicked stdout ----
note: test did not panic as expected

failures:
    shared::name
    it::should_have_panicked

test result: FAILED. 0 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s


running 2 tests
test src/lib.rs - demo (line 7) ... FAILED
test src/lib.rs - other (line 30) ... ok

failures:

---- src/lib.rs - demo (line 7) stdout ----
Test executable failed (exit status: 101).

failures:
    src/lib.rs - demo (line 7)

test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.20s

";

    #[test]
    fn counts_and_names_failures_in_every_test_binary() {
        let failures = parse_cargo_test_failures(MULTI_BINARY);
        assert_eq!(failures.count, 5);
        assert_eq!(failures.failed_binaries, 3);
        assert!(failures.all_named());
        assert!(!failures.is_lower_bound());
        let names: Vec<&str> = failures.tests.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "shared::name",
                "unit::bad",
                "shared::name",
                "it::should_have_panicked",
                "src/lib.rs - demo (line 7)",
            ]
        );
        // Each duplicate keeps the location from its own binary, read through
        // the thread id newer toolchains print.
        assert_eq!(failures.tests[0].file.as_deref(), Some("src/lib.rs"));
        assert_eq!(failures.tests[0].line, Some(10));
        assert_eq!(failures.tests[2].file.as_deref(), Some("tests/api.rs"));
        assert_eq!(failures.tests[2].line, Some(3));
        assert_eq!(extract_failed_test_names(MULTI_BINARY).len(), 5);
        assert_eq!(parse_cargo_test_output(MULTI_BINARY).len(), 5);
    }

    #[test]
    fn a_cut_log_still_counts_what_it_reported() {
        // Second binary cut before its failure list and result line.
        let cut = format!(
            "{}running 4 tests\ntest late::one ... FAILED\ntest late::two ... ok\ntest late::three ... FAILED\n",
            MULTI_BINARY
        );
        let failures = parse_cargo_test_failures(&cut);
        assert_eq!(failures.count, 7);
        assert!(
            failures.is_lower_bound(),
            "an unfinished binary makes the count a floor"
        );
        assert_eq!(failures.unfinished_binaries, 1);
    }

    #[test]
    fn a_summary_count_beyond_the_names_found_is_kept() {
        let output = "\
running 3 tests
test a ... FAILED

test result: FAILED. 0 passed; 3 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
";
        let failures = parse_cargo_test_failures(output);
        assert_eq!(failures.count, 3);
        assert_eq!(failures.tests.len(), 1);
        assert!(!failures.all_named());
    }

    #[test]
    fn captured_output_of_a_nested_cargo_run_is_not_a_binary() {
        let output = "\
running 1 test
test runs_cargo ... FAILED

failures:

---- runs_cargo stdout ----
running 2 tests
test inner::x ... FAILED
test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
thread 'runs_cargo' panicked at tests/nested.rs:8:5:
inner run failed

failures:
    runs_cargo

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.50s
";
        let failures = parse_cargo_test_failures(output);
        assert_eq!(failures.count, 1);
        assert_eq!(failures.tests[0].name, "runs_cargo");
        assert_eq!(failures.tests[0].file.as_deref(), Some("tests/nested.rs"));
    }

    #[test]
    fn a_panic_printed_after_all_binaries_still_locates_its_test() {
        // stderr follows all of stdout in the combined log, so an uncaptured
        // panic sits outside its binary's block.
        let output = "\
running 1 test
test tests::fails ... FAILED

failures:
    tests::fails

test result: FAILED. 0 passed; 1 failed

thread 'tests::fails' panicked at src/changed.rs:7:3:
boom
";
        let failures = parse_cargo_test_failures(output);
        assert_eq!(failures.tests[0].file.as_deref(), Some("src/changed.rs"));
        assert_eq!(failures.tests[0].line, Some(7));
    }

    #[test]
    fn a_nested_uncaptured_run_does_not_leave_its_binary_unfinished() {
        let output = "\
running 1 test
test spawns_child ... \nrunning 1 test
test child_case ... ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s

ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.02s

running 1 test
test real::bad ... FAILED

failures:
    real::bad

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
";
        let failures = parse_cargo_test_failures(output);
        assert_eq!(failures.count, 1);
        assert_eq!(
            failures.unfinished_binaries, 0,
            "every binary printed its result"
        );
        assert!(!failures.is_lower_bound());
    }

    #[test]
    fn a_passing_multi_binary_run_has_no_failures() {
        let output = "running 2 tests\ntest a ... ok\ntest b ... ok\n\ntest result: ok. 2 passed; 0 failed\n\nrunning 1 test\ntest c ... ok\n\ntest result: ok. 1 passed; 0 failed\n";
        let failures = parse_cargo_test_failures(output);
        assert_eq!(failures.count, 0);
        assert_eq!(failures.failed_binaries, 0);
    }
}
