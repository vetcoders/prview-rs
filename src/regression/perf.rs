//! Performance regression detection (v4, "cheap wins")
//!
//! Scans patch text for simple anti-patterns:
//! - "query in loop": explicit loops / iterator callbacks + execute/query/fetch
//! - "clone/collect in loop": clone()/collect() in the same loops (P2 signal)
//!
//! Rust files are judged by **loop scope**: a hit counts only when it sits inside
//! a `for` / `while` / `loop` body, a `while` condition, a `for_each` closure, or
//! a block-bodied per-element closure (`.map(|x| { … })` and friends). The scope
//! is tracked token by token over the target lines of one hunk, so distance from
//! the loop header is irrelevant. A header above the hunk is not visible and its
//! body is therefore not reported. `Option`/`Result` and iterator `map` share a
//! spelling; only obvious `Option` producers are told apart. Other languages
//! keep the proximity heuristic ([`PROXIMITY_WINDOW`]).
//!
//! Non-code files (docs, scripts, configs, assets) are skipped entirely.
//! Test/e2e files contribute evidence only — a query-in-loop in a Playwright test
//! is not a production performance regression signal.
//!
//! Inline Rust test context (`#[cfg(test)]` / `mod tests` / `#[test]`) is
//! resolved **per hit line**, not per hunk: a production hot path that merely
//! shares a hunk with a trailing test module still counts as a production
//! signal. When the context of a hit is ambiguous it is classified as
//! production — a false positive costs a reviewer a glance, a false negative
//! hides a real regression. That rule governs the MARKERS too: only a gate that
//! provably holds solely in a test build opens test context, so
//! `#[cfg(not(test))]` and `#[cfg(any(test, …))]` are production. The context is read from the patch's **target
//! state** only (added and context lines); removed lines describe what the
//! patch replaces and never open or close a scope. A hit belongs only to a loop
//! that encloses it (or, outside Rust, sits nearby), so a production statement
//! cannot borrow a loop from an adjacent test module (or the reverse).

use super::RegressionContext;
use crate::artifacts::signal::{
    parse_diff_git_target_path, parse_patch_new_start, parse_plus_header_path,
};
use crate::rust_source::SourceScanner;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::LazyLock;

/// Maximum suspected files to report.
const MAX_SUSPECTED_FILES: usize = 20;

/// Non-code file extensions to ignore.
const NON_CODE_EXTENSIONS: &[&str] = &[
    ".md", ".html", ".yml", ".yaml", ".txt", ".json", ".toml", ".css", ".scss", ".svg", ".png",
    ".jpg", ".lock",
];

/// Non-code directory prefixes to ignore.
const NON_CODE_PREFIXES: &[&str] = &[
    "docs/",
    "doc/",
    "scripts/",
    "script/",
    "devtools/",
    "storybook/",
    ".storybook/",
    "stories/",
];

/// Non-Rust files only: lines within this distance (in added lines) count as
/// "near a loop."
const PROXIMITY_WINDOW: usize = 8;

static EXPLICIT_LOOP_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(for|while)\b").unwrap());

static ITERATOR_LOOP_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\.for_each\s*\(\s*(move\s+)?\|").unwrap());

static QUERY_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(execute|query|fetch|fetch_one|fetch_all|fetch_optional|find_by|find_all)\b")
        .unwrap()
});

static CLONE_COLLECT_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\.(clone|collect)\s*\(\s*\)").unwrap());

/// Iterator adapters that exist for their side effect: any closure body, block or
/// expression, runs once per element.
const EACH_ADAPTERS: &[&str] = &["for_each", "try_for_each"];

/// Adapters whose closure is a loop body only when it is written as a block.
/// An expression-bodied projection (`.map(|user| user.name.clone())`) is the
/// ordinary way to build owned values and stays quiet.
const BLOCK_ADAPTERS: &[&str] = &[
    "map",
    "filter_map",
    "flat_map",
    "filter",
    "find_map",
    "map_while",
    "take_while",
    "skip_while",
    "fold",
    "try_fold",
    "scan",
    "inspect",
    "retain",
    "any",
    "all",
    "position",
];

/// Methods that hand back an `Option`/`Result`: a `map`/`filter`/`inspect`
/// chained straight onto one of them runs at most once.
const OPTION_PRODUCERS: &[&str] = &[
    "get",
    "get_mut",
    "first",
    "last",
    "next",
    "nth",
    "find",
    "find_map",
    "pop",
    "ok",
    "err",
    "as_ref",
    "as_mut",
    "as_deref",
    "strip_prefix",
    "strip_suffix",
    "split_once",
    "to_str",
    "max",
    "min",
    "max_by_key",
    "min_by_key",
];

/// Markers that PROVE the item below them exists only in a test build.
///
/// The `cfg` alternatives are deliberately narrow. Matching the bare token
/// `test` anywhere inside a predicate read `#[cfg(not(test))]` — code compiled
/// into every build EXCEPT the test one — as test context and silently muted the
/// production hits under it, and did the same for
/// `#[cfg(any(test, feature = "bench"))]`, which compiles outside the test build
/// whenever the feature is on, and for `#[cfg(feature = "__internal-test")]`,
/// which is a feature that merely has `test` in its name. Only an exact
/// `cfg(test)` and an `all(…)` with `test` among its operands — which cannot
/// hold unless `test` does — are provable. Measured over the local registry
/// (58,586 files), of the 11,030 attributes the previous pattern read as test
/// context 83.62% are exactly `cfg(test)` and 6.76% are `all(…, test, …)`; the
/// remaining 9.62% — `any(test, …)`, `not(…)` and `test`-named features — are
/// the ones it was getting wrong.
///
/// `all` is commutative, so the operand's POSITION carries no meaning:
/// `all(feature = "bench", test)` is as provably test-only as
/// `all(test, feature = "bench")`, and reading only the first operand made the
/// same predicate test context or production depending on how it was written.
/// Accepting the operand anywhere adds 72 attributes over the same 58,614-file
/// registry and removes none — `all(loom, test)`, `all(feature = "std", test)`,
/// `all(windows, test)` and the degenerate `all(test)` — every one of them a
/// direct `test` operand.
/// The operand must be a DIRECT one, which is why nothing before it may open a
/// nested predicate: `test` inside `all(not(test), …)` proves the opposite of
/// itself, and `all(any(test, …), …)` proves nothing. That exclusion also drops
/// `all(not(windows), test)`, where the `test` IS direct — an under-detection
/// kept on purpose, per the asymmetry below, rather than a paren-matching
/// parser this signal does not need.
///
/// Anything unproven is production, because the two errors are not
/// symmetrical: failing to recognize test context costs one extra finding a
/// reader can dismiss, while claiming it where it does not hold deletes a
/// production finding nobody ever sees.
static INLINE_RUST_TEST_CONTEXT_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"#\[\s*(?:cfg\s*\(\s*(?:test|all\s*\(\s*[^()]*\btest\s*(?:,[^]]*)?\))\s*\)|(?:[\w:]+::)*test|rstest)\s*\]|\bmod\s+tests\b",
    )
    .unwrap()
});

/// Runaway bound on how many physical lines one attribute may span.
///
/// rustfmt wraps a long `cfg` predicate over a handful of lines; nothing
/// legitimate approaches this. The cap exists so a `#[` that never closes — a
/// truncated hunk, a macro fragment — cannot keep swallowing lines and silence
/// the rest of the file.
const MAX_ATTRIBUTE_CONTINUATION_LINES: usize = 8;

/// Joins the physical lines of one attribute so the marker pattern sees the
/// whole predicate.
///
/// The pattern is written against a complete `#[…]`, but it was applied per
/// physical line, so a wrapped
/// `#[cfg(all(\n    feature = "bench",\n    test\n))]` matched on no line at
/// all and its test-only item was read as production. Brackets are counted on
/// the comment- and literal-resolved view, so a `]` inside a string or a
/// trailing comment cannot close the attribute early.
#[derive(Default)]
struct AttributeAccumulator {
    /// Joined code of the attribute so far, or `None` when none is open.
    buffer: Option<String>,
    /// Unclosed `[` of the open attribute.
    depth: i32,
    lines: usize,
}

impl AttributeAccumulator {
    /// Feed one line of resolved code and return the text to match against, if
    /// any: the line itself when no attribute is open and it needs none, the
    /// joined attribute on the line that closes it, and nothing while one is
    /// still accumulating.
    fn feed<'a>(&mut self, code: &'a str) -> Option<Cow<'a, str>> {
        let delta = bracket_delta(code);

        if let Some(buffer) = self.buffer.as_mut() {
            buffer.push(' ');
            buffer.push_str(code);
            self.depth += delta;
            self.lines += 1;
            if self.depth <= 0 {
                return self.buffer.take().map(Cow::Owned);
            }
            if self.lines >= MAX_ATTRIBUTE_CONTINUATION_LINES {
                // Unterminated: nothing was proven, so drop it rather than
                // letting a half-read predicate decide the context.
                self.buffer = None;
                self.depth = 0;
                self.lines = 0;
            }
            return None;
        }

        if delta > 0 && code.contains('#') {
            self.buffer = Some(code.to_string());
            self.depth = delta;
            self.lines = 1;
            return None;
        }

        Some(Cow::Borrowed(code))
    }
}

/// Unclosed `[` in one line of resolved code.
fn bracket_delta(code: &str) -> i32 {
    code.chars().fold(0, |depth, ch| match ch {
        '[' => depth + 1,
        ']' => depth - 1,
        _ => depth,
    })
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PerfRegression {
    pub perf_regression_suspected: bool,
    pub suspected_files: Vec<PerfSuspect>,
    pub query_in_loop_count: usize,
    pub clone_collect_in_loop_count: usize,
    #[serde(default)]
    pub ignored_non_code_hits_count: usize,
    #[serde(default)]
    pub skipped_test_hits_count: usize,
}

/// Pack-only details. Adding fields to PerfRegression would break clients
/// that construct or destructure the public struct exhaustively.
#[derive(Debug, Default, Serialize)]
pub(crate) struct LoopEvidence {
    pub clone_collect_hits: Vec<LoopHit>,
    pub production_files_with_clone_collect: usize,
    pub test_files_with_clone_collect: usize,
    pub proximity_fallback_hunks: usize,
    pub proximity_fallback_files: Vec<String>,
}

#[derive(Debug, Serialize)]
pub(crate) struct LoopHit {
    pub file: String,
    pub new_line: usize,
    pub snippet: String,
    pub test_context: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PerfSuspect {
    pub file: String,
    #[serde(default)]
    pub reasons: Vec<String>,
    #[serde(default, alias = "is_test")]
    pub test_context_only: bool,
    #[serde(default)]
    pub mixed_context: bool,
}

/// Returns `true` if the path is a non-code file that should be skipped.
pub fn is_non_code_path(path: &str) -> bool {
    // Directory markers (boundary-aware: at start or after `/`)
    for prefix in NON_CODE_PREFIXES {
        if path.starts_with(prefix) || path.contains(&format!("/{prefix}")) {
            return true;
        }
    }

    // .env* files and extensionless non-code files
    let basename = path.rsplit('/').next().unwrap_or(path);
    if basename.starts_with(".env")
        || basename.starts_with(".git")
        || matches!(
            basename,
            "Makefile" | "Dockerfile" | "Rakefile" | "Justfile" | "LICENSE" | "CHANGELOG"
        )
    {
        return true;
    }

    // File extensions
    for ext in NON_CODE_EXTENSIONS {
        if path.ends_with(ext) {
            return true;
        }
    }

    false
}

/// Returns `true` if the path is a test/e2e file that should be skipped.
///
/// Delegates to the single canonical test-file taxonomy in `regression::tests`
/// so perf regression classification cannot drift from the rest of the codebase.
pub fn is_test_path(path: &str) -> bool {
    super::tests::is_test_file(path)
}

pub fn analyze(ctx: &RegressionContext) -> PerfRegression {
    analyze_with_evidence(ctx, None)
}

pub(crate) fn analyze_with_evidence(
    ctx: &RegressionContext,
    mut evidence: Option<&mut LoopEvidence>,
) -> PerfRegression {
    if let Some(details) = evidence.as_deref_mut() {
        *details = LoopEvidence::default();
    }
    let Some(ref patch) = ctx.patch_text else {
        return PerfRegression::default();
    };

    #[derive(Default)]
    struct FilePerfSignals {
        prod_reasons: Vec<String>,
        test_reasons: Vec<String>,
    }

    let mut file_reasons: HashMap<String, FilePerfSignals> = HashMap::new();
    let mut query_in_loop = 0usize;
    let mut clone_in_loop = 0usize;
    let mut production_files = HashSet::new();
    let mut test_files = HashSet::new();
    let mut ignored_non_code_files: HashSet<String> = HashSet::new();
    let mut skipped_test_files: HashSet<String> = HashSet::new();

    // Parse unified diff: track current file and hunks
    let mut current_file: Option<String> = None;

    for hunk in split_hunks(patch) {
        // A source line beginning with ++ is not a new file header. A new
        // section with no usable path must not inherit the previous file.
        if !hunk.starts_with("@@ ") {
            current_file = extract_file_from_hunk(&hunk);
        }

        let file = match current_file {
            Some(ref f) => f.clone(),
            None => continue,
        };

        // Skip non-code files entirely (count unique files, not hunks)
        if is_non_code_path(&file) {
            ignored_non_code_files.insert(file);
            continue;
        }

        let test_file = is_test_path(&file);
        if test_file {
            skipped_test_files.insert(file.clone());
            if evidence.is_none() {
                continue;
            }
        }

        // Only context and additions advance the target-side cursor.
        let mut lines = hunk.lines();
        let Some(mut next) = lines.next().and_then(parse_patch_new_start) else {
            continue;
        };
        let mut added_lines = Vec::new();
        let mut numbers = Vec::new();
        for line in lines {
            if let Some(code) = line.strip_prefix('+') {
                added_lines.push(code);
                numbers.push(next);
            } else if !line.starts_with(' ') {
                continue;
            }
            next = next.saturating_add(1);
        }

        // Per-added-line inline test context, aligned index-by-index with
        // `added_lines`, so each hit is classified by its own line.
        let test_context = added_line_test_context(&file, &hunk);

        // Rust is judged by real loop scope; other languages by proximity.
        // If a Rust hunk ends inside an open string literal (meaning it likely
        // began inside a multiline or raw string), fall back to proximity for
        // that hunk and disclose it in LoopEvidence.
        let (line_hits, used_proximity_fallback) = if file.ends_with(".rs") {
            match rust_scope_hits(&hunk) {
                Some(scoped) => (scoped, false),
                None => (proximity_hits(&added_lines), true),
            }
        } else {
            (proximity_hits(&added_lines), false)
        };
        if used_proximity_fallback && let Some(details) = evidence.as_deref_mut() {
            details.proximity_fallback_hunks += 1;
            if !details.proximity_fallback_files.contains(&file) {
                details.proximity_fallback_files.push(file.clone());
            }
        }
        let hits = classify_hits(&line_hits, &test_context, |i, offset, inline_test| {
            let Some(details) = evidence.as_deref_mut() else {
                return;
            };
            let test_context = test_file || inline_test;
            if test_context {
                test_files.insert(file.clone());
            } else {
                production_files.insert(file.clone());
            }
            let code: &str = &line_hits[i].text;
            let start = code[..offset]
                .char_indices()
                .rev()
                .nth(59)
                .map_or(0, |(pos, _)| pos);
            details.clone_collect_hits.push(LoopHit {
                file: file.clone(),
                new_line: numbers[i],
                snippet: code[start..].trim().chars().take(140).collect(),
                test_context,
            });
        });
        if test_file {
            continue;
        }

        if hits.query_prod || hits.query_test || hits.clone_prod || hits.clone_test {
            let reasons = file_reasons.entry(file.clone()).or_default();

            if hits.query_prod {
                query_in_loop += 1;
                push_reason(&mut reasons.prod_reasons, "query in loop");
            }
            if hits.query_test {
                push_reason(&mut reasons.test_reasons, "query in loop");
            }
            if hits.clone_prod {
                clone_in_loop += 1;
                push_reason(&mut reasons.prod_reasons, "clone/collect in loop");
            }
            if hits.clone_test {
                push_reason(&mut reasons.test_reasons, "clone/collect in loop");
            }
        }
    }

    let mut inline_test_only_hits = 0usize;

    // Build deduped suspects from the HashMap
    let mut suspects: Vec<PerfSuspect> = file_reasons
        .into_iter()
        .filter_map(|(file, reasons)| {
            let test_context_only =
                reasons.prod_reasons.is_empty() && !reasons.test_reasons.is_empty();
            let mixed_context =
                !reasons.prod_reasons.is_empty() && !reasons.test_reasons.is_empty();
            let signal_reasons = if reasons.prod_reasons.is_empty() {
                reasons.test_reasons
            } else {
                reasons.prod_reasons
            };

            if signal_reasons.is_empty() {
                return None;
            }

            if test_context_only {
                inline_test_only_hits += 1;
            }

            Some(PerfSuspect {
                file,
                reasons: signal_reasons,
                test_context_only,
                mixed_context,
            })
        })
        .collect();

    // Sort for deterministic output
    suspects.sort_by(|a, b| a.file.cmp(&b.file));
    let detected = suspects.iter().any(|suspect| !suspect.test_context_only);
    suspects.truncate(MAX_SUSPECTED_FILES);
    if let Some(details) = evidence {
        details.production_files_with_clone_collect = production_files.len();
        details.test_files_with_clone_collect = test_files.len();
        details.proximity_fallback_files.sort();
    }

    PerfRegression {
        perf_regression_suspected: detected,
        suspected_files: suspects,
        query_in_loop_count: query_in_loop,
        clone_collect_in_loop_count: clone_in_loop,
        ignored_non_code_hits_count: ignored_non_code_files.len(),
        skipped_test_hits_count: skipped_test_files.len() + inline_test_only_hits,
    }
}

/// Append `reason` unless it is already recorded.
fn push_reason(reasons: &mut Vec<String>, reason: &str) {
    if !reasons.iter().any(|r| r == reason) {
        reasons.push(reason.to_string());
    }
}

/// Loop hits of one hunk, split by the context of the hit itself.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct HunkHits {
    query_prod: bool,
    query_test: bool,
    clone_prod: bool,
    clone_test: bool,
}

/// The loop hits of one added line.
#[derive(Debug, Default)]
struct LineHits<'a> {
    query: bool,
    /// Byte offsets into `text` of each `clone()` / `collect()` in a loop.
    clones: Vec<usize>,
    /// What the offsets index and the evidence snippet is cut from.
    text: Cow<'a, str>,
}

