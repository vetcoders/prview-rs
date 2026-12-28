use super::LintFinding;
use regex::Regex;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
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

/// Cargo's own account of a failed test target, printed on stderr once per
/// target (`error: test failed, to rerun pass `--lib``, or `doctest failed`
/// for doc tests) and once as a total (`error: 3 targets failed:`).
static CARGO_TARGET_FAILED_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^error: (?:test|doctest) failed, to rerun pass `([^`]+)`").unwrap()
});
static CARGO_TARGETS_FAILED_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^error: (\d+) targets? failed:").unwrap());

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
    /// Failed targets cargo itself reported that no libtest block accounts
    /// for: a `harness = false` target, a binary killed before it printed
    /// `running N tests`, or one that crashed. Their failures cannot be counted.
    pub unaccounted_failed_targets: usize,
    /// The `test result:` lines of this run's own binaries, in output order;
    /// a result replayed inside a test's captured output is not one of them.
    pub summary_lines: Vec<String>,
    /// Result lines without enough progress to attribute them to a binary,
    /// seen outside any identified captured section or replayed run.
    pub(crate) unattributed_summary_lines: Vec<String>,
}

impl CargoTestFailures {
    /// Whether every counted failure is also named in `tests`.
    pub fn all_named(&self) -> bool {
        self.tests.len() >= self.count
    }

    /// Whether the count is a floor rather than the total.
    pub fn is_lower_bound(&self) -> bool {
        self.unfinished_binaries > 0 || self.unaccounted_failed_targets > 0
    }
}

#[derive(Default)]
struct BinaryBlock {
    started: bool,
    finished: bool,
    names: Vec<String>,
    /// Names from this block's own `test <name> ... FAILED` lines.
    progress_names: HashSet<String>,
    /// Non-failing tests are also potential owners of uncaptured panics.
    other_names: HashSet<String>,
    summary_failed: Option<usize>,
    /// `N` from this block's `running N tests` header.
    expected: Option<usize>,
    panics: HashMap<String, (String, u32, u32)>,
}

/// One replayed libtest run can itself print captured failure sections. A
/// name can also belong to a different failing test of the outer binary, so
/// a child can claim a section only while it is printing its own failures.
#[derive(Default)]
struct ReplayedRun<'a> {
    failed_names: HashSet<&'a str>,
    captured_sections: HashSet<&'a str>,
    capturing_failures: bool,
}

impl ReplayedRun<'_> {
    fn expects_section(&self, name: &str) -> bool {
        self.capturing_failures
            && !self.captured_sections.contains(name)
            && (self.failed_names.is_empty() || self.failed_names.contains(name))
    }
}

fn captured_section_name(trimmed: &str) -> Option<&str> {
    trimmed.strip_prefix("---- ")?.strip_suffix(" stdout ----")
}

fn record_pending_panic(
    block: &mut BinaryBlock,
    nested_names: &HashSet<&str>,
    pending: Option<(&str, (String, u32, u32))>,
) {
    if let Some((name, location)) = pending
        && !nested_names.is_empty()
        && !nested_names.contains(name)
    {
        block.panics.entry(name.to_string()).or_insert(location);
    }
}

/// A named libtest progress line and whether that test failed. The clean
/// `failures:` list prints names without libtest's progress decorations.
fn test_progress(trimmed: &str) -> Option<(&str, bool)> {
    let (name, status) = trimmed.strip_prefix("test ")?.rsplit_once(" ... ")?;
    if !matches!(status, "ok" | "FAILED" | "ignored") && !status.starts_with("ignored, ") {
        return None;
    }
    let name = [" - should panic", " - compile fail", " - compile"]
        .iter()
        .find_map(|suffix| name.strip_suffix(suffix))
        .unwrap_or(name);
    Some((name, status == "FAILED"))
}

/// The block a line outside any captured output belongs to: the innermost
/// binary still running. A nested, uncaptured libtest that already printed its
/// own result has closed, so what follows is the outer binary's again. Lines
/// after every binary finished stay with the last one.
fn current_block(blocks: &mut [BinaryBlock]) -> &mut BinaryBlock {
    let current = blocks
        .iter()
        .rposition(|block| block.started && !block.finished)
        .unwrap_or(blocks.len() - 1);
    &mut blocks[current]
}

fn panic_location(caps: &regex::Captures<'_>) -> (String, u32, u32) {
    (
        caps[2].to_string(),
        caps[3].parse().unwrap_or_default(),
        caps[4].parse().unwrap_or_default(),
    )
}

fn is_running_header(trimmed: &str) -> bool {
    running_count(trimmed).is_some()
}

/// `running N tests` → `N`.
fn running_count(trimmed: &str) -> Option<usize> {
    trimmed
        .strip_prefix("running ")
        .and_then(|rest| {
            rest.strip_suffix(" tests")
                .or_else(|| rest.strip_suffix(" test"))
        })
        .filter(|count| !count.is_empty() && count.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|count| count.parse().ok())
}

/// `test result: …. P passed; F failed; I ignored; M measured; …` →
/// (`P + F + I + M`, `F`).
static RESULT_TOTALS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^test result: \w+\. (\d+) passed; (\d+) failed; (\d+) ignored; (\d+) measured")
        .unwrap()
});

/// Whether `trimmed` is a result line whose totals are `block`'s own: as many
/// tests as its `running N tests` header announced, and as many failures as
/// it printed `... FAILED` progress lines.
fn is_own_result(trimmed: &str, block: &BinaryBlock) -> bool {
    let Some(expected) = block.expected.filter(|_| block.started && !block.finished) else {
        return false;
    };
    let Some(caps) = RESULT_TOTALS_RE.captures(trimmed) else {
        return false;
    };
    let Ok(failed) = caps[2].parse::<usize>() else {
        return false;
    };
    failed == block.progress_names.len()
        && [1, 3, 4]
            .into_iter()
            .try_fold(failed, |total, i| total.checked_add(caps[i].parse().ok()?))
            == Some(expected)
}

/// Whether the line before `idx` that is not blank is a `test result:` line:
/// a `running` header right after a result starts the next binary.
fn follows_a_result(lines: &[&str], idx: usize) -> bool {
    lines[..idx]
        .iter()
        .rev()
        .find(|line| !line.trim().is_empty())
        .is_some_and(|line| line.trim_start().starts_with("test result:"))
}

/// Result lines with no running header since the preceding result. A captured
/// multi-binary run may print several complete header/result pairs before
/// the outer binary prints its own result, which has no new header.
fn results_without_header(lines: &[&str]) -> Vec<usize> {
    let mut results = Vec::new();
    let mut header_seen = true;
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.starts_with("test result:") {
            if !header_seen {
                results.push(idx);
            }
            header_seen = false;
        } else if is_running_header(trimmed) {
            header_seen = true;
        }
    }
    results
}

/// The clean list immediately preceding a summary names exactly the known
/// outer failures. Across a binary boundary, totals alone cannot identify it.
fn has_own_list(lines: &[&str], result: usize, block: &BinaryBlock) -> bool {
    if block.progress_names.is_empty() {
        return false;
    }
    let before = lines[..result]
        .iter()
        .rev()
        .skip_while(|line| line.trim().is_empty());
    let mut listed = HashSet::new();
    for line in before {
        if line.trim() == "failures:" {
            return listed.len() == block.progress_names.len();
        }
        if !line.starts_with("    ")
            || !block.progress_names.contains(line.trim())
            || !listed.insert(line.trim())
        {
            return false;
        }
    }
    false
}

/// Whether there is a later result with this binary's own totals. Beyond a
/// new header, only an extra result (with no intervening header) and the
/// matching outer failure list can establish that the earlier one was replayed.
fn later_own_result(
    lines: &[&str],
    from: usize,
    block: &BinaryBlock,
    extra_results: &[usize],
    may_cross_header: bool,
) -> bool {
    for idx in from..lines.len() {
        let trimmed = lines[idx].trim();
        if is_running_header(trimmed) && follows_a_result(lines, idx) {
            if !may_cross_header {
                return false;
            }
            let next = extra_results.partition_point(|&result| result < idx);
            return extra_results.get(next).is_some_and(|&result| {
                is_own_result(lines[result].trim(), block) && has_own_list(lines, result, block)
            });
        }
        if trimmed.starts_with("test result:") && is_own_result(trimmed, block) {
            return true;
        }
    }
    false
}

/// Parse the failures of every test binary in `output`.
///
/// A binary's failures are taken from its `test <name> ... FAILED` progress
/// lines and its clean `failures:` list, so a log cut before the list still
/// names what it reported; its `N failed` summary keeps the count honest when
/// a name could not be read.
pub fn parse_cargo_test_failures(output: &str) -> CargoTestFailures {
    let mut blocks: Vec<BinaryBlock> = vec![BinaryBlock::default()];
    // Panics printed while no binary was running. Captured panics sit inside
    // their binary's block, but a panic printed to stderr (uncaptured output,
    // older toolchains) lands outside it — stderr follows all of stdout in the
    // combined log — and names no binary. A block's own location wins; a stray
    // one is the fallback only for a name seen in a single binary, whether
    // or not other binaries with that name failed.
    let mut stray_panics: HashMap<String, (String, u32, u32)> = HashMap::new();
    let lines: Vec<&str> = output.lines().collect();
    let extra_results = results_without_header(&lines);
    let mut cargo_failed_targets: std::collections::BTreeSet<&str> = Default::default();
    let mut cargo_failed_total = 0usize;
    // Cargo's own stderr follows all of stdout in the combined log, so its
    // `error: test failed …` lines come after the last libtest result. The
    // same words earlier are a test's captured output (a nested cargo run).
    let cargo_lines_from = lines
        .iter()
        .rposition(|line| line.trim_start().starts_with("test result:"))
        .map_or(0, |last| last + 1);
    for line in &lines[cargo_lines_from..] {
        if let Some(caps) = CARGO_TARGET_FAILED_RE.captures(line) {
            cargo_failed_targets.insert(caps.get(1).map_or("", |m| m.as_str()));
        } else if let Some(caps) = CARGO_TARGETS_FAILED_RE.captures(line) {
            cargo_failed_total = cargo_failed_total.max(caps[1].parse().unwrap_or(0));
        }
    }
    let cargo_failed = cargo_failed_targets.len().max(cargo_failed_total);
    let mut summary_lines: Vec<String> = Vec::new();
    let mut unattributed_summary_lines = Vec::new();
    let mut idx = 0;
    // Inside the `---- <name> stdout ----` sections a test's captured output is
    // replayed verbatim; a test that itself runs `cargo test` prints `running`,
    // `... FAILED` and `test result:` lines there that belong to no binary of
    // this run. Only panic locations and the clean list are read in that span.
    let mut in_captured_output = false;
    // Libtest runs replayed inside the captured span that have not printed
    // their own `test result:` yet. Everything they print — their clean list
    // and their panics included — is theirs, whatever names it carries.
    let mut replayed_runs = Vec::<ReplayedRun<'_>>::new();
    // The current outer test's section and the sections already visited in
    // this binary. A child's captured sections have their own ownership.
    let mut outer_section: Option<&str> = None;
    let mut outer_sections_seen = HashSet::new();
    let mut saw_replayed_run = false;
    // A panic matching the outer section while a child run is unfinished is
    // only a candidate: the child may report the same name later in the log.
    let mut nested_names: HashSet<&str> = HashSet::new();
    let mut pending_panic: Option<(&str, (String, u32, u32))> = None;
    while idx < lines.len() {
        let line = lines[idx];
        let trimmed = line.trim();
        idx += 1;

        if in_captured_output && trimmed != "failures:" {
            // A replayed run that printed its `running` header but never its
            // result (killed, crashed, or just text) leaves the depth up, so
            // depth alone cannot say where the captured span ends. Two
            // structural facts can: the binary's own result line carries its
            // own totals, and the next binary's header follows a result line.
            if is_running_header(trimmed) {
                // A replayed run of several binaries also prints a header
                // after a result; it is still replayed while this binary's
                // own result is yet to come.
                let block = current_block(&mut blocks);
                if follows_a_result(&lines, idx - 1)
                    && !later_own_result(&lines, idx, block, &extra_results, true)
                {
                    // The captured span ended without this binary's own
                    // result being recognised: the binary stays unfinished,
                    // so its count is a floor, and the next binary is read.
                    in_captured_output = false;
                    replayed_runs.clear();
                } else {
                    if replayed_runs.is_empty() {
                        nested_names.clear();
                        pending_panic = None;
                    }
                    saw_replayed_run = true;
                    replayed_runs.push(ReplayedRun::default());
                    continue;
                }
            } else if trimmed.starts_with("test result:") {
                let block = current_block(&mut blocks);
                let own_list = has_own_list(&lines, idx - 1, block);
                // The outer clean list can close an unfinished child with
                // different reported names. In that case a later real binary
                // must not be mistaken for another part of this replay.
                let names_distinct = !nested_names.is_empty()
                    && block
                        .progress_names
                        .iter()
                        .all(|name| !nested_names.contains(name.as_str()));
                if is_own_result(trimmed, block)
                    && (replayed_runs.is_empty() || own_list)
                    && !later_own_result(
                        &lines,
                        idx,
                        block,
                        &extra_results,
                        !(own_list && names_distinct),
                    )
                {
                    record_pending_panic(block, &nested_names, pending_panic.take());
                    in_captured_output = false;
                    replayed_runs.clear();
                } else {
                    // A summary in an identified captured section cannot be
                    // used even as an unattributed hint. The bare failures
                    // header in some nocapture logs has no such section.
                    if replayed_runs.is_empty() && !saw_replayed_run && outer_section.is_none() {
                        unattributed_summary_lines.push(trimmed.to_string());
                    }
                    replayed_runs.pop();
                    if replayed_runs.is_empty() {
                        pending_panic = None;
                    }
                    continue;
                }
            } else {
                if let Some(name) = captured_section_name(trimmed) {
                    let block = current_block(&mut blocks);
                    let child = replayed_runs
                        .iter()
                        .rposition(|run| run.expects_section(name));
                    let starts_outer_section = replayed_runs.is_empty()
                        || (block.progress_names.contains(name)
                            && !outer_sections_seen.contains(name)
                            && child.is_none());
                    if starts_outer_section {
                        // A killed child need not have printed a result. The
                        // next outer test's section still begins a new span.
                        record_pending_panic(block, &nested_names, pending_panic.take());
                        replayed_runs.clear();
                        nested_names.clear();
                        outer_sections_seen.insert(name);
                        outer_section = Some(name);
                    } else {
                        // A child can fail a test with an outer test's name;
                        // its section and panic are still the child's.
                        let child = child.unwrap_or(replayed_runs.len() - 1);
                        replayed_runs[child].captured_sections.insert(name);
                        nested_names.insert(name);
                    }
                } else if let Some(run) = replayed_runs.last_mut()
                    && let Some((name, failed)) = test_progress(trimmed)
                {
                    if failed {
                        run.failed_names.insert(name);
                    }
                    nested_names.insert(name);
                } else if let Some(caps) = PANIC_RE.captures(line) {
                    if replayed_runs.is_empty() {
                        current_block(&mut blocks)
                            .panics
                            .insert(caps[1].to_string(), panic_location(&caps));
                    } else if outer_section == Some(&caps[1]) {
                        pending_panic =
                            Some((caps.get(1).unwrap().as_str(), panic_location(&caps)));
                    }
                }
                continue;
            }
        }

        if let Some(expected) = running_count(trimmed) {
            blocks.push(BinaryBlock {
                started: true,
                expected: Some(expected),
                ..BinaryBlock::default()
            });
            continue;
        }
        let running = blocks.iter().any(|block| block.started && !block.finished);
        let block = current_block(&mut blocks);

        if let Some(caps) = PANIC_RE.captures(line) {
            let target = if running {
                &mut block.panics
            } else {
                &mut stray_panics
            };
            target.insert(caps[1].to_string(), panic_location(&caps));
            continue;
        }
        if let Some((name, failed)) = test_progress(trimmed) {
            if failed {
                if !block.names.iter().any(|known| known == name) {
                    block.names.push(name.to_string());
                }
                block.progress_names.insert(name.to_string());
            } else {
                block.other_names.insert(name.to_string());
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
            summary_lines.push(trimmed.to_string());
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
            if in_captured_output && let Some(run) = replayed_runs.last_mut() {
                // A child's failures heading announces its own stdout
                // sections, even if they reuse an outer failure's name.
                if lines
                    .get(probe)
                    .is_some_and(|line| captured_section_name(line.trim()).is_some())
                {
                    run.capturing_failures = true;
                }
                continue;
            }
            let is_clean_list = lines.get(probe).is_some_and(|next| {
                next.starts_with("    ") && !next.trim_start().starts_with("----")
            });
            if !is_clean_list {
                if !in_captured_output {
                    outer_section = None;
                    outer_sections_seen.clear();
                    saw_replayed_run = false;
                    pending_panic = None;
                    nested_names.clear();
                }
                in_captured_output = true;
                replayed_runs.clear();
                continue;
            }
            idx = probe;
            let mut listed = Vec::new();
            while idx < lines.len() {
                let entry = lines[idx];
                if entry.trim().is_empty() || !entry.starts_with("    ") {
                    break;
                }
                listed.push(entry.trim());
                idx += 1;
            }
            // A captured span may also hold a bare list with no `running`
            // header before it. This binary's own list names only tests it
            // reported failing; a list naming anything else is captured text,
            // and the span goes on. Without progress lines to compare
            // against, the list is taken as this binary's.
            let block = current_block(&mut blocks);
            let own_list = block.progress_names.is_empty()
                || listed
                    .iter()
                    .all(|name| block.progress_names.contains(*name));
            if !own_list {
                in_captured_output = true;
                continue;
            }
            in_captured_output = false;
            for name in listed {
                if !block.names.iter().any(|known| known == name) {
                    block.names.push(name.to_string());
                }
            }
        }
    }

    let mut failures = CargoTestFailures {
        summary_lines,
        unattributed_summary_lines,
        ..CargoTestFailures::default()
    };
    // A should-panic test that passed could own a stray panic just as well as
    // a failing test. Only use fallback when one binary reported the name.
    let mut binaries_reporting: HashMap<&str, usize> = HashMap::new();
    for block in &blocks {
        for name in block.names.iter().chain(&block.other_names) {
            *binaries_reporting.entry(name.as_str()).or_default() += 1;
        }
    }
    let mut located: Vec<Vec<FailedTest>> = Vec::with_capacity(blocks.len());
    for block in &blocks {
        located.push(
            block
                .names
                .iter()
                .map(|name| {
                    let location = block.panics.get(name).or_else(|| {
                        (binaries_reporting.get(name.as_str()) == Some(&1))
                            .then(|| stray_panics.get(name))
                            .flatten()
                    });
                    FailedTest {
                        file: location.map(|(file, _, _)| file.clone()),
                        line: location.map(|(_, line, _)| *line).filter(|line| *line > 0),
                        column: location.map(|(_, _, column)| *column),
                        name: name.clone(),
                    }
                })
                .collect(),
        );
    }
    // Libtest blocks that cargo would list as failed targets.
    let mut accounted = 0usize;
    for (block, tests) in blocks.into_iter().zip(located) {
        let failed = block.names.len().max(block.summary_failed.unwrap_or(0));
        let unfinished = block.started && !block.finished;
        if failed > 0 {
            failures.failed_binaries += 1;
        }
        if unfinished {
            failures.unfinished_binaries += 1;
        }
        if failed > 0 || unfinished {
            accounted += 1;
        }
        failures.count += failed;
        failures.tests.extend(tests);
    }
    // Every libtest block with failures, or that never finished, is one of
    // the targets cargo lists as failed; any targets beyond those failed
    // without a test list.
    failures.unaccounted_failed_targets = cargo_failed.saturating_sub(accounted);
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
        BinaryBlock, FailedTest, HashSet, extract_failed_test_names,
        extract_failed_tests_with_locations, has_own_list, parse_cargo_test_failures,
        parse_cargo_test_output,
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

    /// The outer binary reports its failure AFTER the nested run closed: the
    /// name and the `1 failed` summary are the same failure of one binary.
    #[test]
    fn a_failure_after_a_nested_uncaptured_run_is_counted_once() {
        let output = "\
running 3 tests
test spawns_a_child ...\x20
running 1 test
test child ... ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 2 filtered out; finished in 0.01s

ok
test breaks ... FAILED
test fine ... ok

failures:

---- breaks stdout ----

thread 'breaks' (7) panicked at src/lib.rs:9:5:
boom


failures:
    breaks

test result: FAILED. 2 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.10s

error: test failed, to rerun pass `--lib`
error: 1 target failed:
    `--lib`
";
        let failures = parse_cargo_test_failures(output);
        assert_eq!(failures.count, 1, "{failures:?}");
        assert_eq!(failures.failed_binaries, 1);
        assert!(failures.all_named());
        assert!(!failures.is_lower_bound());
        assert_eq!(failures.tests[0].name, "breaks");
        assert_eq!(failures.tests[0].line, Some(9));
    }

    /// An outer test whose captured stdout replays a whole nested libtest run
    /// that fails `inner`, with the nested run's own clean list.
    const NESTED_IN_CAPTURE: &str = "\
running 1 test
test runs_fixture ... FAILED

failures:

---- runs_fixture stdout ----
running 2 tests
test inner ... FAILED
test fine ... ok

failures:

---- inner stdout ----
boom

failures:
    inner

test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
thread 'runs_fixture' panicked at tests/fixture.rs:9:5:
fixture run failed

failures:
    runs_fixture

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.20s
";

    #[test]
    fn a_nested_run_replayed_in_captured_output_is_not_counted() {
        let failures = parse_cargo_test_failures(NESTED_IN_CAPTURE);
        let names: Vec<&str> = failures.tests.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["runs_fixture"]);
        assert_eq!(failures.count, 1);
        assert_eq!(failures.failed_binaries, 1);
        assert_eq!(failures.tests[0].file.as_deref(), Some("tests/fixture.rs"));
        assert!(!failures.is_lower_bound());

        // After a binary that crashed, the floor survives the nested run.
        let crashed_first = format!("running 1 test\ntest crashes ... \n{NESTED_IN_CAPTURE}");
        let failures = parse_cargo_test_failures(&crashed_first);
        assert_eq!(failures.count, 1);
        assert_eq!(failures.unfinished_binaries, 1);
        assert!(failures.is_lower_bound());
    }

    /// The replayed run's clean list names the same test as the outer binary:
    /// matching names do not make it the outer list, and the child's panic
    /// under that name is not the outer test's location.
    #[test]
    fn a_replayed_list_naming_the_outer_test_stays_captured() {
        let same_name = NESTED_IN_CAPTURE.replace("inner", "runs_fixture").replace(
            "---- runs_fixture stdout ----\nboom",
            "---- runs_fixture stdout ----\nthread 'runs_fixture' panicked at src/child.rs:1:1:\nboom",
        );
        let failures = parse_cargo_test_failures(&same_name);
        let names: Vec<&str> = failures.tests.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["runs_fixture"], "{failures:?}");
        assert_eq!(failures.count, 1);
        assert_eq!(failures.failed_binaries, 1);
        assert_eq!(failures.tests[0].file.as_deref(), Some("tests/fixture.rs"));
        assert_eq!(failures.tests[0].line, Some(9));
        assert!(!failures.is_lower_bound());
        assert_eq!(
            failures.summary_lines,
            vec![
                "test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.20s"
            ]
        );

        // Two replayed runs, one inside the other, before the outer list.
        let doubly = NESTED_IN_CAPTURE.replace(
            "---- inner stdout ----\nboom\n",
            "---- inner stdout ----\nrunning 1 test\ntest runs_fixture ... FAILED\n\nfailures:\n    runs_fixture\n\ntest result: FAILED. 0 passed; 1 failed\n",
        );
        let failures = parse_cargo_test_failures(&doubly);
        assert_eq!(failures.count, 1, "{failures:?}");
        assert_eq!(failures.failed_binaries, 1);
        assert_eq!(failures.tests[0].file.as_deref(), Some("tests/fixture.rs"));
    }

    /// Binary A's test replays a child run that printed its header and never
    /// its result; binary B fails normally after it.
    fn unterminated_child_then_next_binary(child: &str) -> String {
        format!(
            "\
running 1 test
test a::runs_child ... FAILED

failures:

---- a::runs_child stdout ----
{child}thread 'a::runs_child' panicked at tests/a.rs:4:5:
child died

failures:
    a::runs_child

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.10s

running 2 tests
test b::fails ... FAILED
test b::fine ... ok

failures:

---- b::fails stdout ----
thread 'b::fails' panicked at tests/b.rs:7:3:
boom

failures:
    b::fails

test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s
"
        )
    }

    /// A replayed run that never prints its result must not swallow the
    /// binaries after it: the outer binary's own result is the one with its
    /// own totals.
    #[test]
    fn an_unterminated_replayed_run_does_not_swallow_later_binaries() {
        for child in [
            // One header, killed before its result.
            "running 3 tests\ntest child::one ... ok\n",
            // Two headers, neither finished.
            "running 3 tests\nrunning 1 test\n",
            // Killed after its own clean list, which names the outer test.
            "running 1 test\ntest a::runs_child ... FAILED\n\nfailures:\n    a::runs_child\n\n",
        ] {
            let output = unterminated_child_then_next_binary(child);
            let failures = parse_cargo_test_failures(&output);
            let names: Vec<&str> = failures.tests.iter().map(|t| t.name.as_str()).collect();
            assert_eq!(names, vec!["a::runs_child", "b::fails"], "{child}");
            assert_eq!(failures.count, 2, "{child}");
            assert_eq!(failures.failed_binaries, 2, "{child}");
            assert!(!failures.is_lower_bound(), "{child}");
            assert_eq!(failures.summary_lines.len(), 2, "{child}");
            assert!(failures.summary_lines[0].contains("0 passed; 1 failed"));
            assert!(failures.summary_lines[1].contains("1 passed; 1 failed"));
            assert_eq!(failures.tests[1].file.as_deref(), Some("tests/b.rs"));
        }

        // A finished child whose totals equal the outer binary's: the later
        // result is the outer one, and the child's stays replayed.
        let coincident = unterminated_child_then_next_binary(
            "running 1 test\ntest a::runs_child ... FAILED\n\nfailures:\n    a::runs_child\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n",
        );
        let failures = parse_cargo_test_failures(&coincident);
        assert_eq!(failures.count, 2, "{failures:?}");
        assert_eq!(failures.failed_binaries, 2);
        assert!(!failures.is_lower_bound());
        assert_eq!(failures.tests[0].file.as_deref(), Some("tests/a.rs"));
        assert!(failures.summary_lines[0].contains("finished in 0.10s"));

        // Totals that do not add up cannot name the outer result; the next
        // binary is still read, and the outer count becomes a floor.
        let unmatched = unterminated_child_then_next_binary("running 3 tests\n").replacen(
            "test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured",
            "test result: FAILED. 5 passed; 1 failed; 0 ignored; 0 measured",
            1,
        );
        let failures = parse_cargo_test_failures(&unmatched);
        let names: Vec<&str> = failures.tests.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["a::runs_child", "b::fails"], "{failures:?}");
        assert_eq!(failures.failed_binaries, 2);
        assert!(failures.is_lower_bound());
    }

    /// A test replaying a child run of two binaries: a header after the
    /// child's first result is still the child's, because this binary's own
    /// result (its own totals) is yet to come.
    const CHILD_TWO_BINARIES_SECOND_FAILS: &str = r##"
running 1 test
test runs_fixture ... FAILED

failures:

---- runs_fixture stdout ----

running 1 test
test fine ... ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s


running 1 test
test src/lib.rs - f (line 3) ... FAILED

failures:

---- src/lib.rs - f (line 3) stdout ----
boom

failures:
    src/lib.rs - f (line 3)

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s

thread 'runs_fixture' panicked at tests/fixture.rs:9:5:
fixture run failed

failures:
    runs_fixture

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.20s

error: test failed, to rerun pass `--test fixture`
"##;

    const CHILD_TWO_BINARIES_FIRST_FAILS: &str = r##"
running 1 test
test runs_fixture ... FAILED

failures:

---- runs_fixture stdout ----

running 2 tests
test inner ... FAILED
test fine ... ok

failures:

---- inner stdout ----
boom

failures:
    inner

test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s


running 0 tests

test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s

thread 'runs_fixture' panicked at tests/fixture.rs:9:5:
fixture run failed

failures:
    runs_fixture

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.20s

error: test failed, to rerun pass `--test fixture`
"##;

    #[test]
    fn a_replayed_run_of_two_binaries_stays_replayed() {
        for output in [
            CHILD_TWO_BINARIES_SECOND_FAILS,
            CHILD_TWO_BINARIES_FIRST_FAILS,
        ] {
            let failures = parse_cargo_test_failures(output);
            let names: Vec<&str> = failures.tests.iter().map(|t| t.name.as_str()).collect();
            assert_eq!(names, vec!["runs_fixture"], "{failures:?}");
            assert_eq!(failures.count, 1);
            assert_eq!(failures.failed_binaries, 1);
            assert!(!failures.is_lower_bound());
            assert_eq!(failures.tests[0].file.as_deref(), Some("tests/fixture.rs"));
            assert_eq!(
                failures.summary_lines.len(),
                1,
                "{:?}",
                failures.summary_lines
            );
            assert!(failures.summary_lines[0].contains("finished in 0.20s"));
        }
    }

    #[test]
    fn a_repeated_child_name_cannot_stand_in_for_two_outer_failures() {
        let block = BinaryBlock {
            progress_names: HashSet::from(["first".to_owned(), "second".to_owned()]),
            ..Default::default()
        };
        let captured = ["failures:", "    first", "    first", ""];
        assert!(!has_own_list(&captured, captured.len(), &block));
        let outer = ["failures:", "    second", "    first", ""];
        assert!(has_own_list(&outer, outer.len(), &block));
    }

    #[test]
    fn matching_totals_in_several_replayed_binaries_do_not_close_the_outer_run() {
        let first = CHILD_TWO_BINARIES_FIRST_FAILS
            .replace("running 2 tests", "running 1 test")
            .replace("test fine ... ok\n", "")
            .replace("1 passed; 1 failed", "0 passed; 1 failed");
        let both = first.replace(
            "running 0 tests\n\ntest result: ok. 0 passed; 0 failed",
            "running 1 test\ntest second ... FAILED\n\nfailures:\n    second\n\ntest result: FAILED. 0 passed; 1 failed",
        );
        let next = NESTED_IN_CAPTURE.replace("runs_fixture", "next::test");
        for output in [first, both] {
            let failures = parse_cargo_test_failures(&output);
            assert_eq!(failures.count, 1, "{failures:?}");
            assert_eq!(failures.failed_binaries, 1);
            assert_eq!(failures.tests[0].name, "runs_fixture");
            assert_eq!(failures.tests[0].file.as_deref(), Some("tests/fixture.rs"));
            assert!(!failures.is_lower_bound());
            assert_eq!(failures.summary_lines.len(), 1);
            assert!(failures.summary_lines[0].contains("finished in 0.20s"));

            let failures = parse_cargo_test_failures(&format!("{output}\n{next}"));
            assert_eq!(failures.count, 2, "{failures:?}");
            assert_eq!(failures.failed_binaries, 2);
            assert_eq!(failures.tests[1].name, "next::test");
            assert_eq!(failures.summary_lines.len(), 2);
            assert!(!failures.is_lower_bound());
        }
    }

    #[test]
    fn an_unfinished_child_does_not_swallow_a_later_replaying_binary() {
        let first = unterminated_child_then_next_binary("running 3 tests\ntest child ... ok\n");
        let first = first.split_once("\nrunning 2 tests").unwrap().0;
        let next = NESTED_IN_CAPTURE.replace("runs_fixture", "a::runs_child");
        let output = format!("{first}\n{next}");
        let failures = parse_cargo_test_failures(&output);
        assert_eq!(failures.count, 2, "{failures:?}");
        assert_eq!(failures.failed_binaries, 2);
        assert_eq!(failures.summary_lines.len(), 2);
        assert!(!failures.is_lower_bound());
    }

    #[test]
    fn an_overflowing_replayed_summary_does_not_close_or_crash_the_parser() {
        let output = NESTED_IN_CAPTURE.replace(
            "1 passed; 1 failed",
            &format!("{} passed; 1 failed", usize::MAX),
        );
        let failures = parse_cargo_test_failures(&output);
        assert_eq!(failures.count, 1, "{failures:?}");
        assert_eq!(failures.failed_binaries, 1);
        assert_eq!(failures.summary_lines.len(), 1);
        assert!(failures.summary_lines[0].contains("finished in 0.20s"));
        assert!(!failures.is_lower_bound());
    }

    /// A replayed run killed before its result: the outer test's panic, in
    /// its own section, still locates it, and the next binary is read.
    const UNTERMINATED_REPLAY_THEN_BINARIES: &str = r##"
running 1 test
test runs_fixture ... FAILED

failures:

---- runs_fixture stdout ----
running 2 tests
test inner ... FAILED
thread 'runs_fixture' panicked at tests/fixture.rs:9:5:
fixture killed

failures:
    runs_fixture

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.20s


running 2 tests
test x ... FAILED
test y ... FAILED

failures:

---- x stdout ----
x
---- y stdout ----
y

failures:
    x
    y

test result: FAILED. 0 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s

error: 2 targets failed:
    `--test fixture`
    `--test xy`
"##;

    #[test]
    fn an_unterminated_replay_keeps_the_outer_panic_location() {
        let failures = parse_cargo_test_failures(UNTERMINATED_REPLAY_THEN_BINARIES);
        let names: Vec<&str> = failures.tests.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["runs_fixture", "x", "y"]);
        assert_eq!(failures.count, 3);
        assert_eq!(failures.failed_binaries, 2);
        assert!(!failures.is_lower_bound());
        assert_eq!(failures.tests[0].file.as_deref(), Some("tests/fixture.rs"));
        assert_eq!(failures.tests[0].line, Some(9));
    }

    #[test]
    fn an_unterminated_replay_does_not_lend_a_same_named_child_panic() {
        let output = UNTERMINATED_REPLAY_THEN_BINARIES.replace(
            "test inner ... FAILED\nthread 'runs_fixture' panicked at tests/fixture.rs:9:5:",
            "test runs_fixture ... FAILED\nthread 'runs_fixture' panicked at tests/child.rs:9:5:",
        );
        let before_progress = output.replace(
            "test runs_fixture ... FAILED\nthread 'runs_fixture' panicked at tests/child.rs:9:5:\nfixture killed",
            "thread 'runs_fixture' panicked at tests/child.rs:9:5:\nfixture killed\ntest runs_fixture ... FAILED",
        );
        for output in [output, before_progress] {
            let failures = parse_cargo_test_failures(&output);
            assert_eq!(failures.count, 3, "{failures:?}");
            assert_eq!(failures.tests[0].name, "runs_fixture");
            assert_eq!(failures.tests[0].file, None);
            assert_eq!(failures.tests[0].line, None);
        }
    }

    /// The outer harness prints each failed test's captured section in turn.
    fn two_outer_sections(first: &str, second: &str) -> String {
        format!(
            "\
running 2 tests
test a ... FAILED
test b ... FAILED

failures:

---- a stdout ----
{first}
---- b stdout ----
{second}
failures:
    a
    b

test result: FAILED. 0 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.20s
"
        )
    }

    #[test]
    fn an_unfinished_replay_does_not_hide_the_next_outer_section() {
        let a_panic = "thread 'a' panicked at tests/a.rs:4:5:\nchild died\n";
        let child = "running 1 test\ntest inner ... FAILED\n";
        let b_panic = "thread 'b' panicked at tests/b.rs:8:5:\nother failure\n";
        for first in [format!("{a_panic}{child}"), format!("{child}{a_panic}")] {
            let failures = parse_cargo_test_failures(&two_outer_sections(&first, b_panic));
            assert_eq!(failures.count, 2, "{failures:?}");
            assert_eq!(failures.failed_binaries, 1);
            assert!(!failures.is_lower_bound());
            assert_eq!(failures.summary_lines.len(), 1);
            assert_eq!(failures.tests[0].file.as_deref(), Some("tests/a.rs"));
            assert_eq!(failures.tests[0].line, Some(4));
            assert_eq!(failures.tests[1].file.as_deref(), Some("tests/b.rs"));
            assert_eq!(failures.tests[1].line, Some(8));
        }
    }

    #[test]
    fn an_unfinished_replay_does_not_claim_an_outer_section_by_name_alone() {
        let b_panic = "thread 'b' panicked at tests/b.rs:8:5:\nother failure\n";
        for child_name in ["a", "b"] {
            let first = format!(
                "thread 'a' panicked at tests/a.rs:4:5:\nchild died\n\
                 running 1 test\ntest {child_name} ... FAILED\n\nfailures:\n\n\
                 ---- {child_name} stdout ----\n\
                 thread '{child_name}' panicked at tests/child.rs:9:5:\nchild failure\n"
            );
            for second in [b_panic, "note: test did not panic as expected\n"] {
                let failures = parse_cargo_test_failures(&two_outer_sections(&first, second));
                assert_eq!(failures.count, 2, "{failures:?}");
                assert_eq!(failures.failed_binaries, 1);
                assert!(!failures.is_lower_bound());
                assert_eq!(failures.tests[0].file.as_deref(), Some("tests/a.rs"));
                assert_eq!(failures.tests[0].line, Some(4));
                if second == b_panic {
                    assert_eq!(failures.tests[1].file.as_deref(), Some("tests/b.rs"));
                    assert_eq!(failures.tests[1].line, Some(8));
                } else {
                    assert_eq!(failures.tests[1].file, None, "{failures:?}");
                    assert_eq!(failures.tests[1].line, None);
                }
            }
        }
    }

    /// A captured panic belongs to its own binary: another binary failing a
    /// test of the same name without a panic of its own has no location.
    #[test]
    fn a_panic_location_is_not_borrowed_from_another_binary() {
        let output = "\
running 1 test
test shared::name ... FAILED

failures:

---- shared::name stdout ----

thread 'shared::name' (11) panicked at src/lib.rs:10:5:
boom

failures:
    shared::name

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s

running 1 test
test shared::name - should panic ... FAILED

failures:

---- shared::name stdout ----
note: test did not panic as expected

failures:
    shared::name

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s
";
        let failures = parse_cargo_test_failures(output);
        assert_eq!(failures.count, 2);
        assert_eq!(failures.tests[0].file.as_deref(), Some("src/lib.rs"));
        assert_eq!(failures.tests[1].file, None, "{failures:?}");
        assert_eq!(failures.tests[1].line, None);

        // A stray panic after every binary finished names a test that failed
        // in both: it cannot be placed, so neither borrows it.
        let uncaptured = output.replace(
            "\nthread 'shared::name' (11) panicked at src/lib.rs:10:5:\nboom\n",
            "\n",
        );
        let stray =
            format!("{uncaptured}\nthread 'shared::name' panicked at src/lib.rs:10:5:\nboom\n");
        let failures = parse_cargo_test_failures(&stray);
        assert!(
            failures.tests.iter().all(|test| test.file.is_none()),
            "{failures:?}"
        );

        // A stray panic for a name only the FIRST binary failed still
        // locates it, though the last binary's block was the current one.
        let unique = uncaptured.replacen("shared::name", "first::only", 3);
        let failures = parse_cargo_test_failures(&format!(
            "{unique}\nthread 'first::only' panicked at src/first.rs:4:2:\nboom\n"
        ));
        assert_eq!(failures.tests[0].name, "first::only");
        assert_eq!(failures.tests[0].file.as_deref(), Some("src/first.rs"));
        assert_eq!(failures.tests[1].file, None);
    }

    #[test]
    fn a_stray_panic_is_ambiguous_when_another_binary_passed_the_same_named_test() {
        let output = "\
running 1 test
test shared::name - should panic ... ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s

running 1 test
test shared::name - should panic ... FAILED

failures:

---- shared::name stdout ----
note: test did not panic as expected

failures:
    shared::name

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s

thread 'shared::name' panicked at src/a.rs:10:5:
boom
";
        let failures = parse_cargo_test_failures(output);
        assert_eq!(failures.count, 1);
        assert_eq!(failures.tests[0].file, None, "{failures:?}");
        assert_eq!(failures.tests[0].line, None);
    }

    #[test]
    fn a_failed_target_without_a_test_list_makes_the_count_a_floor() {
        // Real cargo wording (stderr, appended after stdout): the unit tests
        // and doc tests printed libtest blocks; a `harness = false` target
        // exited 1 without one.
        let output = "\
running 1 test
test t::bad ... FAILED

failures:
    t::bad

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s

running 1 test
test src/lib.rs - one (line 1) ... FAILED

failures:
    src/lib.rs - one (line 1)

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.31s

error: test failed, to rerun pass `--lib`
error: test failed, to rerun pass `--test custom`
error: doctest failed, to rerun pass `--doc`
error: 3 targets failed:
    `--lib`
    `--test custom`
    `--doc`
";
        let failures = parse_cargo_test_failures(output);
        assert_eq!(failures.count, 2);
        assert_eq!(failures.unaccounted_failed_targets, 1);
        assert!(failures.is_lower_bound());

        // Every failed target accounted for: the count is exact.
        let exact = output
            .replace("error: test failed, to rerun pass `--test custom`\n", "")
            .replace("error: 3 targets failed:", "error: 2 targets failed:")
            .replace("    `--test custom`\n", "");
        let failures = parse_cargo_test_failures(&exact);
        assert_eq!(failures.unaccounted_failed_targets, 0);
        assert!(!failures.is_lower_bound());
    }

    #[test]
    fn compile_fail_and_no_run_doctests_close_their_block() {
        // Real libtest wording: the progress line carries ` - compile fail`
        // or ` - compile`, the clean list does not.
        let doc = "\
running 3 tests
test src/lib.rs - f (line 5) - compile ... FAILED
test src/lib.rs - f (line 1) - compile fail ... FAILED
test src/lib.rs - f (line 9) ... FAILED

failures:

---- src/lib.rs - f (line 5) stdout ----
error[E0308]: mismatched types

failures:
    src/lib.rs - f (line 1)
    src/lib.rs - f (line 5)
    src/lib.rs - f (line 9)

test result: FAILED. 0 passed; 3 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.40s

running 1 test
test src/other.rs - g (line 2) ... FAILED

failures:
    src/other.rs - g (line 2)

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.10s
";
        let failures = parse_cargo_test_failures(doc);
        assert_eq!(failures.count, 4);
        assert_eq!(
            failures.failed_binaries, 2,
            "the second block is not swallowed"
        );
        assert_eq!(failures.unfinished_binaries, 0);
        assert!(!failures.is_lower_bound());
    }

    #[test]
    fn cargo_error_lines_inside_captured_output_are_not_cargo_targets() {
        let output = "\
running 1 test
test runs_cargo ... FAILED

failures:

---- runs_cargo stdout ----
error: test failed, to rerun pass `--lib`
error: test failed, to rerun pass `--test other`
error: 2 targets failed:

failures:
    runs_cargo

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.10s

error: test failed, to rerun pass `--test outer`
";
        let failures = parse_cargo_test_failures(output);
        assert_eq!(failures.count, 1);
        assert_eq!(failures.unaccounted_failed_targets, 0);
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