/// Classify **each hit** as production or test context.
///
/// `test_context[i]` describes `lines[i]`. A hit counts as test context only when
/// **its own line** sits in test context; anything else — including a missing or
/// unknown classification — counts as production.
fn classify_hits(
    lines: &[LineHits<'_>],
    test_context: &[bool],
    mut record_clone: impl FnMut(usize, usize, bool),
) -> HunkHits {
    let mut hits = HunkHits::default();
    for (i, line) in lines.iter().enumerate() {
        let in_test = test_context.get(i).copied().unwrap_or(false);
        if line.query {
            hits.query_prod |= !in_test;
            hits.query_test |= in_test;
        }
        if !line.clones.is_empty() {
            hits.clone_prod |= !in_test;
            hits.clone_test |= in_test;
            for &offset in &line.clones {
                record_clone(i, offset, in_test);
            }
        }
    }
    hits
}

/// Non-Rust files: a hit counts when a loop line sits within
/// [`PROXIMITY_WINDOW`] added lines of it. One entry per added line.
fn proximity_hits<'a>(added_lines: &[&'a str]) -> Vec<LineHits<'a>> {
    let loop_lines: Vec<bool> = added_lines.iter().map(|line| is_loop_line(line)).collect();

    added_lines
        .iter()
        .enumerate()
        .map(|(i, &line)| {
            let start = i.saturating_sub(PROXIMITY_WINDOW);
            let end = (i + PROXIMITY_WINDOW + 1).min(loop_lines.len());
            let mut hits = LineHits {
                text: Cow::Borrowed(line),
                ..LineHits::default()
            };
            if loop_lines[start..end].contains(&true) {
                hits.query = QUERY_PATTERN.is_match(line);
                hits.clones = CLONE_COLLECT_PATTERN
                    .find_iter(line)
                    .map(|matched| matched.start())
                    .collect();
            }
            hits
        })
        .collect()
}

fn is_loop_line(line: &str) -> bool {
    EXPLICIT_LOOP_PATTERN.is_match(line) || ITERATOR_LOOP_PATTERN.is_match(line)
}

fn looks_like_closing_string_tail(trimmed: &str) -> bool {
    let Some(rest) = trimmed.strip_prefix('"') else {
        return false;
    };
    let hash_count = rest.bytes().take_while(|&b| b == b'#').count();
    let after = &rest[hash_count..];
    if hash_count > 0 && (after.is_empty() || after.starts_with(char::is_whitespace)) {
        return true;
    }
    after.starts_with([';', ')', ',', '.', ']', '}'])
}

/// Rust files: a hit counts when a loop encloses it. One entry per added line.
///
/// Context and added lines both build the scope — a loop header the patch did
/// not touch still encloses what it adds — while removed lines are not part of
/// the target state. Returns `None` when a string literal is still open at the
/// end of the hunk or a leading closing quote appears while no string is open
/// (likely because the hunk began inside a raw or multiline string), signaling
/// the caller to fall back to proximity and disclose it.
fn rust_scope_hits(hunk: &str) -> Option<Vec<LineHits<'_>>> {
    let mut scanner = SourceScanner::default();
    let mut scope = LoopScope::default();
    let mut hits: Vec<LineHits<'_>> = Vec::new();

    for line in hunk.lines().skip(1) {
        let is_added = line.starts_with('+');
        let Some(payload) = line.strip_prefix('+').or_else(|| line.strip_prefix(' ')) else {
            continue;
        };

        let was_in_literal = scanner.carries_literal();
        let (code, literals) = scanner.code_with_literal_spans(payload);
        if !was_in_literal
            && scanner.carries_literal()
            && looks_like_closing_string_tail(payload.trim_start())
        {
            return None;
        }
        let (query, clones) = {
            let masked = mask_literals(&code, &literals);
            // Any `*/` surviving SourceScanner outside literals and matched
            // `/* ... */` blocks closes a block comment opened above the hunk.
            let (scan_slice, offset_shift) = match masked.rfind("*/") {
                Some(end) => {
                    scope = LoopScope::default();
                    for earlier in &mut hits {
                        earlier.query = false;
                        earlier.clones.clear();
                    }
                    (&masked[end + 2..], end + 2)
                }
                None => (&*masked, 0),
            };
            let inside = scope.feed(scan_slice);
            if !is_added {
                continue;
            }
            let in_loop = |offset: usize| inside.binary_search(&offset).is_ok();
            let query = QUERY_PATTERN
                .find_iter(scan_slice)
                .any(|matched| in_loop(matched.start()));
            let clones: Vec<usize> = CLONE_COLLECT_PATTERN
                .find_iter(scan_slice)
                .map(|matched| offset_shift + matched.start())
                .filter(|&offset| in_loop(offset - offset_shift))
                .collect();
            (query, clones)
        };

        // The scanner only removes comments. When what it removed is a tail, the
        // offsets still index the line as written, so quote that; otherwise quote
        // the text the offsets actually index.
        let text = if payload.starts_with(&*code) {
            Cow::Borrowed(payload)
        } else {
            code
        };
        hits.push(LineHits {
            query,
            clones,
            text,
        });
    }

    if scanner.carries_literal() {
        return None;
    }
    Some(hits)
}

/// Overwrite literal contents, byte for byte, so that a brace, a keyword or a
/// `.clone()` typed inside a string is never read as code.
fn mask_literals<'a>(code: &'a str, literals: &[Range<usize>]) -> Cow<'a, str> {
    if literals.is_empty() {
        return Cow::Borrowed(code);
    }
    let mut bytes = code.as_bytes().to_vec();
    for span in literals {
        if let Some(literal) = bytes.get_mut(span.clone()) {
            literal.fill(b'"');
        }
    }
    Cow::Owned(String::from_utf8_lossy(&bytes).into_owned())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LoopKind {
    For,
    While,
    Loop,
}

/// A loop keyword whose body has not opened yet, with the delimiter depths it
/// was read at. Depths are compared, never required to be zero: a hunk may carry
/// delimiters that never close.
struct PendingLoop {
    kind: LoopKind,
    /// `for` waits for `in`, `while let` for `=`, so that a pattern brace or an
    /// `impl … for Type {` is not taken for the body.
    ready: bool,
    /// A block expression (`if`, `match`, `unsafe`, `async`, `const`, `try`,
    /// `else`, or bare `{ ... }` after `=`/`in`/operator) was seen in the
    /// header, so the claimed `{ ... }` may close before the real loop body
    /// `{` or an `else` branch.
    header_block_expr: bool,
    parens: usize,
    brackets: usize,
    braces: usize,
}

/// A `fn <name>` item declaration waiting for its body `{` or `;`.
struct PendingFn {
    parens: usize,
    brackets: usize,
    braces: usize,
}

enum BraceFrame {
    Other,
    /// A claimed loop header (or closure block body when `None`).
    Loop(Option<PendingLoop>),
    /// A nested `fn` item body whose statements do not execute in outer loops.
    Function,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Adapter {
    EveryBody,
    BlockBody,
}

#[derive(Clone, Copy)]
enum Closure {
    /// Waiting for a `|` that starts an argument.
    Awaiting,
    Parameters,
    /// Parameters closed; `returns` once a `->` was read.
    Head {
        returns: bool,
    },
    Done,
}

/// One open `(`.
struct Call {
    method: String,
    adapter: Option<Adapter>,
    closure: Closure,
    argument_start: bool,
    /// Everything left of this call's arguments runs once per element.
    per_element: bool,
    braces: usize,
}

/// Which loops enclose the current position of one hunk.
#[derive(Default)]
struct LoopScope {
    /// One entry per open `{`.
    braces: Vec<BraceFrame>,
    calls: Vec<Call>,
    brackets: usize,
    pending: Vec<PendingLoop>,
    pending_fns: Vec<PendingFn>,
    /// Claimed header block expression that just closed with `}`; re-armed for
    /// `else` or any following expression token until the real loop body `{`
    /// opens (dropped on `;` or closing `}`).
    just_closed_loop: Option<PendingLoop>,
    /// The last three tokens, newest first.
    recent: [String; 3],
    /// Method of the call closed last, the receiver of a chained `.method(`.
    closed_method: String,
}

impl LoopScope {
    /// Advance over one line of code and return the start offsets, ascending, of
    /// the tokens that lie inside a loop.
    fn feed(&mut self, code: &str) -> Vec<usize> {
        let is_word = |ch: char| ch.is_alphanumeric() || ch == '_';
        let mut inside = Vec::new();
        let mut chars = code.char_indices().peekable();

        while let Some((start, ch)) = chars.next() {
            if ch.is_whitespace() {
                continue;
            }
            let mut end = start + ch.len_utf8();
            if is_word(ch) {
                while let Some(&(index, next)) = chars.peek() {
                    if !is_word(next) {
                        break;
                    }
                    end = index + next.len_utf8();
                    chars.next();
                }
            }
            if self.in_loop() {
                inside.push(start);
            }
            self.step(&code[start..end], &code[end..]);
        }

        inside
    }

    fn in_loop(&self) -> bool {
        // Ignore outer loops while inside a nested `fn` item body.
        let fn_floor = self
            .braces
            .iter()
            .rposition(|frame| matches!(frame, BraceFrame::Function))
            .map_or(0, |index| index + 1);
        // A `while` condition is evaluated on every iteration; the iterator
        // expression of a `for` only once.
        self.braces[fn_floor..]
            .iter()
            .any(|frame| matches!(frame, BraceFrame::Loop(_)))
            || self
                .calls
                .iter()
                .any(|call| call.braces >= fn_floor && call.per_element)
            || self
                .pending
                .iter()
                .any(|header| header.kind == LoopKind::While && header.braces >= fn_floor)
    }

    fn step(&mut self, token: &str, rest: &str) {
        if let Some(mut header) = self.just_closed_loop.take() {
            if token == "else" {
                header.ready = true;
                header.header_block_expr = true;
                self.pending.push(header);
            } else if !matches!(token, ";" | "}") {
                header.ready = true;
                header.header_block_expr = false;
                self.pending.push(header);
            }
        }

        let opens_closure_body = self.step_closure(token, rest);

        match token {
            "for" if !rest.trim_start().starts_with('<') => self.expect_body(LoopKind::For, false),
            "while" => self.expect_body(LoopKind::While, true),
            "loop" => self.expect_body(LoopKind::Loop, true),
            "fn" if rest
                .trim_start()
                .starts_with(|ch: char| ch.is_alphabetic() || ch == '_') =>
            {
                self.pending_fns.push(PendingFn {
                    parens: self.calls.len(),
                    brackets: self.brackets,
                    braces: self.braces.len(),
                });
            }
            "let" if self.recent[0] == "while" => self.set_ready(LoopKind::While, false),
            "in" => self.set_ready(LoopKind::For, true),
            "if" | "match" | "unsafe" | "async" | "const" | "try" => {
                self.mark_header_block_expr();
            }
            "=" if !rest.starts_with(['=', '>'])
                && !matches!(
                    self.recent[0].as_str(),
                    "=" | "!" | "<" | ">" | "." | "+" | "-" | "*" | "/" | "%" | "&" | "|" | "^"
                ) =>
            {
                self.set_ready(LoopKind::While, true);
            }
            "{" => {
                if self.claim_fn_header() {
                    self.braces.push(BraceFrame::Function);
                } else if let Some(header) = self.claim_header() {
                    self.braces.push(BraceFrame::Loop(Some(header)));
                } else if opens_closure_body {
                    self.braces.push(BraceFrame::Loop(None));
                } else {
                    self.braces.push(BraceFrame::Other);
                }
            }
            "}" => {
                let closed = self.braces.pop();
                let depth = self.braces.len();
                self.pending.retain(|header| header.braces <= depth);
                self.pending_fns.retain(|decl| decl.braces <= depth);
                while self.calls.last().is_some_and(|call| call.braces > depth) {
                    self.calls.pop();
                }
                if let Some(BraceFrame::Loop(Some(header))) = closed
                    && header.header_block_expr
                    && header.braces == depth
                {
                    self.just_closed_loop = Some(header);
                }
            }
            "(" => self.open_call(),
            ")" => {
                if let Some(call) = self.calls.pop() {
                    self.closed_method = call.method;
                }
                let depth = self.calls.len();
                self.pending.retain(|header| header.parens <= depth);
                self.pending_fns.retain(|decl| decl.parens <= depth);
            }
            "[" => self.brackets += 1,
            "]" => self.brackets = self.brackets.saturating_sub(1),
            ";" => {
                let (parens, brackets, braces) =
                    (self.calls.len(), self.brackets, self.braces.len());
                self.pending.retain(|header| {
                    header.parens != parens
                        || header.brackets != brackets
                        || header.braces != braces
                });
                self.pending_fns.retain(|decl| {
                    decl.parens != parens || decl.brackets != brackets || decl.braces != braces
                });
            }
            _ => {}
        }

        self.recent.rotate_right(1);
        self.recent[0].clear();
        self.recent[0].push_str(token);
    }

    fn expect_body(&mut self, kind: LoopKind, ready: bool) {
        self.pending.push(PendingLoop {
            kind,
            ready,
            header_block_expr: false,
            parens: self.calls.len(),
            brackets: self.brackets,
            braces: self.braces.len(),
        });
    }

    /// Update the innermost header read at the current depth, if it is `kind`.
    fn set_ready(&mut self, kind: LoopKind, ready: bool) {
        let (parens, braces) = (self.calls.len(), self.braces.len());
        if let Some(header) = self
            .pending
            .iter_mut()
            .rev()
            .find(|header| header.parens == parens && header.braces == braces)
            && header.kind == kind
        {
            header.ready = ready;
        }
    }

    fn mark_header_block_expr(&mut self) {
        let (parens, brackets, braces) = (self.calls.len(), self.brackets, self.braces.len());
        if let Some(header) = self.pending.iter_mut().rev().find(|header| {
            header.ready
                && header.parens == parens
                && header.brackets == brackets
                && header.braces == braces
        }) {
            header.header_block_expr = true;
        }
    }

    fn claim_fn_header(&mut self) -> bool {
        let (parens, brackets, braces) = (self.calls.len(), self.brackets, self.braces.len());
        let Some(index) = self.pending_fns.iter().rposition(|decl| {
            decl.parens == parens && decl.brackets == brackets && decl.braces == braces
        }) else {
            return false;
        };
        self.pending_fns.remove(index);
        true
    }

    /// Return the pending loop header claimed by the `{` being read, if any.
    fn claim_header(&mut self) -> Option<PendingLoop> {
        let (parens, brackets, braces) = (self.calls.len(), self.brackets, self.braces.len());
        let index = self.pending.iter().rposition(|header| {
            header.ready
                && header.parens == parens
                && header.brackets == brackets
                && header.braces == braces
        })?;
        let mut header = self.pending.remove(index);
        if matches!(
            self.recent[0].as_str(),
            "in" | "="
                | "else"
                | "unsafe"
                | "async"
                | "const"
                | "try"
                | "+"
                | "-"
                | "*"
                | "/"
                | "%"
                | "&"
                | "|"
                | "^"
                | "!"
                | ","
        ) {
            header.header_block_expr = true;
        }
        Some(header)
    }

    fn open_call(&mut self) {
        let method = if self.recent[1] == "." {
            self.recent[0].clone()
        } else {
            String::new()
        };
        let name = method.as_str();
        let runs_at_most_once = matches!(name, "map" | "filter" | "inspect")
            && self.recent[2] == ")"
            && OPTION_PRODUCERS.contains(&self.closed_method.as_str());
        let adapter = if EACH_ADAPTERS.contains(&name) {
            Some(Adapter::EveryBody)
        } else if BLOCK_ADAPTERS.contains(&name) && !runs_at_most_once {
            Some(Adapter::BlockBody)
        } else {
            None
        };

        self.calls.push(Call {
            method,
            adapter,
            closure: Closure::Awaiting,
            argument_start: true,
            per_element: false,
            braces: self.braces.len(),
        });
    }

    /// Follow the closure argument of the innermost adapter call. Returns `true`
    /// when `token` is the `{` opening the block body of that closure.
    fn step_closure(&mut self, token: &str, rest: &str) -> bool {
        let depth = self.braces.len();
        let after_dash = self.recent[0] == "-";
        let Some(call) = self.calls.last_mut() else {
            return false;
        };
        let Some(adapter) = call.adapter else {
            return false;
        };
        // Braces inside the parameter pattern or an earlier argument.
        if call.braces != depth {
            return false;
        }

        match call.closure {
            Closure::Awaiting => {
                if token == "|" && call.argument_start {
                    call.closure = Closure::Parameters;
                    call.per_element = adapter == Adapter::EveryBody;
                } else {
                    call.argument_start = token == "," || (call.argument_start && token == "move");
                }
            }
            Closure::Parameters => {
                if token == "|" {
                    call.closure = Closure::Head { returns: false };
                }
            }
            Closure::Head { returns } => match token {
                "{" => {
                    call.closure = Closure::Done;
                    return true;
                }
                "-" if rest.starts_with('>') => call.closure = Closure::Head { returns: true },
                ">" if after_dash => {}
                "async" | "move" | "unsafe" => {}
                // The tokens of a declared return type.
                _ if returns => {}
                // Anything else starts an expression body.
                _ => call.closure = Closure::Done,
            },
            Closure::Done => {}
        }
        false
    }
}

/// Returns `true` for hunk lines that are diff bookkeeping rather than source.
fn is_diff_metadata_line(line: &str) -> bool {
    line.starts_with("@@")
        || line.starts_with("diff --git")
        || line.starts_with("--- a/")
        || line == "---"
        || line.starts_with("index ")
        || line.starts_with("similarity index ")
        || line.starts_with("rename ")
        || line.starts_with("copy ")
        || line.starts_with("new file mode ")
        || line.starts_with("deleted file mode ")
}

/// Map each added line of `hunk` to "is this line inside inline Rust test
/// context?", in the same order as the added-line vector used for detection.
///
/// A test-context marker (`#[cfg(test)]`, `mod tests`, `#[test]`, `#[rstest]`)
/// opens the context; it closes again once the braces opened after that marker
/// balance out. Lines *before* the marker stay production — that is the whole
/// point of per-hit classification: a hot path sharing a hunk with a trailing
/// test module is still production code.
///
/// Ambiguity resolves toward production: non-Rust files, unrecognised braces
/// and commented-out markers all leave the line classified as production.
///
/// Only the **target state** shapes the scope: added (`+`) and context (` `)
/// lines. Removed (`-`) lines describe the state being replaced and are ignored
/// wholesale — both for markers and for brace tracking. A `#[cfg(test)]` deleted
/// by the patch does not exist afterwards, and a renamed declaration whose old
/// and new lines both open a brace would otherwise leave the test scope
/// permanently open and mute every production hit below it.
fn added_line_test_context(file: &str, hunk: &str) -> Vec<bool> {
    let added_lines = hunk.lines().filter(|l| l.starts_with('+'));

    if !file.ends_with(".rs") {
        return added_lines.map(|_| false).collect();
    }

    let mut flags = Vec::new();
    let mut in_test = false;
    let mut depth: i32 = 0;
    let mut seen_open = false;
    // Bracket nesting of the annotated item's SIGNATURE, tracked only until its
    // body opens. A brace inside `(…)`, `[…]` or `<…>` is not the body.
    let mut sig_depth: i32 = 0;
    // Braces open INSIDE those brackets — a const argument (`Buffer<{1<2}>`) or
    // a destructured parameter (`Params(Req { field })`). Their contents are
    // expression or pattern text, where `<` and `>` are operators, so signature
    // tracking is frozen while one is open.
    let mut sig_block: i32 = 0;
    // Has the annotated item passed a top-level `=`? After one it states a
    // VALUE, so `<` and `>` there are operators too.
    let mut sig_initializes = false;
    // Unclosed `[` of an attribute being scanned, and whether the previous
    // character was the `#`/`#!` that opens one. Both persist across lines: an
    // attribute may wrap, and its braces are never the item's body.
    let mut attr_depth: i32 = 0;
    let mut attr_sigil = false;
    // Block comments and string literals span lines, so the reader is stateful
    // for this hunk. Hunks are not contiguous, and this function is called per
    // hunk, so the scanner starts clean here and is never carried past the
    // hunk boundary.
    let mut scanner = SourceScanner::default();
    // Attributes wrap across lines; the marker pattern needs the whole one.
    // Per hunk, like the scanner beside it.
    let mut attributes = AttributeAccumulator::default();

    for line in hunk.lines() {
        if is_diff_metadata_line(line) {
            continue;
        }

        // Removed lines are not part of the state this patch produces.
        if line.starts_with('-') {
            continue;
        }

        let is_added = line.starts_with('+');
        let payload = line
            .strip_prefix('+')
            .or_else(|| line.strip_prefix(' '))
            .unwrap_or(line);

        // Comments (whole-line, doc, trailing, or a `/* … */` still open from
        // an earlier line) are not code: neither their markers nor their braces
        // may move the scope. A commented-out line reduces to an empty slice
        // here, which is inert on both counts.
        let code = scanner.code_only(payload);
        let trimmed = code.trim();

        // A wrapped attribute is matched once, on the line that closes it;
        // while one is still open there is nothing complete to judge.
        let marker_text = attributes.feed(trimmed);

        // Only the outermost marker opens the context, so nested `#[test]`
        // attributes do not reset the enclosing `mod tests` brace tracking.
        if !in_test
            && marker_text
                .as_deref()
                .is_some_and(|text| INLINE_RUST_TEST_CONTEXT_PATTERN.is_match(text))
        {
            in_test = true;
            depth = 0;
            seen_open = false;
            sig_depth = 0;
            sig_block = 0;
            sig_initializes = false;
            attr_depth = 0;
            attr_sigil = false;
        }

        if is_added {
            flags.push(in_test);
        }

        if in_test {
            let mut prev = '\0';
            let mut chars = code.chars().peekable();
            while let Some(ch) = chars.next() {
                // An attribute's brackets are its own: `#[case(Case { id: 1 })]`
                // stacked under a test marker carries braces that belong to the
                // attribute, never to the annotated item. Letting them through
                // made the `{` a body opener and the `}` close the context on
                // the same line, so the test function below read as production
                // and its query-in-loop became a phantom regression. The depth
                // persists across lines because attributes wrap.
                if attr_depth > 0 {
                    match ch {
                        '[' => attr_depth += 1,
                        ']' => attr_depth -= 1,
                        _ => {}
                    }
                    prev = ch;
                    continue;
                }
                if ch == '[' && attr_sigil {
                    attr_depth = 1;
                    prev = ch;
                    continue;
                }
                // `#` opens an attribute sigil, `#!` an inner one; anything else
                // clears it, so a plain index `a[0]` is not mistaken for one.
                attr_sigil = ch == '#' || (attr_sigil && ch == '!');

                match ch {
                    '{' => {
                        depth += 1;
                        // Only a brace OUTSIDE the signature's brackets opens
                        // the body. `fn run() -> Buffer<{ LIMIT }>` and
                        // `fn run(Params(Req { field }): Params<Req>)` both
                        // balance a brace pair in type or pattern position,
                        // before any body exists; reading one as the opener made
                        // the very next line look like the item closing again,
                        // so the context ended at the signature and the whole
                        // test body was recorded as production.
                        seen_open |= sig_depth == 0;
                        // A brace that is NOT the body opener holds expression or
                        // pattern text, where `<` and `>` are operators.
                        if !seen_open {
                            sig_block += 1;
                        }
                    }
                    '}' => {
                        depth -= 1;
                        sig_block = (sig_block - 1).max(0);
                    }
                    // A top-level `=` ends the signature and starts a VALUE. The
                    // `<` after it is a comparison or a shift, never a generic
                    // opener, and counting one left `sig_depth` above zero — the
                    // very thing the `;` close tests — so a body-less item like
                    // `#[cfg(test)] const ENABLED: bool = 1<2;` could not end its
                    // own context and muted every production hit below it. Only a
                    // TOP-LEVEL `=` counts: inside brackets it states a default
                    // (`fn f<const N: usize = 4>`) or an associated type
                    // (`Iterator<Item = u8>`), and `==`, `=>` and the compound
                    // assignments are not initializers at all.
                    '=' if !seen_open
                        && sig_depth == 0
                        && sig_block == 0
                        && !matches!(chars.peek(), Some(&('=' | '>')))
                        && !"=!<>+-*/%&|^".contains(prev) =>
                    {
                        sig_initializes = true;
                    }
                    _ if !seen_open && sig_block == 0 => {
                        track_signature_brackets(ch, prev, sig_initializes, &mut sig_depth);
                    }
                    _ => {}
                }
                prev = ch;
            }
            if seen_open && depth <= 0 {
                in_test = false;
                depth = 0;
                seen_open = false;
                sig_depth = 0;
                sig_block = 0;
                sig_initializes = false;
            } else if !seen_open && sig_depth == 0 && ends_the_annotated_item(trimmed) {
                // Not every test item has a body. `#[cfg(test)] mod tests;` and
                // `#[cfg(test)] use crate::helper;` never open a brace, so the
                // "balanced again" close above could not fire and the context
                // stayed open over the rest of the hunk — every production loop
                // and query below it was recorded as test-only and vanished from
                // the signal. Such an item ends at its `;`, and so does the
                // context it opened. A `;` still inside the signature's brackets
                // (`fn f(x: [u8;\n N])`) is not that end.
                in_test = false;
                depth = 0;
                sig_depth = 0;
                sig_block = 0;
                sig_initializes = false;
            }
        }
    }

    flags
}

/// Advance the signature's bracket nesting by one character.
///
/// Called only before the annotated item's body opens, which is the one region
/// where `<` is reliably a generic opener rather than a comparison: signatures
/// do not compare. `->` is spelled with the same `>`, so a return arrow must not
/// be read as closing an angle bracket. The depth is clamped at zero because a
/// hunk may start mid-signature and hand the tracker a closer whose opener it
/// never saw; erring toward zero makes the next brace read as the body opener,
/// which ENDS the test context — a phantom perf signal costs a reviewer a
/// glance, while a context stuck open mutes real production code.
///
/// Braces in type or pattern position are rare but real: across the local
/// crates.io registry (59,974 files, 1,697,077 `fn` signatures) 1,191 signatures
/// carry one, 715 of them with the body opener on a later line — the shape that
/// actually breaks the tracker — and 59 of those signatures are test-annotated.
/// The dominant idiom is not the const generic `Buffer<{ LIMIT }>` but the
/// destructured extractor parameter, `fn handler(Parameters(Req { field }):
/// Parameters<Req>)`, as written by `rmcp`, `leptos` and `sqlx`.
fn track_signature_brackets(ch: char, prev: char, initializes: bool, sig_depth: &mut i32) {
    match ch {
        '(' | '[' => *sig_depth += 1,
        // A generic opener FOLLOWS the thing it parameterises — `Buffer<`,
        // `Vec<`, `fn f<`, `::<`. A `<` after whitespace is a comparison. That
        // spacing rule is a heuristic, not a boundary: it reads `Buffer<{ 1 < 2
        // }>` correctly and `Buffer<{1<2}>` — the same type, formatted compactly
        // — wrongly, because `<` after a digit looks exactly like `<` after an
        // identifier. The boundary is the caller's, which freezes this tracker
        // inside a const argument's braces. What survives here is the ordinary
        // signature, where a comparison cannot appear at all. Closers stay
        // unconditional (minus the `->` arrow) and the depth is clamped, so a
        // `<` this rule still misjudges can only end the context early, never
        // hold it open.
        //
        // The second boundary is the item's top-level `=`. After one the item
        // states a VALUE, so both angle characters are operators there — and a
        // counted comparison in a body-less initializer
        // (`#[cfg(test)] const ENABLED: bool = 1<2;`) left the depth above zero,
        // which is precisely what the `;` close tests, so the item could not end
        // its own context and muted every production hit below it.
        '<' if !initializes
            && (prev.is_alphanumeric() || prev == '_' || prev == '>' || prev == ':') =>
        {
            *sig_depth += 1;
        }
        '>' if prev == '-' || initializes => {}
        ')' | ']' | '>' => *sig_depth = (*sig_depth - 1).max(0),
        _ => {}
    }
}

/// Does this line finish a body-less item that a test marker annotated?
///
/// Only meaningful while the marker's item has not opened a brace: attributes
/// stack above their item, so a line that is nothing but attributes is not it
/// yet, and a line that opens a body is handled by the brace tracker instead.
fn ends_the_annotated_item(trimmed: &str) -> bool {
    let item = item_after_attributes(trimmed);
    !item.is_empty() && item.ends_with(';')
}

/// The line with any leading `#[…]` attributes removed.
///
/// `#[cfg(test)] mod tests;` states the marker and the item it annotates on one
/// line, so the item cannot be found by looking at how the line starts.
fn item_after_attributes(trimmed: &str) -> &str {
    let mut rest = trimmed;
    while rest.starts_with("#[") {
        let mut depth = 0usize;
        let mut end = None;
        for (index, ch) in rest.char_indices() {
            match ch {
                '[' => depth += 1,
                ']' => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(index + ch.len_utf8());
                        break;
                    }
                }
                _ => {}
            }
        }
        // An attribute whose `]` is on a later line annotates nothing here.
        let Some(end) = end else { return "" };
        rest = rest[end..].trim_start();
    }
    rest
}

/// Split patch text into hunks (each starting with @@ or diff --git).
fn split_hunks(patch: &str) -> Vec<String> {
    let mut hunks = Vec::new();
    let mut current = String::new();

    for line in patch.lines() {
        if (line.starts_with("@@ ") || line.starts_with("diff --git")) && !current.is_empty() {
            hunks.push(std::mem::take(&mut current));
        }
        current.push_str(line);
        current.push('\n');
    }
    if !current.is_empty() {
        hunks.push(current);
    }
    hunks
}

/// Extract filename from a diff --git or +++ header.
fn extract_file_from_hunk(hunk: &str) -> Option<String> {
    let target = hunk.lines().find_map(parse_diff_git_target_path);
    if let Some(header) = hunk.lines().find(|line| line.starts_with("+++ ")) {
        return parse_plus_header_path(header, target.as_deref());
    }
    target
}

#[cfg(test)]
mod perf_tests {
    use super::*;

    #[test]
    fn quoted_file_and_plus_prefixed_code_keep_their_own_evidence() {
        let patch = r#"diff --git a/other.rs b/other.rs
@@ -1 +1 @@
+unrelated();
diff --git "a/src/line\nbreak.rs" "b/src/line\nbreak.rs"
--- "a/src/line\nbreak.rs"
+++ "b/src/line\nbreak.rs"
@@ -1 +8,5 @@
 previous();
+for value in values {
+++ b/other.rs
+++value.clone();
+value.clone();
"#;
        let mut evidence = LoopEvidence::default();
        let ctx = RegressionContext {
            patch_text: Some(patch.into()),
            ..Default::default()
        };
        let perf = analyze_with_evidence(&ctx, Some(&mut evidence));
        assert_eq!(perf.clone_collect_in_loop_count, 1);
        assert_eq!(evidence.clone_collect_hits.len(), 2);
        let hits = &evidence.clone_collect_hits;
        assert_eq!(hits[0].file, "src/line\nbreak.rs");
        assert_eq!((hits[0].new_line, hits[1].new_line), (11, 12));
        assert_eq!(hits[0].snippet, "++value.clone();");
    }

    #[test]
    fn production_evidence_survives_the_suspect_display_limit() {
        let mut patch = String::new();
        for i in 0..MAX_SUSPECTED_FILES {
            patch.push_str(&format!(
                "diff --git a/a{i}.rs b/a{i}.rs\n@@ -0,0 +1,2 @@\n+#[test]\n+fn case() {{ for v in vs {{ use_it(v.clone()); }} }}\n"
            ));
        }
        patch.push_str(
            "diff --git a/z.rs b/z.rs\n@@ -0,0 +1 @@\n+for v in vs { use_it(v.clone()); }\n",
        );
        let mut evidence = LoopEvidence::default();
        let ctx = RegressionContext {
            patch_text: Some(patch),
            ..Default::default()
        };
        let perf = analyze_with_evidence(&ctx, Some(&mut evidence));
        assert!(perf.perf_regression_suspected);
        assert_eq!(perf.suspected_files.len(), MAX_SUSPECTED_FILES);
        assert_eq!(evidence.production_files_with_clone_collect, 1);
        assert_eq!(evidence.test_files_with_clone_collect, MAX_SUSPECTED_FILES);
    }

    #[test]
    fn test_is_non_code_path_docs() {
        assert!(is_non_code_path("docs/README.md"));
        assert!(is_non_code_path("doc/api.md"));
        assert!(is_non_code_path("docs/guide/setup.html"));
    }

    #[test]
    fn test_is_non_code_path_scripts() {
        assert!(is_non_code_path("scripts/deploy.sh"));
        assert!(is_non_code_path("script/migrate.py"));
    }

    #[test]
    fn test_is_non_code_path_env() {
        assert!(is_non_code_path(".env"));
        assert!(is_non_code_path(".env.local"));
        assert!(is_non_code_path(".env.production"));
    }

    #[test]
    fn test_is_non_code_path_extensions() {
        assert!(is_non_code_path("README.md"));
        assert!(is_non_code_path("config.yml"));
        assert!(is_non_code_path("data.json"));
        assert!(is_non_code_path("style.css"));
        assert!(is_non_code_path("icon.svg"));
        assert!(is_non_code_path("logo.png"));
        assert!(is_non_code_path("photo.jpg"));
        assert!(is_non_code_path("settings.toml"));
        assert!(is_non_code_path("notes.txt"));
        assert!(is_non_code_path("page.html"));
        assert!(is_non_code_path("theme.scss"));
        assert!(is_non_code_path("config.yaml"));
    }

    #[test]
    fn test_is_non_code_path_code_files() {
        assert!(!is_non_code_path("src/main.rs"));
        assert!(!is_non_code_path("src/lib.rs"));
        assert!(!is_non_code_path("handler.ts"));
        assert!(!is_non_code_path("app.py"));
        // Makefile/Dockerfile are non-code for perf scanning purposes
        assert!(is_non_code_path("Makefile"));
        assert!(is_non_code_path("Dockerfile"));
    }

    #[test]
    fn test_non_code_files_ignored() {
        let patch = r#"diff --git a/docs/perf.md b/docs/perf.md
+++ b/docs/perf.md
@@ -1,3 +1,5 @@
+for item in items {
+    db.execute(query);
+}
diff --git a/src/handler.rs b/src/handler.rs
+++ b/src/handler.rs
@@ -10,3 +10,6 @@
+for user in users {
+    let result = db.query("SELECT * FROM orders");
+}
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert_eq!(result.query_in_loop_count, 1, "only code file should count");
        assert_eq!(result.ignored_non_code_hits_count, 1);
        assert_eq!(result.suspected_files.len(), 1);
        assert_eq!(result.suspected_files[0].file, "src/handler.rs");
    }

    #[test]
    fn test_dedupe_reasons_same_file() {
        // A file that triggers both query-in-loop AND clone/collect-in-loop
        let patch = r#"diff --git a/src/process.rs b/src/process.rs
+++ b/src/process.rs
@@ -5,3 +5,7 @@
+for item in items.iter() {
+    let r = db.query("SELECT 1");
+    let cloned = item.clone();
+    let v: Vec<_> = data.iter().collect();
+}
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert_eq!(
            result.suspected_files.len(),
            1,
            "same file should be deduped"
        );
        assert_eq!(result.suspected_files[0].file, "src/process.rs");
        assert_eq!(result.suspected_files[0].reasons.len(), 2);
        assert!(
            result.suspected_files[0]
                .reasons
                .contains(&"query in loop".to_string())
        );
        assert!(
            result.suspected_files[0]
                .reasons
                .contains(&"clone/collect in loop".to_string())
        );
    }

    #[test]
    fn test_env_file_ignored() {
        let patch = r#"diff --git a/.env.local b/.env.local
+++ b/.env.local
@@ -1,1 +1,3 @@
+for x in items.iter() {
+    db.execute(q);
+}
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(!result.perf_regression_suspected);
        assert_eq!(result.ignored_non_code_hits_count, 1);
        assert!(result.suspected_files.is_empty());
    }

    #[test]
    fn test_script_dir_ignored() {
        let patch = r#"diff --git a/scripts/bench.py b/scripts/bench.py
+++ b/scripts/bench.py
@@ -1,1 +1,3 @@
+for x in items:
+    db.execute(query)
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(!result.perf_regression_suspected);
        assert_eq!(result.ignored_non_code_hits_count, 1);
    }

    #[test]
    fn test_empty_patch() {
        let ctx = RegressionContext {
            patch_text: None,
            ..Default::default()
        };
        let result = analyze(&ctx);
        assert!(!result.perf_regression_suspected);
        assert_eq!(result.ignored_non_code_hits_count, 0);
    }

    // ---- is_test_path tests ----

    #[test]
    fn test_is_test_path_e2e_fixture() {
        assert!(is_test_path("e2e/fixtures/ensureRailData.ts"));
    }

    #[test]
    fn test_is_test_path_jest_test_file() {
        assert!(is_test_path(
            "src/hooks/__tests__/useTranscriptDock.test.ts"
        ));
    }

    #[test]
    fn test_is_test_path_regular_code_not_test() {
        assert!(!is_test_path("src/hooks/useTranscriptDock.ts"));
    }

    #[test]
    fn test_is_test_path_various() {
        // Directory patterns
        assert!(is_test_path("tests/unit/handler.rs"));
        assert!(is_test_path("test/helpers.ts"));
        assert!(is_test_path("src/__tests__/App.test.tsx"));
        assert!(is_test_path("e2e/login.spec.ts"));
        assert!(is_test_path("spec/models/user_spec.rb"));

        // Basename patterns
        assert!(is_test_path("src/handler_test.go"));
        assert!(is_test_path("src/handler.test.ts"));
        assert!(is_test_path("src/handler_spec.rb"));
        assert!(is_test_path("src/handler.spec.ts"));
        assert!(is_test_path("test_handler.py"));
        assert!(is_test_path("lib/test_utils.py"));

        // Stem exactly test/tests
        assert!(is_test_path("test.rs"));
        assert!(is_test_path("tests.py"));

        // NOT test paths
        assert!(!is_test_path("src/main.rs"));
        assert!(!is_test_path("src/testing/utils.ts"));
        assert!(!is_test_path("src/contest.rs"));
        assert!(!is_test_path("src/attest.py"));
    }

    #[test]
    fn test_test_files_skipped_in_analyze() {
        let patch = r#"diff --git a/e2e/fixtures/ensureRailData.ts b/e2e/fixtures/ensureRailData.ts
+++ b/e2e/fixtures/ensureRailData.ts
@@ -1,1 +1,4 @@
+for (const item of items) {
+    await db.execute(query);
+}
diff --git a/src/hooks/__tests__/useTranscriptDock.test.ts b/src/hooks/__tests__/useTranscriptDock.test.ts
+++ b/src/hooks/__tests__/useTranscriptDock.test.ts
@@ -1,1 +1,4 @@
+for (const x of list) {
+    const r = await api.fetch(url);
+}
diff --git a/tests/integration/db_test.rs b/tests/integration/db_test.rs
+++ b/tests/integration/db_test.rs
@@ -1,1 +1,4 @@
+for item in items.iter() {
+    db.query("SELECT 1");
+}
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(
            !result.perf_regression_suspected,
            "all hits are test files, should not flag"
        );
        assert_eq!(result.query_in_loop_count, 0);
        assert_eq!(result.clone_collect_in_loop_count, 0);
        assert_eq!(result.skipped_test_hits_count, 3);
        assert!(result.suspected_files.is_empty());
    }

    #[test]
    fn test_mixed_test_and_code_files() {
        let patch = r#"diff --git a/src/handler.rs b/src/handler.rs
+++ b/src/handler.rs
@@ -10,3 +10,6 @@
+for user in users {
+    let result = db.query("SELECT * FROM orders");
+}
diff --git a/tests/handler_test.rs b/tests/handler_test.rs
+++ b/tests/handler_test.rs
@@ -1,1 +1,4 @@
+for user in users {
+    let result = db.query("SELECT * FROM orders");
+}
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(result.perf_regression_suspected);
        assert_eq!(
            result.query_in_loop_count, 1,
            "only the code file should count"
        );
        assert_eq!(result.skipped_test_hits_count, 1);
        assert_eq!(result.suspected_files.len(), 1);
        assert_eq!(result.suspected_files[0].file, "src/handler.rs");
    }

    #[test]
    fn test_iterator_map_chain_does_not_flag_clone_collect_in_loop() {
        let patch = r#"diff --git a/src/search.rs b/src/search.rs
+++ b/src/search.rs
@@ -10,3 +10,4 @@
+let names: Vec<_> = users.iter().map(|user| user.name.clone()).collect();
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(
            !result.perf_regression_suspected,
            "plain iterator chains should not be reported as loop regressions"
        );
        assert_eq!(result.clone_collect_in_loop_count, 0);
        assert_eq!(result.query_in_loop_count, 0);
        assert!(result.suspected_files.is_empty());
    }

    #[test]
    fn test_inline_rust_test_context_is_marked_without_perf_regression() {
        let patch = r#"diff --git a/src/portal.rs b/src/portal.rs
+++ b/src/portal.rs
@@ -20,3 +20,10 @@
 #[cfg(test)]
 mod tests {
+    #[test]
+    fn portal_roundtrip() {
+        for user in users.iter() {
+            let ids: Vec<_> = values.iter().collect();
+            db.query("SELECT 1");
+        }
+    }
 }
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(!result.perf_regression_suspected);
        assert_eq!(result.query_in_loop_count, 0);
        assert_eq!(result.clone_collect_in_loop_count, 0);
        assert_eq!(result.skipped_test_hits_count, 1);
        assert_eq!(result.suspected_files.len(), 1);
        assert!(result.suspected_files[0].test_context_only);
        assert!(!result.suspected_files[0].mixed_context);
    }

    #[test]
    fn a_not_test_cfg_is_production_context() {
        // `#[cfg(not(test))]` is the exact OPPOSITE of test context: the item
        // exists in every build EXCEPT the test one. Matching the bare token
        // `test` anywhere inside the predicate read it as test context and muted
        // a production query-in-loop entirely.
        let patch = r#"diff --git a/src/portal.rs b/src/portal.rs
+++ b/src/portal.rs
@@ -20,3 +20,10 @@
+#[cfg(not(test))]
+fn refresh(users: &[User]) {
+    for user in users.iter() {
+        db.query("SELECT 1");
+    }
+}
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(
            result.perf_regression_suspected,
            "code excluded from the test build is production code"
        );
        assert_eq!(result.query_in_loop_count, 1);
        assert!(!result.suspected_files[0].test_context_only);
    }

    #[test]
    fn a_cfg_that_only_may_be_test_is_production_context() {
        // `#[cfg(any(test, feature = "bench"))]` compiles into a non-test build
        // whenever the feature is on, so it is not PROVABLY test-only. The
        // tolerated direction is a production finding for test code — one extra
        // row a reader can dismiss — never a production hit silently dropped.
        let patch = r#"diff --git a/src/portal.rs b/src/portal.rs
+++ b/src/portal.rs
@@ -20,3 +20,10 @@
+#[cfg(any(test, feature = "bench"))]
+fn refresh(users: &[User]) {
+    for user in users.iter() {
+        db.query("SELECT 1");
+    }
+}
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(
            result.perf_regression_suspected,
            "a cfg that may compile outside the test build is production"
        );
        assert_eq!(result.query_in_loop_count, 1);
        assert!(!result.suspected_files[0].test_context_only);
    }

    #[test]
    fn a_feature_named_after_test_is_production_context() {
        // `#[cfg(feature = "__internal-test")]` states a FEATURE whose name
        // happens to contain `test`. It compiles into an ordinary build.
        let patch = r#"diff --git a/src/portal.rs b/src/portal.rs
+++ b/src/portal.rs
@@ -20,3 +20,10 @@
+#[cfg(feature = "__internal-test")]
+fn refresh(users: &[User]) {
+    for user in users.iter() {
+        db.query("SELECT 1");
+    }
+}
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(result.perf_regression_suspected);
        assert_eq!(result.query_in_loop_count, 1);
        assert!(!result.suspected_files[0].test_context_only);
    }

    #[test]
    fn an_all_test_cfg_is_still_test_context() {
        // The narrowing must not swallow the shape it is allowed to keep:
        // `all(test, …)` cannot hold unless `test` does, so it is provably
        // test-only and stays muted. 6.76% of the registry's cfg-test gates are
        // written this way.
        let patch = r#"diff --git a/src/portal.rs b/src/portal.rs
+++ b/src/portal.rs
@@ -20,3 +20,10 @@
+#[cfg(all(test, feature = "std"))]
+fn refresh(users: &[User]) {
+    for user in users.iter() {
+        db.query("SELECT 1");
+    }
+}
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(!result.perf_regression_suspected);
        assert_eq!(result.query_in_loop_count, 0);
        assert!(result.suspected_files[0].test_context_only);
    }

    #[test]
    fn an_all_cfg_proves_test_context_whatever_the_operand_order() {
        // `all` is commutative, so `all(feature = "bench", test)` holds exactly
        // when `all(test, feature = "bench")` does. Reading only the FIRST
        // operand made the same predicate test context or production depending
        // on how it happened to be written, and the second spelling produced a
        // phantom production finding.
        let patch = r#"diff --git a/src/portal.rs b/src/portal.rs
+++ b/src/portal.rs
@@ -20,3 +20,10 @@
+#[cfg(all(feature = "bench", test))]
+fn refresh(users: &[User]) {
+    for user in users.iter() {
+        db.query("SELECT 1");
+    }
+}
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(!result.perf_regression_suspected);
        assert_eq!(result.query_in_loop_count, 0);
        assert!(result.suspected_files[0].test_context_only);
    }

    #[test]
    fn a_nested_not_test_inside_all_is_production_context() {
        // The operand has to be a DIRECT one. `all(feature = "x", not(test))`
        // compiles in every build except the test one, so the bare token `test`
        // inside it proves the opposite of test context — muting the hits under
        // it would delete a production finding nobody ever sees.
        let patch = r#"diff --git a/src/portal.rs b/src/portal.rs
+++ b/src/portal.rs
@@ -20,3 +20,10 @@
+#[cfg(all(feature = "x", not(test)))]
+fn refresh(users: &[User]) {
+    for user in users.iter() {
+        db.query("SELECT 1");
+    }
+}
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(!result.suspected_files[0].test_context_only);
    }

    #[test]
    fn a_feature_named_after_test_inside_all_is_production_context() {
        // The widened alternative scans the whole operand list, so it must not
        // start matching `test` inside a feature NAME. `all(unix, feature =
        // "test-utils")` states no `test` operand at all.
        let patch = r#"diff --git a/src/portal.rs b/src/portal.rs
+++ b/src/portal.rs
@@ -20,3 +20,10 @@
+#[cfg(all(unix, feature = "test-utils"))]
+fn refresh(users: &[User]) {
+    for user in users.iter() {
+        db.query("SELECT 1");
+    }
+}
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(!result.suspected_files[0].test_context_only);
    }

    #[test]
    fn a_multiline_cfg_attribute_still_opens_test_context() {
        // rustfmt wraps a long predicate, and the marker regex runs per
        // physical line, so no line ever carried the whole attribute: a
        // test-only helper read as production and its query-in-loop surfaced as
        // a phantom regression.
        let patch = r#"diff --git a/src/portal.rs b/src/portal.rs
+++ b/src/portal.rs
@@ -20,3 +20,12 @@
+#[cfg(all(
+    feature = "bench",
+    test
+))]
+fn refresh(users: &[User]) {
+    for user in users.iter() {
+        db.query("SELECT 1");
+    }
+}
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(!result.perf_regression_suspected);
        assert_eq!(result.query_in_loop_count, 0);
        assert!(result.suspected_files[0].test_context_only);
    }

    #[test]
    fn a_multiline_not_test_cfg_is_still_production_context() {
        // The accumulation must not turn the predicate into a bag of tokens:
        // wrapped across lines, `not(test)` still proves the opposite of test
        // context, and muting the hits under it would delete a production
        // finding nobody ever sees.
        let patch = r#"diff --git a/src/portal.rs b/src/portal.rs
+++ b/src/portal.rs
@@ -20,3 +20,12 @@
+#[cfg(not(
+    test
+))]
+fn refresh(users: &[User]) {
+    for user in users.iter() {
+        db.query("SELECT 1");
+    }
+}
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(!result.suspected_files[0].test_context_only);
    }

    #[test]
    fn a_multiline_any_test_cfg_is_still_production_context() {
        // The other unproven shape, wrapped: `any(test, …)` compiles outside the
        // test build whenever the other operand holds.
        let patch = r#"diff --git a/src/portal.rs b/src/portal.rs
+++ b/src/portal.rs
@@ -20,3 +20,12 @@
+#[cfg(any(
+    test,
+    feature = "bench"
+))]
+fn refresh(users: &[User]) {
+    for user in users.iter() {
+        db.query("SELECT 1");
+    }
+}
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(!result.suspected_files[0].test_context_only);
    }

    #[test]
    fn an_unterminated_attribute_does_not_swallow_the_rest_of_the_hunk() {
        // The accumulator is bounded. A `#[` that never closes — a truncated
        // hunk, a macro fragment — must not keep eating lines and silence
        // everything after it.
        let mut patch = String::from(
            "diff --git a/src/portal.rs b/src/portal.rs\n+++ b/src/portal.rs\n@@ -20,3 +20,40 @@\n+#[cfg(all(\n",
        );
        for _ in 0..MAX_ATTRIBUTE_CONTINUATION_LINES + 2 {
            patch.push_str("+    feature = \"x\",\n");
        }
        patch.push_str("+fn refresh(users: &[User]) {\n");
        patch.push_str("+    for user in users.iter() {\n");
        patch.push_str("+        db.query(\"SELECT 1\");\n");
        patch.push_str("+    }\n");
        patch.push_str("+}\n");

        let ctx = RegressionContext {
            patch_text: Some(patch),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(
            !result.suspected_files[0].test_context_only,
            "an unterminated attribute proves nothing and must not mute the hit"
        );
    }

    /// Build a patch that stacks `attr` under `#[rstest]` over a test function
    /// whose body holds a query in a loop.
    fn stacked_attribute_patch(attr: &str) -> String {
        format!(
            "diff --git a/src/portal.rs b/src/portal.rs\n+++ b/src/portal.rs\n@@ -20,3 +20,12 @@\n+#[rstest]\n+{attr}\n+fn checks(#[case] c: Case) {{\n+    for user in c.users.iter() {{\n+        db.query(\"SELECT 1\");\n+    }}\n+}}\n"
        )
    }

    #[test]
    fn braces_inside_a_stacked_attribute_do_not_open_the_item_body() {
        // An attribute's braces belong to the attribute, never to the annotated
        // item. `#[case(Case { id: 1 })]` alone is safe only because the `[` and
        // `(` hold the signature depth above zero; two clamping `>` comparisons
        // drive it back to zero first, and then the attribute's `{` was read as
        // the body opener and its `}` closed the test context on the same line.
        // The rstest function below was classified as production and its
        // query-in-loop surfaced as a phantom regression.
        for attr in [
            "#[case(1 > 0, 2 > 1, Case { id: 1 })]",
            "#[case(a > b, c > d, e > f, Case { id: 1 })]",
        ] {
            let ctx = RegressionContext {
                patch_text: Some(stacked_attribute_patch(attr)),
                ..Default::default()
            };

            let result = analyze(&ctx);
            assert!(
                result.suspected_files[0].test_context_only,
                "the rstest function is test context: {attr}"
            );
            assert!(!result.perf_regression_suspected, "{attr}");
            assert_eq!(result.query_in_loop_count, 0, "{attr}");
        }
    }

    #[test]
    fn ordinary_stacked_attributes_keep_their_test_context() {
        // The shapes that already worked must keep working: the fix must not
        // buy the case above by loosening the signature tracking.
        for attr in [
            "#[case(Case { id: 1 })]",
            "#[case::first(Case { id: 1 })]",
            "#[case(Case { id: 1 }, Other { id: 2 })]",
            "#[case(Case::<u8> { id: 1 })]",
            "#[should_panic(expected = \"Case { id: 1 }\")]",
            "#[values(Cfg { a: 1 })]",
        ] {
            let ctx = RegressionContext {
                patch_text: Some(stacked_attribute_patch(attr)),
                ..Default::default()
            };

            let result = analyze(&ctx);
            assert!(result.suspected_files[0].test_context_only, "{attr}");
        }
    }

    #[test]
    fn an_attribute_does_not_hide_the_real_body_brace() {
        // The other direction: skipping an attribute's brackets must not also
        // skip the item's own body. A production function carrying an attribute
        // with braces still ends its (absent) test context exactly where it did,
        // so the hit inside it stays visible.
        let patch = r#"diff --git a/src/portal.rs b/src/portal.rs
+++ b/src/portal.rs
@@ -20,3 +20,14 @@
+#[cfg(test)]
+fn helper() {
+    let _ = 1;
+}
+
+#[instrument(fields(ctx = Ctx { id: 1 }))]
+fn refresh(users: &[User]) {
+    for user in users.iter() {
+        db.query("SELECT 1");
+    }
+}
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(
            !result.suspected_files[0].test_context_only,
            "the production function after the test helper is not test context"
        );
    }

    #[test]
    fn test_inline_test_context_does_not_pollute_prod_perf_reasons() {
        let patch = r#"diff --git a/src/portal.rs b/src/portal.rs
+++ b/src/portal.rs
@@ -10,3 +10,6 @@
+for user in users.iter() {
+    db.query("SELECT 1");
+}
@@ -40,3 +43,9 @@
 #[cfg(test)]
 mod tests {
+    #[test]
+    fn portal_roundtrip() {
+        for user in users.iter() {
+            let ids: Vec<_> = values.iter().collect();
+        }
+    }
 }
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(result.perf_regression_suspected);
        assert_eq!(result.query_in_loop_count, 1);
        assert_eq!(result.clone_collect_in_loop_count, 0);
        assert_eq!(result.suspected_files.len(), 1);
        assert!(!result.suspected_files[0].test_context_only);
        assert!(result.suspected_files[0].mixed_context);
        assert_eq!(
            result.suspected_files[0].reasons,
            vec!["query in loop".to_string()]
        );
    }

    // ---- per-hit (not per-hunk) test-context classification ----

    #[test]
    fn test_prod_hit_in_mixed_hunk_is_not_muted_by_trailing_test_module() {
        // Single hunk: production hot path first, test module afterwards.
        // Per-hunk classification marked the whole hunk as test context and
        // hid the production signal entirely.
        let patch = r#"diff --git a/src/auth.rs b/src/auth.rs
+++ b/src/auth.rs
@@ -10,4 +10,18 @@
+for candidate in candidates.iter() {
+    let stored = db.query("SELECT hash FROM users WHERE id = ?");
+    argon2.verify_password(password, &stored)?;
+}

 #[cfg(test)]
 mod tests {
+    #[test]
+    fn verify_roundtrip() {
+        for candidate in candidates.iter() {
+            let ids: Vec<_> = candidate.ids.iter().collect();
+        }
+    }
 }
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(
            result.perf_regression_suspected,
            "production hot path sharing a hunk with a test module must stay a signal"
        );
        assert_eq!(result.query_in_loop_count, 1);
        assert_eq!(result.suspected_files.len(), 1);
        assert_eq!(result.suspected_files[0].file, "src/auth.rs");
        assert!(!result.suspected_files[0].test_context_only);
        assert!(result.suspected_files[0].mixed_context);
        assert_eq!(
            result.suspected_files[0].reasons,
            vec!["query in loop".to_string()]
        );
    }

    #[test]
    fn test_prod_hit_after_closed_test_module_in_same_hunk_is_prod() {
        let patch = r#"diff --git a/src/auth.rs b/src/auth.rs
+++ b/src/auth.rs
@@ -10,4 +10,20 @@
 #[cfg(test)]
 mod tests {
+    #[test]
+    fn roundtrip() {
+        for candidate in candidates.iter() {
+            let ids: Vec<_> = candidate.ids.iter().collect();
+        }
+    }
 }
+
+pub fn verify_all(candidates: &[Candidate]) {
+    for candidate in candidates.iter() {
+        let stored = db.query("SELECT hash FROM users WHERE id = ?");
+    }
+}
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(
            result.perf_regression_suspected,
            "code after the test module closes is production again"
        );
        assert_eq!(result.query_in_loop_count, 1);
        assert!(!result.suspected_files[0].test_context_only);
        assert!(result.suspected_files[0].mixed_context);
    }

    #[test]
    fn test_commented_test_marker_does_not_mute_prod_hit() {
        let patch = r#"diff --git a/src/auth.rs b/src/auth.rs
+++ b/src/auth.rs
@@ -10,4 +10,8 @@
+// covered by #[cfg(test)] mod tests below
+for candidate in candidates.iter() {
+    let stored = db.query("SELECT hash FROM users WHERE id = ?");
+}
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(
            result.perf_regression_suspected,
            "a comment mentioning test attributes is not test context"
        );
        assert_eq!(result.query_in_loop_count, 1);
        assert!(!result.suspected_files[0].test_context_only);
    }

    #[test]
    fn test_same_reason_in_both_contexts_counts_once_as_prod() {
        let patch = r#"diff --git a/src/auth.rs b/src/auth.rs
+++ b/src/auth.rs
@@ -10,4 +10,18 @@
+for candidate in candidates.iter() {
+    let stored = db.query("SELECT hash FROM users WHERE id = ?");
+}

 #[cfg(test)]
 mod tests {
+    #[test]
+    fn roundtrip() {
+        for candidate in candidates.iter() {
+            let stored = db.query("SELECT 1");
+        }
+    }
 }
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(result.perf_regression_suspected);
        assert_eq!(
            result.query_in_loop_count, 1,
            "the test-context hit must not inflate the production counter"
        );
        assert!(!result.suspected_files[0].test_context_only);
        assert!(
            result.suspected_files[0].mixed_context,
            "the same reason in both contexts is still a mixed-context file"
        );
        assert_eq!(
            result.suspected_files[0].reasons,
            vec!["query in loop".to_string()]
        );
    }

    #[test]
    fn test_pure_test_hunk_stays_test_context_only() {
        let patch = r#"diff --git a/src/auth.rs b/src/auth.rs
+++ b/src/auth.rs
@@ -40,3 +40,10 @@
 #[cfg(test)]
 mod tests {
+    #[test]
+    fn roundtrip() {
+        for candidate in candidates.iter() {
+            let stored = db.query("SELECT 1");
+        }
+    }
 }
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(!result.perf_regression_suspected);
        assert_eq!(result.query_in_loop_count, 0);
        assert_eq!(result.suspected_files.len(), 1);
        assert!(result.suspected_files[0].test_context_only);
        assert!(!result.suspected_files[0].mixed_context);
        assert_eq!(result.skipped_test_hits_count, 1);
    }

    #[test]
    fn test_hit_in_rust_test_file_is_skipped_by_path() {
        let patch = r#"diff --git a/src/auth_test.rs b/src/auth_test.rs
+++ b/src/auth_test.rs
@@ -1,1 +1,5 @@
+pub fn helper(candidates: &[Candidate]) {
+    for candidate in candidates.iter() {
+        let stored = db.query("SELECT 1");
+    }
+}
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(
            !result.perf_regression_suspected,
            "a hit in a test file is not a production signal, even outside #[cfg(test)]"
        );
        assert_eq!(result.query_in_loop_count, 0);
        assert_eq!(result.skipped_test_hits_count, 1);
        assert!(result.suspected_files.is_empty());
    }

    // ---- target-state only: removed lines never shape the scope ----

    #[test]
    fn test_removed_test_marker_does_not_open_test_context() {
        // The diff DELETES `#[cfg(test)]`, promoting the module to production.
        // A marker that exists only on a removed line describes the *before*
        // state and must not classify added lines as test context.
        let patch = r#"diff --git a/src/auth.rs b/src/auth.rs
+++ b/src/auth.rs
@@ -1,6 +1,10 @@
-#[cfg(test)]
 pub mod helpers {
+    pub fn verify_all(candidates: &[Candidate]) {
+        for candidate in candidates.iter() {
+            let stored = db.query("SELECT hash FROM users WHERE id = ?");
+        }
+    }
 }
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(
            result.perf_regression_suspected,
            "a removed #[cfg(test)] marker must not mute the added production hit"
        );
        assert_eq!(result.query_in_loop_count, 1);
        assert_eq!(result.suspected_files.len(), 1);
        assert!(!result.suspected_files[0].test_context_only);
    }

    #[test]
    fn test_removed_declaration_does_not_unbalance_test_scope() {
        // Renaming a fn inside `mod tests` emits `-fn old_name() {` and
        // `+fn new_name() {`. Counting braces on BOTH sides leaves one extra
        // opening brace, so the test scope never closes and every production
        // hit later in the hunk was muted.
        let patch = r#"diff --git a/src/auth.rs b/src/auth.rs
+++ b/src/auth.rs
@@ -1,10 +1,14 @@
 #[cfg(test)]
 mod tests {
-    fn old_name() {
+    fn new_name() {
         assert!(true);
     }
 }
+
+pub fn verify_all(candidates: &[Candidate]) {
+    for candidate in candidates.iter() {
+        let stored = db.query("SELECT hash FROM users WHERE id = ?");
+    }
+}
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(
            result.perf_regression_suspected,
            "a renamed test fn must not leave the test scope open over prod code"
        );
        assert_eq!(result.query_in_loop_count, 1);
        assert_eq!(result.suspected_files.len(), 1);
        assert!(!result.suspected_files[0].test_context_only);
    }

    // ---- proximity pairing respects the context of the loop ----

    #[test]
    fn test_prod_hit_is_not_paired_with_a_loop_inside_a_test_module() {
        // The only loop in range lives in the trailing test module; pairing it
        // with a production statement invented a query-in-loop that does not
        // exist in either context.
        let patch = r#"diff --git a/src/auth.rs b/src/auth.rs
+++ b/src/auth.rs
@@ -1,4 +1,12 @@
+let stored = db.query("SELECT hash FROM users WHERE id = ?");
+
 #[cfg(test)]
 mod tests {
+    #[test]
+    fn roundtrip() {
+        for candidate in candidates.iter() {
+            assert!(candidate.ok);
+        }
+    }
 }
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(
            !result.perf_regression_suspected,
            "a production statement must not borrow a loop from the test module"
        );
        assert_eq!(result.query_in_loop_count, 0);
        assert!(result.suspected_files.is_empty());
    }

    #[test]
    fn test_test_hit_is_not_paired_with_a_production_loop() {
        // Mirror direction: a `collect()` inside the test module has no test
        // loop nearby, so the production loop above must not manufacture a
        // test-context suspect either.
        let patch = r#"diff --git a/src/auth.rs b/src/auth.rs
+++ b/src/auth.rs
@@ -1,4 +1,12 @@
+for candidate in candidates.iter() {
+    verify(candidate);
+}
 #[cfg(test)]
 mod tests {
+    #[test]
+    fn roundtrip() {
+        let ids: Vec<_> = candidate.ids.iter().collect();
+    }
 }
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(!result.perf_regression_suspected);
        assert_eq!(result.clone_collect_in_loop_count, 0);
        assert!(
            result.suspected_files.is_empty(),
            "a test-context hit must not borrow a production loop, got: {:?}",
            result.suspected_files
        );
        assert_eq!(result.skipped_test_hits_count, 0);
    }

    // ---- trailing `//` comments are not code ----

    #[test]
    fn test_inline_trailing_comment_marker_does_not_open_test_context() {
        // Only FULL-LINE `//` comments were treated as non-code, and the marker
        // pattern is unanchored — so a marker mentioned at the end of a real
        // statement opened test context and muted the production hit below it.
        let patch = r#"diff --git a/src/auth.rs b/src/auth.rs
+++ b/src/auth.rs
@@ -1,4 +1,8 @@
+let verify_all = true; // mirrored by #[cfg(test)] mod tests below
+for candidate in candidates.iter() {
+    let stored = db.query("SELECT hash FROM users WHERE id = ?");
+}
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(
            result.perf_regression_suspected,
            "a marker inside a trailing comment is not test context"
        );
        assert_eq!(result.query_in_loop_count, 1);
        assert!(!result.suspected_files[0].test_context_only);
    }

    #[test]
    fn test_braces_in_trailing_comment_do_not_close_test_context() {
        // The brace tracker counted braces inside a trailing comment, so a
        // comment mentioning `}}` closed the test scope early and reported a
        // genuine test-only hit as production.
        let patch = r#"diff --git a/src/auth.rs b/src/auth.rs
+++ b/src/auth.rs
@@ -1,4 +1,10 @@
 #[cfg(test)]
 mod tests {
+    let n = 1; // not real braces: }}
+    for candidate in candidates.iter() {
+        let stored = db.query("SELECT 1");
+    }
 }
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(
            !result.perf_regression_suspected,
            "braces inside a comment must not leak a test hit into production"
        );
        assert_eq!(result.query_in_loop_count, 0);
        assert_eq!(result.suspected_files.len(), 1);
        assert!(result.suspected_files[0].test_context_only);
    }

    #[test]
    fn test_cfg_gated_external_module_closes_its_test_context() {
        // `#[cfg(test)] mod tests;` annotates an item with no body, so no brace
        // ever opened and the "balanced again" close could not fire. The test
        // context stayed open for the rest of the hunk and recorded the
        // production query-in-loop below it as test-only, dropping it from the
        // performance signal entirely.
        let patch = r#"diff --git a/src/auth.rs b/src/auth.rs
+++ b/src/auth.rs
@@ -1,4 +1,10 @@
 #[cfg(test)]
 mod tests;
+for candidate in candidates.iter() {
+    let stored = db.query("SELECT 1");
+}
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(
            result.perf_regression_suspected,
            "a body-less test item must not mute the production code below it"
        );
        assert_eq!(result.query_in_loop_count, 1);
        assert!(!result.suspected_files[0].test_context_only);
    }

    #[test]
    fn test_cfg_gated_import_closes_its_test_context() {
        // The same shape with a `use`: the annotated item ends at its `;`, so
        // the context it opened ends there too.
        let patch = r#"diff --git a/src/auth.rs b/src/auth.rs
+++ b/src/auth.rs
@@ -1,4 +1,10 @@
 #[cfg(test)]
 use crate::helper;
+for candidate in candidates.iter() {
+    let stored = db.query("SELECT 1");
+}
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(
            result.perf_regression_suspected,
            "a cfg-gated import must not mute the production code below it"
        );
        assert_eq!(result.query_in_loop_count, 1);
        assert!(!result.suspected_files[0].test_context_only);
    }

    #[test]
    fn test_a_comparison_in_a_bodyless_initializer_closes_its_test_context() {
        // A body-less item may state a VALUE, and after its top-level `=` the
        // `<` is a comparison, not a generic opener. Counting it left the
        // signature's bracket depth above zero, which is exactly what the `;`
        // close checks, so the item's own semicolon could not end the context —
        // and every production hit below the test was recorded as test-only.
        // Over-detection of test context is the direction that HIDES work.
        let patch = r#"diff --git a/src/auth.rs b/src/auth.rs
+++ b/src/auth.rs
@@ -1,4 +1,10 @@
 #[cfg(test)]
 const ENABLED: bool = 1<2;
+for candidate in candidates.iter() {
+    let stored = db.query("SELECT 1");
+}
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(
            result.perf_regression_suspected,
            "a body-less initializer must not mute the production code below it"
        );
        assert_eq!(result.query_in_loop_count, 1);
        assert!(!result.suspected_files[0].test_context_only);
    }

    #[test]
    fn test_a_generic_bodyless_initializer_still_closes_its_test_context() {
        // The same item whose initializer genuinely names generics. A turbofish
        // closes what it opens, so freezing the angle tracking after the `=`
        // cannot leave this one stuck either.
        let patch = r#"diff --git a/src/auth.rs b/src/auth.rs
+++ b/src/auth.rs
@@ -1,4 +1,10 @@
 #[cfg(test)]
 static NAMES: Vec<String> = Vec::<String>::new();
+for candidate in candidates.iter() {
+    let stored = db.query("SELECT 1");
+}
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(
            result.perf_regression_suspected,
            "a generic initializer must not mute the production code below it"
        );
        assert_eq!(result.query_in_loop_count, 1);
        assert!(!result.suspected_files[0].test_context_only);
    }

    #[test]
    fn test_a_generic_signature_is_still_tracked_before_any_equals() {
        // The guard on the new rule: `=` only stops angle tracking AFTER it is
        // seen at top level. A generic in an ordinary signature is untouched, so
        // a const argument's brace still does not read as the body opener and
        // the context still spans the whole test function.
        let patch = r#"diff --git a/src/auth.rs b/src/auth.rs
+++ b/src/auth.rs
@@ -1,4 +1,12 @@
 #[test]
 fn run() -> Buffer<{ LIMIT }>
 {
+    for candidate in candidates.iter() {
+        let stored = db.query("SELECT 1");
+    }
 }
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(
            !result.perf_regression_suspected,
            "a const-generic signature must still hold its test context open"
        );
        assert_eq!(result.query_in_loop_count, 0);
        assert!(result.suspected_files[0].test_context_only);
    }

    #[test]
    fn test_cfg_gated_module_with_a_body_still_holds_its_context() {
        // The other direction: an item that DOES open a body keeps the context
        // until its brace balances, exactly as before. Closing at the first
        // `;` inside it would report genuine test-only work as production.
        let patch = r#"diff --git a/src/auth.rs b/src/auth.rs
+++ b/src/auth.rs
@@ -1,4 +1,10 @@
 #[cfg(test)]
 mod tests {
+    let n = 1;
+    for candidate in candidates.iter() {
+        let stored = db.query("SELECT 1");
+    }
 }
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(
            !result.perf_regression_suspected,
            "a statement inside a test module must not close its context"
        );
        assert_eq!(result.query_in_loop_count, 0);
        assert!(result.suspected_files[0].test_context_only);
    }

    #[test]
    fn test_const_generic_braces_in_a_signature_do_not_open_the_body() {
        // `Buffer<{ LIMIT }>` balances a brace pair in TYPE position, before the
        // body exists. Counting it as the item's opener let the very next line
        // look like the item closing again, so the test context ended at the
        // signature and every loop in the body was recorded as production.
        let patch = r#"diff --git a/src/auth.rs b/src/auth.rs
+++ b/src/auth.rs
@@ -1,4 +1,12 @@
 #[test]
 fn run() -> Buffer<{ LIMIT }>
 {
+    for candidate in candidates.iter() {
+        let stored = db.query("SELECT 1");
+    }
 }
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(
            !result.perf_regression_suspected,
            "a const-generic brace in the signature must not close the test context"
        );
        assert_eq!(result.query_in_loop_count, 0);
        assert!(result.suspected_files[0].test_context_only);
    }

    #[test]
    fn test_a_destructured_parameter_does_not_open_the_body() {
        // The idiom the corpus actually shows: an extractor parameter matched by
        // pattern, as `rmcp`, `leptos` and `sqlx` write their handlers. The brace
        // pair sits inside the parameter list, lines before the body exists.
        let patch = r#"diff --git a/src/auth.rs b/src/auth.rs
+++ b/src/auth.rs
@@ -1,4 +1,12 @@
 #[tokio::test]
 async fn slow_tool(
     Parameters(SlowToolRequest { sleep_ms }): Parameters<SlowToolRequest>,
 ) -> Result<(), Error> {
+    for candidate in candidates.iter() {
+        let stored = db.query("SELECT 1");
+    }
 }
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(
            !result.perf_regression_suspected,
            "a destructured parameter must not close the test context"
        );
        assert_eq!(result.query_in_loop_count, 0);
        assert!(result.suspected_files[0].test_context_only);
    }

    #[test]
    fn test_a_comparison_inside_const_braces_does_not_hold_the_context_open() {
        // A `<` inside a const argument is a comparison, not a generic opener.
        // Counting it left the signature's bracket depth stuck above zero, the
        // real body brace was then read as another type-level brace, and the
        // context never closed — muting every production hit after the test,
        // which is the error direction that HIDES work.
        let patch = r#"diff --git a/src/auth.rs b/src/auth.rs
+++ b/src/auth.rs
@@ -1,4 +1,12 @@
 #[test]
 fn run() -> Buffer<{ 1 < 2 }> {
     let n = 1;
 }
+for candidate in candidates.iter() {
+    let stored = db.query("SELECT 1");
+}
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(
            result.perf_regression_suspected,
            "production code after the test must not be muted by a comparison in a const argument"
        );
        assert_eq!(result.query_in_loop_count, 1);
        assert!(!result.suspected_files[0].test_context_only);
    }

    #[test]
    fn test_a_compact_comparison_inside_const_braces_does_not_hold_the_context_open() {
        // The same comparison written without spaces. `<` after a DIGIT passes
        // the "follows an identifier" test that catches the spaced spelling, so
        // the depth was still stuck above zero, the real body brace read as
        // another type-level brace, and the context never closed. Whitespace is
        // formatting, not meaning: both spellings must judge the same.
        let patch = r#"diff --git a/src/auth.rs b/src/auth.rs
+++ b/src/auth.rs
@@ -1,4 +1,12 @@
 #[test]
 fn run() -> Buffer<{1<2}> {
     let n = 1;
 }
+for candidate in candidates.iter() {
+    let stored = db.query("SELECT 1");
+}
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(
            result.perf_regression_suspected,
            "production code after the test must not be muted by a compact comparison"
        );
        assert_eq!(result.query_in_loop_count, 1);
        assert!(!result.suspected_files[0].test_context_only);
    }

    #[test]
    fn test_a_turbofish_inside_const_braces_keeps_the_signature_balanced() {
        // The shape the corpus actually carries in a const argument: a turbofish
        // that opens and closes its own generic list. Freezing the signature's
        // depth inside the braces must not break it — the pair is balanced
        // against itself, so the item's real body opener is still found and the
        // context still ends at the body's end.
        let patch = r#"diff --git a/src/auth.rs b/src/auth.rs
+++ b/src/auth.rs
@@ -1,4 +1,12 @@
 #[test]
 fn run() -> Buffer<{size_of::<u32>()}> {
     let n = 1;
 }
+for candidate in candidates.iter() {
+    let stored = db.query("SELECT 1");
+}
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(
            result.perf_regression_suspected,
            "a turbofish in a const argument must not mute production code below the test"
        );
        assert_eq!(result.query_in_loop_count, 1);
        assert!(!result.suspected_files[0].test_context_only);
    }

    #[test]
    fn test_a_qualified_path_inside_const_braces_keeps_the_signature_balanced() {
        // The only shape the corpus actually carries here (crypto-bigint):
        // `Uint<{ <Self>::LIMBS / 2 }>`. Its trace CHANGES under the freeze — the
        // path's `>` used to decrement the outer list, leaving the depth at zero
        // one closer early, and only clamping kept the verdict right. Frozen, the
        // outer `>` does that job itself. Same verdict, different arithmetic, so
        // it is worth holding.
        let patch = r#"diff --git a/src/auth.rs b/src/auth.rs
+++ b/src/auth.rs
@@ -1,4 +1,12 @@
 #[test]
 fn split(&self) -> Uint<{ <Self>::LIMBS / 2 }> {
     let n = 1;
 }
+for candidate in candidates.iter() {
+    let stored = db.query("SELECT 1");
+}
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(
            result.perf_regression_suspected,
            "a qualified path in a const argument must not mute production code below the test"
        );
        assert_eq!(result.query_in_loop_count, 1);
        assert!(!result.suspected_files[0].test_context_only);
    }

    #[test]
    fn test_a_const_generic_signature_still_closes_at_its_real_body_end() {
        // The other direction, and the reason the fix cannot simply ignore
        // braces in signatures: once the real body opener is found the context
        // must still end where the body ends, or production code after the test
        // is muted.
        let patch = r#"diff --git a/src/auth.rs b/src/auth.rs
+++ b/src/auth.rs
@@ -1,4 +1,12 @@
 #[test]
 fn run() -> Buffer<{ LIMIT }>
 {
     let n = 1;
 }
+for candidate in candidates.iter() {
+    let stored = db.query("SELECT 1");
+}
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(
            result.perf_regression_suspected,
            "production code after the test body must not stay muted"
        );
        assert_eq!(result.query_in_loop_count, 1);
        assert!(!result.suspected_files[0].test_context_only);
    }

    #[test]
    fn test_braces_in_string_literals_do_not_move_test_scope() {
        // A brace typed inside a literal is data, not syntax. Counting it closed
        // the test scope early and reported the test-only query-in-loop below it
        // as a production perf suspect.
        let patch = r##"diff --git a/src/auth.rs b/src/auth.rs
+++ b/src/auth.rs
@@ -1,4 +1,12 @@
 #[cfg(test)]
 mod tests {
+    const CLOSE: &str = "}";
+    const RAW: &str = r#"}"#;
+    const CH: char = '}';
+    for candidate in candidates.iter() {
+        let stored = db.query("SELECT 1");
+    }
 }
"##;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(
            !result.perf_regression_suspected,
            "a brace inside a literal must not leak a test hit into production"
        );
        assert_eq!(result.query_in_loop_count, 0);
        assert_eq!(result.suspected_files.len(), 1);
        assert!(result.suspected_files[0].test_context_only);
    }

    #[test]
    fn test_open_brace_in_string_literal_does_not_hold_test_scope_open() {
        // The mirror failure: an unmatched `{` inside a literal kept the scope
        // open past the end of the test module and muted the production hit
        // that followed it.
        let patch = r#"diff --git a/src/auth.rs b/src/auth.rs
+++ b/src/auth.rs
@@ -1,4 +1,12 @@
 #[cfg(test)]
 mod tests {
+    const OPEN: &str = "{";
+}
+for candidate in candidates.iter() {
+    let stored = db.query("SELECT 1");
+}
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(
            result.perf_regression_suspected,
            "a production query-in-loop after the test module must stay reported"
        );
        assert_eq!(result.query_in_loop_count, 1);
    }

    #[test]
    fn test_braces_in_block_comments_do_not_move_test_scope() {
        // Commenting out a block of code is what block comments are FOR, so a
        // `}` inside one is ordinary. Counting it closed the test scope early
        // and reported the test-only query-in-loop below it as production.
        let patch = r#"diff --git a/src/auth.rs b/src/auth.rs
+++ b/src/auth.rs
@@ -1,4 +1,12 @@
 #[cfg(test)]
 mod tests {
+    /* removed the tail of the old case:
+    }
+    */
+    for candidate in candidates.iter() {
+        let stored = db.query("SELECT 1");
+    }
 }
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(
            !result.perf_regression_suspected,
            "a brace inside a block comment must not leak a test hit into production"
        );
        assert_eq!(result.query_in_loop_count, 0);
    }

    #[test]
    fn test_open_brace_in_block_comment_does_not_hold_test_scope_open() {
        // The mirror failure: a `{` inside a block comment kept the test scope
        // open past the end of the module and muted the production hit below.
        let patch = r#"diff --git a/src/auth.rs b/src/auth.rs
+++ b/src/auth.rs
@@ -1,4 +1,12 @@
 #[cfg(test)]
 mod tests {
+    /* old shape:
+    fn f() {
+    */
+}
+for candidate in candidates.iter() {
+    let stored = db.query("SELECT 1");
+}
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(
            result.perf_regression_suspected,
            "a production query-in-loop after the test module must stay reported"
        );
        assert_eq!(result.query_in_loop_count, 1);
    }

    #[test]
    fn test_glob_pattern_is_not_a_block_comment() {
        // `format!("{}/*.{}")` carries `/*` inside a string literal. Reading it
        // as a comment opener would swallow the rest of the hunk and mute every
        // production hit after it — a worse failure than the one block-comment
        // tracking fixes, and a far more common line in real diffs.
        let patch = r#"diff --git a/src/auth.rs b/src/auth.rs
+++ b/src/auth.rs
@@ -1,4 +1,12 @@
+let pattern = format!("{}/*.{}", dir, ext);
+for candidate in candidates.iter() {
+    let stored = db.query("SELECT 1");
+}
"#;
        let ctx = RegressionContext {
            patch_text: Some(patch.to_string()),
            ..Default::default()
        };

        let result = analyze(&ctx);
        assert!(
            result.perf_regression_suspected,
            "a glob pattern must not open a block comment over the rest of the hunk"
        );
        assert_eq!(result.query_in_loop_count, 1);
    }

    #[test]
    fn test_added_line_test_context_is_aligned_with_added_lines() {
        let hunk = "@@ -1,4 +1,9 @@\n+let prod = 1;\n-let removed = 2;\n #[cfg(test)]\n mod tests {\n+    let inside = 3;\n }\n+let after = 4;\n";
        assert_eq!(
            added_line_test_context("src/auth.rs", hunk),
            vec![false, true, false],
            "flags must line up with added lines only, in order"
        );
        assert_eq!(
            added_line_test_context("src/auth.ts", hunk),
            vec![false, false, false],
            "inline Rust test context does not apply to non-Rust files"
        );
    }

    #[test]
    fn w2_rust_loop_scopes_distance_expressions_and_cfg_test_isolation() {
        let mut long_for = String::from(
            "diff --git a/src/long_for.rs b/src/long_for.rs\n+++ b/src/long_for.rs\n@@ -1,1 +1,22 @@\n+for item in items {\n",
        );
        for i in 0..17 {
            long_for.push_str(&format!("+    let step_{i} = {i};\n"));
        }
        long_for.push_str("+    let copy = item.clone();\n");
        long_for.push_str("+    let rows = db.query(\"SELECT 1\");\n");
        long_for.push_str("+    let out: Vec<_> = rows.iter().collect();\n");
        long_for.push_str("+}");
        let res = analyze(&RegressionContext {
            patch_text: Some(long_for),
            ..Default::default()
        });
        assert_eq!(res.clone_collect_in_loop_count, 1);
        assert_eq!(res.query_in_loop_count, 1);

        let mut long_while = String::from(
            "diff --git a/src/long_while.rs b/src/long_while.rs\n+++ b/src/long_while.rs\n@@ -1,1 +1,20 @@\n+while ready {\n",
        );
        for i in 0..16 {
            long_while.push_str(&format!("+    let w_{i} = {i};\n"));
        }
        long_while.push_str("+    let _c = state.clone();\n+}\n");
        let res = analyze(&RegressionContext {
            patch_text: Some(long_while),
            ..Default::default()
        });
        assert_eq!(res.clone_collect_in_loop_count, 1);

        let mut long_loop = String::from(
            "diff --git a/src/long_loop.rs b/src/long_loop.rs\n+++ b/src/long_loop.rs\n@@ -1,1 +1,20 @@\n+loop {\n",
        );
        for i in 0..16 {
            long_loop.push_str(&format!("+    let l_{i} = {i};\n"));
        }
        long_loop.push_str("+    let _r = db.execute(\"DELETE\");\n+}\n");
        let res = analyze(&RegressionContext {
            patch_text: Some(long_loop),
            ..Default::default()
        });
        assert_eq!(res.query_in_loop_count, 1);

        let quiet_cases = r#"diff --git a/src/quiet.rs b/src/quiet.rs
+++ b/src/quiet.rs
@@ -1,1 +1,12 @@
+for x in xs {
+    process(x);
+}
+let after_loop = value.clone();
+let names: Vec<_> = users.iter().map(|u| u.name.clone()).collect();
+#[derive(serde::Serialize)]
+struct S {
+    #[serde(skip_serializing_if = "Option::is_none")]
+    opt: Option<String>,
+}
"#;
        let res = analyze(&RegressionContext {
            patch_text: Some(quiet_cases.to_string()),
            ..Default::default()
        });
        assert!(!res.perf_regression_suspected, "{res:?}");
        assert_eq!(res.clone_collect_in_loop_count, 0);
        assert_eq!(res.query_in_loop_count, 0);

        let while_cond = r#"diff --git a/src/while_cond.rs b/src/while_cond.rs
+++ b/src/while_cond.rs
@@ -1,1 +1,4 @@
+while cache.clone().is_some() {
+    step();
+}
"#;
        let res = analyze(&RegressionContext {
            patch_text: Some(while_cond.to_string()),
            ..Default::default()
        });
        assert_eq!(res.clone_collect_in_loop_count, 1);

        let for_each = r#"diff --git a/src/for_each.rs b/src/for_each.rs
+++ b/src/for_each.rs
@@ -1,1 +1,4 @@
+items.iter().for_each(|x| {
+    sink.push(x.clone());
+});
"#;
        let res = analyze(&RegressionContext {
            patch_text: Some(for_each.to_string()),
            ..Default::default()
        });
        assert_eq!(res.clone_collect_in_loop_count, 1);

        let block_map = r#"diff --git a/src/block_map.rs b/src/block_map.rs
+++ b/src/block_map.rs
@@ -1,1 +1,5 @@
+let mapped: Vec<_> = items.iter().map(|x| {
+    let _y = db.fetch_one(x);
+    x.clone()
+}).collect();
"#;
        let res = analyze(&RegressionContext {
            patch_text: Some(block_map.to_string()),
            ..Default::default()
        });
        assert_eq!(res.clone_collect_in_loop_count, 1);
        assert_eq!(res.query_in_loop_count, 1);

        let cfg_test_isolated = r#"diff --git a/src/isolated.rs b/src/isolated.rs
+++ b/src/isolated.rs
@@ -1,1 +1,14 @@
+#[cfg(test)]
+mod tests {
+    fn helper() {
+        for x in xs {
+            let _ = db.query(x);
+        }
+    }
+}
+fn prod(items: &[String]) {
+    for x in items {
+        let _ = x.clone();
+    }
+}
"#;
        let mut evidence = LoopEvidence::default();
        let res = analyze_with_evidence(
            &RegressionContext {
                patch_text: Some(cfg_test_isolated.to_string()),
                ..Default::default()
            },
            Some(&mut evidence),
        );
        assert!(res.perf_regression_suspected);
        assert_eq!(res.query_in_loop_count, 0);
        assert_eq!(res.clone_collect_in_loop_count, 1);
        assert_eq!(evidence.clone_collect_hits.len(), 1);
        assert!(!evidence.clone_collect_hits[0].test_context);
    }

    // The tests below were written during a read-only review of PR #132.
    // NOT RUN: no compiler was allowed.

    fn review132_analyze(hunk: &str) -> PerfRegression {
        analyze(&RegressionContext {
            patch_text: Some(format!(
                "diff --git a/src/jobs.rs b/src/jobs.rs\n+++ b/src/jobs.rs\n{hunk}"
            )),
            ..Default::default()
        })
    }

    /// Expected to fail at dcc2e45, passes on fee75e56: the closing quote is
    /// read as an opening one and the rest of the hunk is masked as text.
    #[test]
    fn review132_hunk_that_starts_inside_a_raw_string_keeps_its_loop() {
        let res = review132_analyze(
            r##"@@ -20,4 +20,7 @@ fn purge(conn: &Conn, ids: &[u64]) {
         WHERE id = ?1
     "#;
+    for id in ids {
+        conn.execute(sql, [id]);
+    }
     finish();
 }
"##,
        );
        assert_eq!(res.query_in_loop_count, 1, "{res:?}");
    }

    /// Expected to fail at dcc2e45, passes on fee75e56: the block inside the
    /// header is taken for the loop body.
    #[test]
    fn review132_block_expression_in_a_loop_header_does_not_hide_the_body() {
        for header in [
            "while let Some(job) = { queue.lock().pop() } {",
            "for job in unsafe { jobs_from(ptr) } {",
            "for job in match source { Source::A => a, Source::B => b } {",
            "for job in if urgent { first } else { second } {",
            "for job in unsafe { jobs_from(ptr) }.into_iter() {",
            "for row in match src { A => a, B => b }.iter() {",
            "while let Some(job) = { queue.lock() }.pop() {",
            "for x in unsafe { load(ptr) }? {",
        ] {
            let res = review132_analyze(&format!(
                "@@ -1,1 +1,4 @@\n fn drain() {{\n+{header}\n+    conn.execute(job);\n+}}\n"
            ));
            assert_eq!(res.query_in_loop_count, 1, "{header}: {res:?}");
        }

        // Negative controls: non-loop blocks and code after the real loop body
        // closes must never inherit loop scope.
        for body in [
            "+unsafe { setup(); };\n+{ conn.execute(job); }\n",
            "+for x in unsafe { jobs_from(ptr) }.into_iter() {\n+    step(x);\n+}\n+conn.execute(after);\n",
        ] {
            let res = review132_analyze(&format!("@@ -1,1 +1,5 @@\n fn drain() {{\n{body}}}\n"));
            assert_eq!(res.query_in_loop_count, 0, "{body}: {res:?}");
        }
    }

    /// Expected to fail at dcc2e45: a function declared in a loop is not run by it.
    #[test]
    fn review132_function_item_declared_in_a_loop_is_not_a_loop_body() {
        let res = review132_analyze(
            "@@ -1,1 +1,6 @@\n+for x in xs {\n+    fn own(v: &Item) -> Item {\n+        v.clone()\n+    }\n+    visit(x);\n+}\n",
        );
        assert_eq!(res.clone_collect_in_loop_count, 0, "{res:?}");
    }

    /// Control, expected to pass: labels, brace characters, `impl … for`,
    /// comments and strings do not disturb the scope.
    #[test]
    fn review132_labels_brace_characters_and_impl_for_keep_the_scope() {
        let res = review132_analyze(
            r#"@@ -1,1 +1,9 @@
+impl Visitor for Walker {
+    fn visit(&self) { let own = self.name.clone(); }
+}
+// for x in xs {
+let text = "for x in xs {";
+let after = text.clone();
"#,
        );
        assert_eq!(res.clone_collect_in_loop_count, 0, "{res:?}");

        let res = review132_analyze(
            r#"@@ -1,1 +1,5 @@
+'outer: for ch in text.chars() {
+    if ch == '}' { continue 'outer; }
+    out.push(name.clone());
+}
"#,
        );
        assert_eq!(res.clone_collect_in_loop_count, 1, "{res:?}");
    }

    // The tests below were written during a read-only review of PR #133.
    // NOT RUN: no compiler was allowed. Each is expected to fail at b0f8060.

    /// The header goes on after its block, or the brace is a struct literal in
    /// an array. Both still hide the loop body; fee75e56 reports it.
    #[test]
    fn review133_braces_in_a_loop_header_do_not_hide_the_body() {
        for header in [
            "for job in [Job { id: 1 }, Job { id: 2 }] {",
            "for job in unsafe { jobs(ptr) }.iter() {",
            "while unsafe { advance(handle) } != 0 {",
            "while let Some(job) = { queue.lock() }.pop() {",
            "for job in match source { Source::A => a, Source::B => b }.into_iter() {",
        ] {
            let res = review132_analyze(&format!(
                "@@ -1,1 +1,4 @@\n fn drain() {{\n+{header}\n+    conn.execute(job);\n+}}\n"
            ));
            assert_eq!(res.query_in_loop_count, 1, "{header}: {res:?}");
        }
    }

    /// The hunk starts in one string and ends in the next, so no literal looks
    /// open at its end and the proximity fallback does not start.
    #[test]
    fn review133_hunk_that_starts_and_ends_in_strings_keeps_its_loop() {
        let res = review132_analyze(
            r##"@@ -20,4 +20,7 @@ fn purge(conn: &Conn, ids: &[u64]) {
         WHERE id = ?1
     "#;
+    for id in ids {
+        conn.execute(sql, [id]);
+    }
     let audit = r#"
         INSERT INTO audit
"##,
        );
        assert_eq!(res.query_in_loop_count, 1, "{res:?}");
    }

    /// The hunk starts inside a block comment whose text says "while".
    #[test]
    fn review133_words_in_a_comment_tail_are_not_a_loop() {
        let res = review132_analyze(
            r#"@@ -20,4 +20,5 @@ fn load(name: &Name) {
        Waits while the queue is busy.
     */
+    let owner = name.clone();
     send(owner);
 }
"#,
        );
        assert_eq!(res.clone_collect_in_loop_count, 0, "{res:?}");
    }
}
