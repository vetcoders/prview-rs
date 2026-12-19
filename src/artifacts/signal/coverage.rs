//! Coverage delta — cross-reference changed source with test files.

use super::common::{contains_token_match, is_non_code_file};
use crate::git::{Diff, FileChange, Repository};
use crate::owned_output::fs;
use crate::paths::normalize_path_display;
use crate::regression::tests::is_test_file;
use anyhow::Result;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as FmtWrite;
use std::path::{Component, Path};

// ── Coverage match tiers ─────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CoverageMatchTier {
    High,   // exact stem match, path-mirrored
    Medium, // explicit import recovery
    Low,    // keyword overlap only
}

impl std::fmt::Display for CoverageMatchTier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CoverageMatchTier::High => write!(f, "high"),
            CoverageMatchTier::Medium => write!(f, "medium"),
            CoverageMatchTier::Low => write!(f, "low"),
        }
    }
}

// ── Coverage data structures ─────────────────────────────────────────

/// Rendered when there was nothing to measure (no changed source files).
/// A 0/0 ratio is an absence of data, never a perfect score.
pub const COVERAGE_NOT_MEASURED: &str = "not measured";

/// Format an optional coverage percentage for human-facing artifacts.
///
/// `None` means the heuristic had no changed source files to evaluate, which
/// must never be presented as 100%.
pub fn format_coverage_pct(pct: Option<u32>) -> String {
    match pct {
        Some(p) => format!("{}%", p),
        None => COVERAGE_NOT_MEASURED.to_string(),
    }
}

#[derive(Debug, Clone)]
pub struct CoverageDelta {
    pub total_source: usize,
    pub covered_count: usize,
    /// `None` when `total_source == 0` — nothing was measured.
    pub pct: Option<u32>,
    pub uncovered: Vec<CoverageFile>,
    pub covered: Vec<CoveragePair>,
    pub non_code_count: usize,
    pub ghost_tests: Vec<CoveragePair>,
}

impl CoverageDelta {
    /// Build CoverageDelta from the canonical CoverageSignal.
    pub fn from_signal(signal: &CoverageSignal) -> Self {
        CoverageDelta {
            total_source: signal.total_source_files,
            covered_count: signal.covered_count,
            pct: signal.coverage_pct,
            uncovered: signal
                .uncovered_files
                .iter()
                .map(|p| CoverageFile {
                    status: 'M',
                    path: p.clone(),
                })
                .collect(),
            covered: signal
                .covered_files
                .iter()
                .map(|(src, test, tier)| CoveragePair {
                    src_status: 'M',
                    src_path: src.clone(),
                    test_status: 'M',
                    test_path: test.clone(),
                    tier: *tier,
                })
                .collect(),
            ghost_tests: signal
                .ghost_tests
                .iter()
                .map(|(src, ghost)| CoveragePair {
                    src_status: 'D',
                    src_path: src.clone(),
                    test_status: 'M',
                    test_path: ghost.clone(),
                    tier: CoverageMatchTier::High, // ghost detection uses stem matching
                })
                .collect(),
            non_code_count: signal.non_code_count,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CoverageFile {
    pub status: char,
    pub path: String,
}

/// Synthetic `CoveragePair::test_path` for a Rust source file that is
/// self-tested through an inline `#[cfg(test)]` module.
///
/// It is a marker, not a repository path: no blob exists under it. Any
/// projection that turns `test_path` into a link or a file lookup must render
/// this value as plain text instead.
pub const INLINE_TEST_MARKER: &str = "(inline #[cfg(test)])";

#[derive(Debug, Clone)]
pub struct CoveragePair {
    pub src_status: char,
    pub src_path: String,
    pub test_status: char,
    /// A repository path, or [`INLINE_TEST_MARKER`] when the source file is
    /// self-tested rather than paired with a test file.
    pub test_path: String,
    /// Retained as evidence of weak matches; never weights the gate outcome.
    pub tier: CoverageMatchTier,
}

// ── Coverage signal ──────────────────────────────────────────────────

/// Canonical coverage signal — one source of truth for all consumers.
#[derive(Debug, Clone, serde::Serialize)]
pub struct CoverageSignal {
    pub covered_files: Vec<(String, String, CoverageMatchTier)>, // (source_path, test_path, tier)
    pub uncovered_files: Vec<String>,
    pub total_source_files: usize,
    pub covered_count: usize,
    /// `None` when `total_source_files == 0`: the heuristic had nothing to
    /// evaluate. Consumers must render this as "not measured", not as 100%.
    pub coverage_pct: Option<u32>,
    pub non_code_count: usize,
    pub has_rust_inline_tests: bool,
    pub rust_uncovered_count: usize,
    /// Whether source file contents were available to check for inline
    /// `#[cfg(test)]` modules (Strategy 6). When true, files left in
    /// `uncovered_files` were verified to lack inline tests.
    pub inline_tests_checked: bool,
    /// Number of `.rs` files counted as covered via an inline `#[cfg(test)]`
    /// module that the filename heuristic could not see.
    pub inline_tested_count: usize,
    pub confidence: &'static str,
    pub limitations: Vec<&'static str>,
    pub ghost_tests: Vec<(String, String)>,
}

/// Compute coverage signal from diffs — single canonical function.
///
/// All consumers (coverage-delta.txt, PR_REVIEW, MERGE_GATE, dashboard, report.json)
/// must use this same function to avoid inconsistent numbers.
pub fn compute_coverage_signal(
    diffs: &[Diff],
    repo_root: Option<&Path>,
    repo: Option<&Repository>,
) -> CoverageSignal {
    let mut seen_paths = HashSet::new();
    let all_files: Vec<&FileChange> = diffs
        .iter()
        .flat_map(|d| &d.files)
        .filter(|f| seen_paths.insert(f.path.as_str()))
        .collect();

    let mut source_files = Vec::new();
    let mut test_files = Vec::new();
    let mut deleted_source_files = Vec::new();
    let mut deleted_test_files = Vec::new();
    let mut non_code_count = 0usize;

    for fc in &all_files {
        if is_test_file(&fc.path) {
            if fc.status == crate::git::FileStatus::Deleted {
                deleted_test_files.push(*fc);
            } else {
                test_files.push(*fc);
            }
        } else if is_non_code_file(&fc.path) {
            non_code_count += 1;
        } else if fc.status == crate::git::FileStatus::Deleted {
            deleted_source_files.push(*fc);
        } else {
            source_files.push(*fc);
        }
    }

    let mut covered: Vec<(&FileChange, &FileChange, CoverageMatchTier)> = Vec::new();
    let mut uncovered: Vec<&FileChange> = Vec::new();

    // Filename heuristic, path-mirrored names, and filename keyword overlap.
    for src in &source_files {
        if let Some((test, tier)) = find_matching_test(src, &test_files) {
            covered.push((*src, test, tier));
        } else {
            uncovered.push(*src);
        }
    }

    // Strategy 5 (import recovery): import-based matching for still-uncovered files
    let mut used_import_recovery = false;
    if repo_root.is_some() || repo.is_some() {
        let target_commit = diffs.first().map(|d| d.target_commit_id.as_str());
        let mut test_contents: HashMap<String, String> = HashMap::new();
        for test in &test_files {
            let content = if let (Some(r), Some(commit)) = (repo, target_commit) {
                r.file_at_commit(commit, &test.path).ok()
            } else if let Some(root) = repo_root {
                std::fs::read_to_string(root.join(&test.path)).ok()
            } else {
                None
            };
            if let Some(c) = content {
                test_contents.insert(test.path.clone(), c);
            }
        }

        let mut import_recovered: Vec<(&FileChange, &FileChange, CoverageMatchTier)> = Vec::new();
        for src in &uncovered {
            if let Some((test, tier)) = find_test_by_import(src, &test_files, &test_contents) {
                import_recovered.push((*src, test, tier));
            }
        }
        if !import_recovered.is_empty() {
            used_import_recovery = true;
            for (src, test, tier) in &import_recovered {
                covered.push((*src, *test, *tier));
            }
            let recovered_paths: HashSet<&str> = import_recovered
                .iter()
                .map(|(s, _, _)| s.path.as_str())
                .collect();
            uncovered.retain(|s| !recovered_paths.contains(s.path.as_str()));
        }
    }

    // Strategy 6 (inline-test recovery): a changed `.rs` source file that
    // carries an inline `#[cfg(test)]` module is self-tested. The filename
    // heuristic cannot see it, which otherwise deflates the ratio and emits a
    // misleading "may contain inline tests" caveat (TOOLING-11). Only runs when
    // source content is available.
    let mut inline_tested_paths: Vec<String> = Vec::new();
    let mut inline_tests_checked = false;
    if repo_root.is_some() || repo.is_some() {
        inline_tests_checked = true;
        let target_commit = diffs.first().map(|d| d.target_commit_id.as_str());
        let mut inline_set: HashSet<&str> = HashSet::new();
        for src in &uncovered {
            if !src.path.ends_with(".rs") {
                continue;
            }
            let content = if let (Some(r), Some(commit)) = (repo, target_commit) {
                r.file_at_commit(commit, &src.path).ok()
            } else if let Some(root) = repo_root {
                std::fs::read_to_string(root.join(&src.path)).ok()
            } else {
                None
            };
            // Require an actual test, not merely a `#[cfg(test)]` attribute: a
            // file with only a `#[cfg(test)] use ...;` import or a cfg(test)
            // helper (and no `#[test]`) is NOT self-covered. Counting it would
            // inflate coverage_pct with a false PASS.
            if content.as_deref().is_some_and(has_inline_rust_tests) {
                inline_set.insert(src.path.as_str());
                inline_tested_paths.push(src.path.clone());
            }
        }
        if !inline_set.is_empty() {
            uncovered.retain(|s| !inline_set.contains(s.path.as_str()));
        }
    }
    let inline_tested_count = inline_tested_paths.len();

    let mut all_tests_refs: Vec<&FileChange> = test_files.to_vec();
    all_tests_refs.extend(deleted_test_files.iter().copied());

    let mut ghost_tests = Vec::new();

    for src in &deleted_source_files {
        // Jeśli test połączony występuje w diffie (i jest np. usunięty / modyfikowany), to znaczy że nie jest duchem
        if find_matching_test(src, &all_tests_refs).is_none() {
            // Jeśli nie ma go w diffie, sprawdźmy fizycznie na dysku czy istnieje osierocony plik testowy
            if let Some(root) = repo_root
                && let Some(ghost) = find_ghost_test_on_disk(&src.path, root)
            {
                ghost_tests.push((src.path.clone(), ghost));
            }
        }
    }

    let total = source_files.len();
    let covered_count = covered.len() + inline_tested_count;
    // 0/0 is "nothing was measured", not "everything is covered". Reporting 100%
    // for an empty scan is the SKIP-AS-ZERO inversion the gate already avoids
    // (see build_heuristics_gate_check); coverage must speak the same language.
    let pct = if total > 0 {
        Some((covered_count as f64 / total as f64 * 100.0) as u32)
    } else {
        None
    };

    let has_rust = source_files.iter().any(|f| f.path.ends_with(".rs"));
    let rust_uncovered = uncovered.iter().filter(|f| f.path.ends_with(".rs")).count();

    let has_low = covered.iter().any(|(_, _, t)| *t == CoverageMatchTier::Low);
    let has_medium = covered
        .iter()
        .any(|(_, _, t)| *t == CoverageMatchTier::Medium);

    let mut limitations = Vec::new();
    limitations.push("File-name heuristic, not actual code coverage");
    // Only warn about possibly-missed inline tests when we could NOT read source
    // content. When inline tests were checked, files left uncovered were verified
    // to lack a `#[cfg(test)]` module.
    if rust_uncovered > 0 && !inline_tests_checked {
        limitations.push("Inline #[cfg(test)] modules not detected by filename matching");
    }
    if used_import_recovery {
        limitations.push(
            "Import-based recovery uses word-boundary matching (may miss complex re-exports)",
        );
    }
    if has_low {
        limitations.push("Some matches use keyword overlap only (low confidence, verify manually)");
    }

    let confidence = if rust_uncovered > 0 || used_import_recovery || has_medium || has_low {
        "medium"
    } else {
        "high"
    };

    // Normalize all emitted paths to repo-relative form.
    let norm = |p: &str| -> String {
        match repo_root {
            Some(root) => normalize_path_display(p, root),
            None => p.to_string(),
        }
    };

    let mut covered_files: Vec<(String, String, CoverageMatchTier)> = covered
        .iter()
        .map(|(s, t, tier)| (norm(&s.path), norm(&t.path), *tier))
        .collect();
    for path in &inline_tested_paths {
        covered_files.push((
            path.clone(),
            INLINE_TEST_MARKER.to_string(),
            CoverageMatchTier::High,
        ));
    }
    covered_files.sort();
    let mut uncovered_files: Vec<String> = uncovered.iter().map(|s| norm(&s.path)).collect();
    uncovered_files.sort();

    let mut ghost_tests_sorted: Vec<(String, String)> = ghost_tests
        .iter()
        .map(|(src, ghost)| (norm(src), norm(ghost)))
        .collect();
    ghost_tests_sorted.sort();

    CoverageSignal {
        covered_files,
        uncovered_files,
        ghost_tests: ghost_tests_sorted,
        total_source_files: total,
        covered_count,
        coverage_pct: pct,
        non_code_count,
        has_rust_inline_tests: inline_tested_count > 0 || has_rust,
        rust_uncovered_count: rust_uncovered,
        inline_tests_checked,
        inline_tested_count,
        confidence,
        limitations,
    }
}

fn has_inline_rust_tests(content: &str) -> bool {
    // Require BOTH a `mod tests` declaration and an actual `#[test]` attribute.
    // A bare `#[cfg(test)]` import/helper or an empty `mod tests {}` is NOT local
    // test coverage, and counting it would inflate the headline percentage with a
    // false PASS.
    let mut has_test_mod = false;
    let mut has_test_attr = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("mod tests") || trimmed.starts_with("pub mod tests") {
            has_test_mod = true;
        }
        if trimmed.starts_with("#[test]") || trimmed.starts_with("#[tokio::test]") {
            has_test_attr = true;
        }
        if has_test_mod && has_test_attr {
            return true;
        }
    }
    false
}

/// Render coverage-delta.txt from a pre-computed CoverageSignal.
///
/// Callers must pass the same signal used for structured outputs so that
/// the text artifact and MERGE_GATE/dashboard/report.json never diverge.
pub fn generate_coverage_delta(dir: &Path, signal: &CoverageSignal) -> Result<()> {
    let pct = signal.coverage_pct;

    let mut output = String::new();
    output.push_str("# Coverage Delta (heuristic)\n");
    for lim in &signal.limitations {
        let _ = writeln!(output, "# {}", lim);
    }
    let _ = writeln!(output, "# Confidence: {}\n", signal.confidence);

    if !signal.uncovered_files.is_empty() {
        output.push_str(
            "MODIFIED_NO_TEST_CHANGE (actionable - source code altered without tests):\n",
        );
        for path in &signal.uncovered_files {
            let _ = writeln!(output, "  {}", path);
        }
        if signal.rust_uncovered_count > 0 && !signal.inline_tests_checked {
            let _ = writeln!(
                output,
                "Note: {} .rs file(s) may contain inline #[cfg(test)] modules not detected by this heuristic.",
                signal.rust_uncovered_count
            );
        }
        output.push('\n');
    }

    if !signal.ghost_tests.is_empty() {
        output.push_str(
            "ORPHANED_TEST_DETECTED (diff hygiene - source dropped but test file left behind):\n",
        );
        for (src, ghost) in &signal.ghost_tests {
            let _ = writeln!(output, "  source: {} -> likely ghost test: {}", src, ghost);
        }
        output.push('\n');
    }

    let strong_matches: Vec<_> = signal
        .covered_files
        .iter()
        .filter(|(_, _, tier)| *tier != CoverageMatchTier::Low)
        .collect();
    let weak_matches: Vec<_> = signal
        .covered_files
        .iter()
        .filter(|(_, _, tier)| *tier == CoverageMatchTier::Low)
        .collect();

    if !strong_matches.is_empty() {
        output.push_str("HAS_TEST_CHANGE (matching test file found in diff):\n");
        for (src, test, _tier) in &strong_matches {
            let _ = writeln!(output, "  {}  <->  {}", src, test);
        }
        output.push('\n');
    }

    if !weak_matches.is_empty() {
        output.push_str(
            "WEAK_TEST_MATCH (low confidence - keyword overlap only, verify manually):\n",
        );
        for (src, test, _tier) in &weak_matches {
            let _ = writeln!(output, "  {}  <->  {}", src, test);
        }
        output.push('\n');
    }

    let _ = writeln!(
        output,
        "Summary: {}/{} changed code files have matching test changes ({})",
        signal.covered_count,
        signal.total_source_files,
        format_coverage_pct(pct)
    );
    if signal.inline_tested_count > 0 {
        let _ = writeln!(
            output,
            "Recovered {} .rs file(s) as covered via inline #[cfg(test)] modules.",
            signal.inline_tested_count
        );
    }
    if signal.non_code_count > 0 {
        let _ = writeln!(
            output,
            "Non-code changes (assets/i18n/config/docs): {} files excluded from coverage",
            signal.non_code_count
        );
    }

    fs::write(dir.join("coverage-delta.txt"), output)?;

    Ok(())
}

/// Find a test file that corresponds to a given source file.
///
/// Matching strategies (in order):
/// 1. Exact stem match: `foo.rs` <-> `foo_test.rs` / `test_foo.rs` / `foo.test.ts` / `foo-selftest.py` / `foo-selftest.sh`
/// 2. Path-mirrored: `src/foo/bar.rs` <-> `tests/foo/bar.rs`
/// 3. Filename keyword overlap: `core/audio/chunker.rs` <-> `tests/e2e_audio_chunker.rs`
///
/// Shared directories alone are not evidence of a source-to-test relationship.
fn find_matching_test<'a>(
    source: &FileChange,
    test_files: &[&'a FileChange],
) -> Option<(&'a FileChange, CoverageMatchTier)> {
    let src_stem = Path::new(&source.path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("");

    // Strategy 1: Exact stem match (strip test prefix/suffix)
    for test in test_files {
        if !compatible_test_language(&source.path, &test.path) {
            continue;
        }
        let test_stem = Path::new(&test.path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("");

        let test_base = test_stem
            .strip_suffix("_test")
            .or_else(|| test_stem.strip_suffix("_tests"))
            .or_else(|| test_stem.strip_suffix(".test"))
            .or_else(|| test_stem.strip_suffix(".spec"))
            .or_else(|| strip_ascii_case_insensitive_suffix(test_stem, "-selftest"))
            .or_else(|| strip_ascii_case_insensitive_suffix(test_stem, "_selftest"))
            .or_else(|| strip_ascii_case_insensitive_suffix(test_stem, ".selftest"))
            .or_else(|| test_stem.strip_prefix("test_"))
            .or_else(|| {
                test_stem.strip_suffix("Tests").filter(|_| {
                    Path::new(&test.path)
                        .extension()
                        .and_then(|extension| extension.to_str())
                        .is_some_and(|extension| extension.eq_ignore_ascii_case("swift"))
                })
            })
            .unwrap_or(test_stem);

        if test_base == src_stem {
            let tier = if same_coverage_module(&source.path, &test.path) {
                CoverageMatchTier::High
            } else {
                CoverageMatchTier::Low
            };
            return Some((test, tier));
        }
    }

    // Strategy 2: Path-mirrored (tests/foo/bar.rs <-> src/foo/bar.rs)
    for test in test_files {
        if !compatible_test_language(&source.path, &test.path) {
            continue;
        }
        if test.path.contains("tests/") || test.path.contains("__tests__/") {
            let test_filename = Path::new(&test.path)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            if test_filename == src_stem {
                let tier = if same_coverage_module(&source.path, &test.path) {
                    CoverageMatchTier::High
                } else {
                    CoverageMatchTier::Low
                };
                return Some((test, tier));
            }
        }
    }

    // Strategy 3: Keyword overlap — source path segments appear in test filename → Low
    // e.g. core/audio/chunker.rs <-> tests/e2e_audio_chunker.rs
    let src_segments: Vec<&str> = source
        .path
        .split('/')
        .filter(|s| !matches!(*s, "src" | "core" | "lib" | "mod.rs" | "app"))
        .collect();

    if src_segments.len() >= 2 {
        let mut best_match: Option<(&'a FileChange, usize)> = None;

        for test in test_files {
            if !compatible_test_language(&source.path, &test.path) {
                continue;
            }
            let test_lower = Path::new(&test.path)
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or("")
                .to_lowercase();
            if !test_lower.contains(&src_stem.to_lowercase()) {
                continue;
            }
            let overlap = src_segments
                .iter()
                .filter(|seg| {
                    let seg_lower = seg.to_lowercase();
                    let seg_clean = seg_lower
                        .strip_suffix(".rs")
                        .or_else(|| seg_lower.strip_suffix(".py"))
                        .or_else(|| seg_lower.strip_suffix(".sh"))
                        .or_else(|| seg_lower.strip_suffix(".ts"))
                        .or_else(|| seg_lower.strip_suffix(".tsx"))
                        .or_else(|| seg_lower.strip_suffix(".js"))
                        .or_else(|| seg_lower.strip_suffix(".jsx"))
                        .unwrap_or(&seg_lower);
                    seg_clean.len() >= 3 && test_lower.contains(seg_clean)
                })
                .count();

            if overlap >= 2 && best_match.is_none_or(|(_, best)| overlap > best) {
                best_match = Some((test, overlap));
            }
        }

        if let Some((test, _)) = best_match {
            return Some((test, CoverageMatchTier::Low));
        }
    }

    None
}

fn compatible_test_language(source: &str, test: &str) -> bool {
    let source_ext = Path::new(source).extension().and_then(|ext| ext.to_str());
    let test_ext = Path::new(test).extension().and_then(|ext| ext.to_str());
    let is_swift = |ext: Option<&str>| ext.is_some_and(|ext| ext.eq_ignore_ascii_case("swift"));
    let is_shell = |ext: Option<&str>| ext.is_some_and(|ext| ext.eq_ignore_ascii_case("sh"));
    let is_js_ts = |ext| {
        matches!(
            ext,
            Some("js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "mts" | "cts")
        )
    };
    let is_c_cpp = |ext| {
        matches!(
            ext,
            Some("c" | "cc" | "cpp" | "cxx" | "h" | "hh" | "hpp" | "hxx")
        )
    };
    let is_jvm = |ext| matches!(ext, Some("java" | "kt" | "kts"));
    source_ext.is_some()
        && (source_ext == test_ext
            || is_swift(source_ext) && is_swift(test_ext)
            || is_shell(source_ext) && is_shell(test_ext)
            || is_js_ts(source_ext) && is_js_ts(test_ext)
            || is_c_cpp(source_ext) && is_c_cpp(test_ext)
            || is_jvm(source_ext) && is_jvm(test_ext))
}

fn same_coverage_module(source_path: &str, test_path: &str) -> bool {
    coverage_module_key(source_path) == coverage_module_key(test_path)
}

fn coverage_module_key(path: &str) -> Vec<String> {
    let mut components = Path::new(path)
        .components()
        .filter_map(|component| component.as_os_str().to_str())
        .filter(|component| !component.is_empty())
        .map(|component| component.to_string())
        .collect::<Vec<_>>();

    if components
        .first()
        .is_some_and(|component| matches!(component.as_str(), "src" | "tests" | "__tests__"))
    {
        components.remove(0);
    }

    components.pop();

    while components
        .last()
        .is_some_and(|component| matches!(component.as_str(), "tests" | "__tests__"))
    {
        components.pop();
    }

    components
}

fn strip_ascii_case_insensitive_suffix<'a>(value: &'a str, suffix: &str) -> Option<&'a str> {
    let prefix_len = value.len().checked_sub(suffix.len())?;
    let (prefix, tail) = value.split_at_checked(prefix_len)?;
    tail.eq_ignore_ascii_case(suffix).then_some(prefix)
}

fn extract_shell_source_target(trimmed: &str) -> Option<String> {
    let rest = trimmed
        .strip_prefix("source")
        .or_else(|| trimmed.strip_prefix('.'))?
        .strip_prefix([' ', '\t'])?
        .trim_start_matches([' ', '\t']);

    let (word, remainder) = parse_shell_word(rest)?;
    if word == "--" {
        let next = remainder.trim_start_matches([' ', '\t']);
        parse_shell_word(next).map(|(target, _)| target)
    } else {
        Some(word)
    }
}

fn parse_shell_word(input: &str) -> Option<(String, &str)> {
    if input.is_empty() || input.starts_with('#') {
        return None;
    }

    let mut word = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut cmd_subst_depth = 0usize;
    let mut prev_dollar = false;
    let mut end_idx = input.len();

    for (idx, ch) in input.char_indices() {
        if escaped {
            word.push(ch);
            escaped = false;
            prev_dollar = false;
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                word.push(ch);
            }
            prev_dollar = false;
            continue;
        }
        if in_double {
            match ch {
                '\\' => {
                    escaped = true;
                    prev_dollar = false;
                }
                '"' => {
                    in_double = false;
                    prev_dollar = false;
                }
                _ => {
                    word.push(ch);
                    prev_dollar = false;
                }
            }
            continue;
        }
        if prev_dollar && ch == '(' {
            cmd_subst_depth += 1;
            word.push(ch);
            prev_dollar = false;
            continue;
        }
        prev_dollar = false;
        match ch {
            '\'' => in_single = true,
            '"' => in_double = true,
            '\\' => escaped = true,
            '$' => {
                prev_dollar = true;
                word.push(ch);
            }
            ')' if cmd_subst_depth > 0 => {
                cmd_subst_depth -= 1;
                word.push(ch);
            }
            c if cmd_subst_depth == 0
                && (c.is_ascii_whitespace() || matches!(c, ';' | '&' | '|' | ')' | '<' | '>')) =>
            {
                end_idx = idx;
                break;
            }
            _ => word.push(ch),
        }
    }

    if in_single || in_double || escaped || cmd_subst_depth > 0 || word.is_empty() {
        return None;
    }

    Some((word, &input[end_idx..]))
}

/// Import recovery: find a test file that imports the source module.
///
/// Only called for source files that had no filename-heuristic match.
/// Reads test file content from disk and greps for import patterns.
fn find_test_by_import<'a>(
    source: &FileChange,
    test_files: &[&'a FileChange],
    test_contents: &HashMap<String, String>,
) -> Option<(&'a FileChange, CoverageMatchTier)> {
    let src_stem = Path::new(&source.path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("");

    if src_stem.is_empty() {
        return None;
    }

    // Build module path variants to search for in imports
    // e.g., "screenscribe/cli.py" -> "screenscribe.cli", "screenscribe/cli", "cli"
    let p = source.path.as_str();
    let module_path = p
        .strip_suffix(".py")
        .or_else(|| p.strip_suffix(".sh"))
        .or_else(|| p.strip_suffix(".ts"))
        .or_else(|| p.strip_suffix(".tsx"))
        .or_else(|| p.strip_suffix(".js"))
        .or_else(|| p.strip_suffix(".jsx"))
        .or_else(|| p.strip_suffix(".rs"))
        .unwrap_or(p);
    let module_dot = module_path.replace('/', ".");
    let module_slash = module_path;

    let needles: Vec<&str> = vec![&module_dot, module_slash, src_stem]
        .into_iter()
        .filter(|s| s.len() >= 3) // avoid matching very short stems
        .collect();

    if needles.is_empty() {
        return None;
    }

    let is_shell_source = Path::new(&source.path)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("sh"));

    for test in test_files {
        if !compatible_test_language(&source.path, &test.path) {
            continue;
        }
        let content = match test_contents.get(&test.path) {
            Some(c) => c,
            None => continue,
        };

        // Only scan import-related lines for efficiency
        for line in content.lines() {
            let trimmed = line.trim();

            if is_shell_source {
                let Some(target) = extract_shell_source_target(trimmed) else {
                    continue;
                };
                let has_sh_ext = Path::new(&target)
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("sh"));
                if !has_sh_ext {
                    continue;
                }
                let target_stem = Path::new(&target)
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .unwrap_or("");
                if target_stem == src_stem
                    && needles
                        .iter()
                        .any(|needle| contains_token_match(&target, needle))
                {
                    return Some((test, CoverageMatchTier::Medium));
                }
                continue;
            }

            let is_import = trimmed.starts_with("import ")
                || trimmed.starts_with("from ")
                || trimmed.starts_with("use ")
                || trimmed.starts_with("require(")
                || trimmed.contains("import(")
                || trimmed.contains("require(");

            if !is_import {
                continue;
            }

            // Imported bindings/aliases do not identify the imported module.
            // For example, `import { evidence } from './other'` and
            // `use super::other as evidence` do not exercise evidence.rs/js.
            let import_target = if let Some((_, target)) = trimmed.split_once(" from ") {
                target
            } else if let Some((module, _)) = trimmed.split_once(" import ")
                && module.trim_start_matches("from ").trim() != "."
            {
                module
            } else if let Some((_, target)) = trimmed.split_once("require(") {
                target.split(')').next().unwrap_or(target)
            } else if let Some((_, target)) = trimmed.split_once("import(") {
                target.split(')').next().unwrap_or(target)
            } else {
                trimmed.split(" as ").next().unwrap_or(trimmed)
            };

            if needles
                .iter()
                .any(|needle| contains_token_match(import_target, needle))
            {
                return Some((test, CoverageMatchTier::Medium));
            }
        }
    }

    None
}

fn mirror_src_dir_to_tests(parent: &Path) -> Option<String> {
    let mut replaced = false;
    let mut parts = Vec::new();
    for component in parent.components() {
        match component {
            Component::Normal(part) => {
                let text = part.to_str()?;
                if text == "src" {
                    parts.push("tests");
                    replaced = true;
                } else {
                    parts.push(text);
                }
            }
            Component::CurDir => {}
            _ => return None,
        }
    }
    replaced.then(|| parts.join("/"))
}

fn find_selftest_in_dir(
    repo_root: &Path,
    dir: Option<&str>,
    stem: &str,
    ext: &str,
) -> Option<String> {
    const SELFTEST_SUFFIXES: [&str; 3] = ["-selftest", "_selftest", ".selftest"];

    let search_dir = match dir {
        Some(dir) if !dir.is_empty() => repo_root.join(dir),
        _ => repo_root.to_path_buf(),
    };
    let entries = std::fs::read_dir(&search_dir).ok()?;

    let mut matches: Vec<(usize, bool, String)> = Vec::new();
    for entry in entries.flatten() {
        if !entry.path().is_file() {
            continue;
        }
        let file_name = entry.file_name();
        let Some(file_name_str) = file_name.to_str() else {
            continue;
        };
        let entry_path = Path::new(file_name_str);
        let Some(entry_ext) = entry_path.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        let ext_matches = entry_ext == ext
            || (ext.eq_ignore_ascii_case("sh") && entry_ext.eq_ignore_ascii_case("sh"));
        if !ext_matches {
            continue;
        }
        let Some(entry_stem) = entry_path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let Some(suffix_part) = entry_stem.strip_prefix(stem) else {
            continue;
        };
        let Some(suffix_rank) = SELFTEST_SUFFIXES
            .iter()
            .position(|suffix| suffix_part.eq_ignore_ascii_case(suffix))
        else {
            continue;
        };
        let is_exact = suffix_part == SELFTEST_SUFFIXES[suffix_rank] && entry_ext == ext;
        matches.push((suffix_rank, !is_exact, file_name_str.to_string()));
    }

    matches.sort();
    let (_, _, matched_name) = matches.into_iter().next()?;
    Some(match dir {
        Some(dir) if !dir.is_empty() => format!("{dir}/{matched_name}"),
        _ => matched_name,
    })
}

/// Szybka fizyczna sondażówka dyskowa poszukująca sierocych testów dla porzuconych plików źródłowych
fn find_ghost_test_on_disk(source_path: &str, repo_root: &Path) -> Option<String> {
    let path = Path::new(source_path);
    let stem = path.file_stem()?.to_str()?;
    let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
    let parent = path.parent().and_then(|p| p.to_str()).unwrap_or("");
    let mirrored_tests_dir = if !parent.is_empty() {
        mirror_src_dir_to_tests(Path::new(parent))
    } else {
        None
    };

    let mut candidates = Vec::new();

    if ext == "rs" {
        if !parent.is_empty() {
            candidates.push(format!("{}/{}_test.rs", parent, stem));
            candidates.push(format!("{}/test_{}.rs", parent, stem));
            candidates.push(format!("{}/tests/{}.rs", parent, stem));
            if let Some(tests_dir) = &mirrored_tests_dir {
                candidates.push(format!("{}/{}.rs", tests_dir, stem));
            }
        }
        candidates.push(format!("tests/{}.rs", stem));
    } else if matches!(ext, "ts" | "tsx" | "js" | "jsx" | "py" | "sh") {
        let e = ext;
        if !parent.is_empty() {
            candidates.push(format!("{}/{}.test.{}", parent, stem, e));
            candidates.push(format!("{}/{}.spec.{}", parent, stem, e));
            candidates.push(format!("{}/__tests__/{}.{}", parent, stem, e));
            candidates.push(format!("{}/test_{}.{}", parent, stem, e));
            candidates.push(format!("{}/{}_test.{}", parent, stem, e));
        }
        candidates.push(format!("tests/test_{}.{}", stem, e));
        candidates.push(format!("tests/{}_test.{}", stem, e));
    }

    if let Some(found) = candidates
        .into_iter()
        .find(|cand| repo_root.join(cand).exists())
    {
        return Some(found);
    }

    if !ext.is_empty() {
        let local_dir = (!parent.is_empty()).then_some(parent);
        if let Some(found) = find_selftest_in_dir(repo_root, local_dir, stem, ext) {
            return Some(found);
        }
        if ext == "rs"
            && let Some(tests_dir) = mirrored_tests_dir.as_deref()
            && tests_dir != "tests"
            && let Some(found) = find_selftest_in_dir(repo_root, Some(tests_dir), stem, ext)
        {
            return Some(found);
        }
        if parent != "tests"
            && let Some(found) = find_selftest_in_dir(repo_root, Some("tests"), stem, ext)
        {
            return Some(found);
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::super::test_helpers::{
        make_diff_with_ids, make_test_repo, mock_diff, mock_file_change,
    };
    use super::*;
    use crate::git::FileStatus;
    use tempfile::TempDir;

    #[test]
    fn coverage_requires_source_evidence_not_shared_directories() {
        for test_path in [
            "src/artifacts/dashboard/tests.rs",
            "src/artifacts/dashboard/tests/unrelated.rs",
            "tests/artifacts/dashboard/unrelated.rs",
            "src/artifacts/dashboard/trends_tests.rs",
        ] {
            let diff = mock_diff(vec![
                mock_file_change(
                    "src/artifacts/dashboard/evidence.rs",
                    FileStatus::Modified,
                    2,
                    1,
                ),
                mock_file_change(test_path, FileStatus::Modified, 2, 1),
            ]);
            let signal = compute_coverage_signal(&[diff], None, None);
            assert_eq!(signal.total_source_files, 1, "{test_path}");
            assert_eq!(signal.covered_count, 0, "{test_path}");
        }
    }

    #[test]
    fn coverage_plural_test_suffix_is_a_matching_test_not_source() {
        let diff = mock_diff(vec![
            mock_file_change(
                "src/artifacts/dashboard/evidence.rs",
                FileStatus::Modified,
                2,
                1,
            ),
            mock_file_change(
                "src/artifacts/dashboard/evidence_tests.rs",
                FileStatus::Modified,
                2,
                1,
            ),
        ]);
        let signal = compute_coverage_signal(&[diff], None, None);
        assert_eq!(signal.total_source_files, 1);
        assert_eq!(signal.covered_count, 1);
        assert_eq!(signal.covered_files[0].2, CoverageMatchTier::High);
    }

    #[test]
    fn coverage_xctest_suffix_pairs_changed_source_and_test() {
        for (source, test) in [
            (
                "Sources/App/Parser.swift",
                "Tests/AppTests/ParserTests.swift",
            ),
            ("src/Parser.swift", "src/ParserTests.swift"),
            (
                "Sources/App/ParserUI.swift",
                "Tests/AppUITests/ParserUITests.swift",
            ),
        ] {
            let diff = mock_diff(vec![
                mock_file_change(source, FileStatus::Modified, 2, 1),
                mock_file_change(test, FileStatus::Modified, 2, 1),
                mock_file_change("macos/AppTests/README.md", FileStatus::Modified, 2, 1),
            ]);
            let signal = compute_coverage_signal(&[diff], None, None);
            assert_eq!(signal.total_source_files, 1, "{test}");
            assert_eq!(signal.covered_count, 1, "{test}");
            assert_eq!(signal.coverage_pct, Some(100), "{test}");
            assert_eq!(signal.covered_files[0].0, source);
            assert_eq!(signal.covered_files[0].1, test);
            assert!(signal.uncovered_files.is_empty());
            assert_eq!(signal.non_code_count, 1);
            let expected_tier = if source.starts_with("src/") {
                CoverageMatchTier::High
            } else {
                CoverageMatchTier::Low
            };
            assert_eq!(signal.covered_files[0].2, expected_tier);
        }
    }

    #[test]
    fn review80_round2_swift_source_and_test_extension_case_matrix() {
        for source_extension in ["swift", "SWIFT", "SwIfT"] {
            for test_extension in ["swift", "SWIFT", "SwIfT"] {
                let source = format!("Sources/App/Parser.{source_extension}");
                let test = format!("Tests/AppTests/ParserTests.{test_extension}");
                let diff = mock_diff(vec![
                    mock_file_change(&source, FileStatus::Modified, 2, 1),
                    mock_file_change(&test, FileStatus::Modified, 2, 1),
                ]);
                let signal = compute_coverage_signal(&[diff], None, None);
                assert_eq!(signal.total_source_files, 1, "{source} / {test}");
                assert_eq!(signal.covered_count, 1, "{source} / {test}");
                assert_eq!(signal.non_code_count, 0, "{source} / {test}");
                assert_eq!(signal.covered_files[0].0, source);
                assert_eq!(signal.covered_files[0].1, test);
            }
        }
        for test in [
            "Tests/AppTests/OtherTests.SWIFT",
            "tests/ParserTests.rs",
            "tests/ParserTests.js",
        ] {
            let diff = mock_diff(vec![
                mock_file_change("Sources/App/Parser.SWIFT", FileStatus::Modified, 2, 1),
                mock_file_change(test, FileStatus::Modified, 2, 1),
            ]);
            let signal = compute_coverage_signal(&[diff], None, None);
            assert_eq!(signal.total_source_files, 1, "{test}");
            assert_eq!(signal.covered_count, 0, "{test}");
            assert_eq!(
                signal.uncovered_files,
                vec!["Sources/App/Parser.SWIFT"],
                "{test}"
            );
        }
    }

    #[test]
    fn review80_xctest_match_accepts_case_insensitive_swift_extension() {
        let diff = mock_diff(vec![
            mock_file_change("Sources/App/Parser.swift", FileStatus::Modified, 2, 1),
            mock_file_change(
                "Tests/AppTests/ParserTests.SWIFT",
                FileStatus::Modified,
                2,
                1,
            ),
        ]);

        let signal = compute_coverage_signal(&[diff], None, None);

        assert_eq!(signal.total_source_files, 1);
        assert_eq!(signal.covered_count, 1);
        assert_eq!(signal.covered_files[0].0, "Sources/App/Parser.swift");
        assert_eq!(
            signal.covered_files[0].1,
            "Tests/AppTests/ParserTests.SWIFT"
        );
    }

    #[test]
    fn coverage_xctest_suffix_does_not_pair_unrelated_files_or_other_languages() {
        for (source, test) in [
            (
                "Sources/App/Parser.swift",
                "Tests/AppTests/OtherTests.swift",
            ),
            (
                "Sources/App/Parser.swift",
                "Tests/AppTests/ParserHelpers.swift",
            ),
            ("Sources/App/Parser.swift", "Tests/AppTests/README.md"),
            ("src/Parser.rs", "tests/ParserTests.rs"),
            ("src/Parser.js", "tests/ParserTests.js"),
            ("src/Parser.swift", "tests/ParserTests.rs"),
        ] {
            let source = mock_file_change(source, FileStatus::Modified, 2, 1);
            let test = mock_file_change(test, FileStatus::Modified, 2, 1);
            assert!(
                find_matching_test(&source, &[&test]).is_none(),
                "{}",
                test.path
            );
        }
    }

    #[test]
    fn coverage_matches_compatible_mixed_extension_language_families() {
        for (source, test) in [
            ("include/foo.hpp", "tests/foo_test.cpp"),
            ("src/foo.c", "tests/foo_test.cpp"),
            ("src/Foo.java", "tests/Foo_test.kt"),
            ("src/Foo.kt", "tests/Foo_test.java"),
        ] {
            let source = mock_file_change(source, FileStatus::Modified, 2, 1);
            let test = mock_file_change(test, FileStatus::Modified, 2, 1);
            assert!(find_matching_test(&source, &[&test]).is_some());
            if source.path.ends_with(".java") || source.path.ends_with(".kt") {
                let contents = HashMap::from([(test.path.clone(), "import example.Foo;".into())]);
                assert!(find_test_by_import(&source, &[&test], &contents).is_some());
            }
        }
        assert!(!compatible_test_language("foo.hpp", "foo_test.rs"));
        assert!(!compatible_test_language("Foo.java", "Foo_test.ts"));
    }

    #[test]
    fn coverage_rejects_cross_language_names_and_imports_but_allows_js_ts() {
        let source = mock_file_change("src/evidence.js", FileStatus::Modified, 2, 1);
        let rust = mock_file_change("src/evidence_tests.rs", FileStatus::Modified, 2, 1);
        let rust_import = mock_file_change("src/tests.rs", FileStatus::Modified, 2, 1);
        let ts = mock_file_change("src/evidence.test.ts", FileStatus::Modified, 2, 1);
        assert!(find_matching_test(&source, &[&rust]).is_none());
        let contents = HashMap::from([(
            rust_import.path.clone(),
            "use super::evidence::*;".to_string(),
        )]);
        assert!(find_test_by_import(&source, &[&rust_import], &contents).is_none());
        assert!(find_matching_test(&source, &[&ts]).is_some());
    }

    #[test]
    fn coverage_retains_explicit_sibling_import_and_helper_alias_evidence() {
        let source = mock_file_change("src/dashboard/evidence.rs", FileStatus::Modified, 2, 1);
        let test = mock_file_change("src/dashboard/tests.rs", FileStatus::Modified, 2, 1);
        let contents = HashMap::from([(
            test.path.clone(),
            "use super::evidence as helper;".to_string(),
        )]);
        assert_eq!(
            find_test_by_import(&source, &[&test], &contents).unwrap().1,
            CoverageMatchTier::Medium
        );
    }

    #[test]
    fn coverage_import_bindings_do_not_impersonate_source_modules() {
        for (source_path, test_path, content) in [
            (
                "src/evidence.rs",
                "src/tests.rs",
                "use super::other as evidence;",
            ),
            (
                "src/evidence.js",
                "src/tests.test.js",
                "import { evidence } from './other';",
            ),
            (
                "src/evidence.py",
                "tests/test_other.py",
                "from other import evidence",
            ),
            (
                "src/evidence.js",
                "src/tests.test.js",
                "const evidence = require('./other');",
            ),
        ] {
            let source = mock_file_change(source_path, FileStatus::Modified, 2, 1);
            let test = mock_file_change(test_path, FileStatus::Modified, 2, 1);
            let contents = HashMap::from([(test.path.clone(), content.to_string())]);
            assert!(
                find_test_by_import(&source, &[&test], &contents).is_none(),
                "{content}"
            );
        }
    }

    #[test]
    fn coverage_delta_identifies_uncovered() {
        let tmp = TempDir::new().unwrap();
        let diff = mock_diff(vec![
            mock_file_change("src/lib.rs", FileStatus::Modified, 10, 5),
            mock_file_change("src/utils.rs", FileStatus::Added, 20, 0),
            mock_file_change("tests/lib_test.rs", FileStatus::Modified, 5, 2),
        ]);

        let signal = compute_coverage_signal(&[diff], None, None);
        generate_coverage_delta(tmp.path(), &signal).unwrap();

        let content = fs::read_to_string(tmp.path().join("coverage-delta.txt")).unwrap();

        assert!(content.contains("src/utils.rs"));
        assert!(content.contains("NO_TEST_CHANGE"));
        assert!(content.contains("lib_test.rs"));
        assert!(content.contains("HAS_TEST_CHANGE"));
        assert!(content.contains("1/2"));
        assert!(content.contains("50%"));
        assert!(content.contains("heuristic"));
        assert!(content.contains("#[cfg(test)]") || content.contains("inline"));
        assert!(content.contains("# Confidence: medium"));
    }

    #[test]
    fn coverage_confidence_medium_when_rust_uncovered() {
        // When Rust source files are uncovered, confidence should be "medium"
        // because inline #[cfg(test)] modules are a known blind spot.
        let diff = mock_diff(vec![
            mock_file_change("src/lib.rs", FileStatus::Modified, 10, 5),
            mock_file_change("src/utils.rs", FileStatus::Added, 20, 0),
        ]);

        let signal = compute_coverage_signal(&[diff], None, None);
        assert_eq!(signal.confidence, "medium");
        assert!(signal.rust_uncovered_count > 0);
    }

    #[test]
    fn coverage_counts_inline_rust_test_modules_as_test_signal() {
        let old_content = "pub fn value() -> u32 { 1 }\n";
        let new_content = "pub fn value() -> u32 { 2 }\n\n\
                           #[cfg(test)]\n\
                           mod tests {\n\
                               #[test]\n\
                               fn value_works() { assert_eq!(super::value(), 2); }\n\
                           }\n";
        let files = &[("src/lib.rs", old_content, new_content)];
        let (_tmp, repo, base_id, target_id) = make_test_repo(files);
        let diff = make_diff_with_ids(
            base_id,
            target_id,
            vec![mock_file_change("src/lib.rs", FileStatus::Modified, 10, 1)],
        );

        let signal = compute_coverage_signal(&[diff], None, Some(&repo));
        assert_eq!(signal.covered_count, 1);
        assert_eq!(signal.coverage_pct, Some(100));
        assert!(signal.uncovered_files.is_empty());
        assert_eq!(
            signal.covered_files[0],
            (
                "src/lib.rs".to_string(),
                "(inline #[cfg(test)])".to_string(),
                CoverageMatchTier::High,
            )
        );
    }

    #[test]
    fn coverage_inline_cfg_test_without_test_fn_not_counted() {
        // A `#[cfg(test)]` import/helper with no `mod tests` + `#[test]` is not
        // local test coverage and must not be counted (false PASS otherwise).
        let old_content = "pub fn value() -> u32 { 1 }\n";
        let new_content = "pub fn value() -> u32 { 2 }\n\n\
                           #[cfg(test)]\n\
                           use std::fmt;\n";
        let files = &[("src/lib.rs", old_content, new_content)];
        let (_tmp, repo, base_id, target_id) = make_test_repo(files);
        let diff = make_diff_with_ids(
            base_id,
            target_id,
            vec![mock_file_change("src/lib.rs", FileStatus::Modified, 2, 1)],
        );

        let signal = compute_coverage_signal(&[diff], None, Some(&repo));
        assert_eq!(signal.uncovered_files, vec!["src/lib.rs"]);
        assert!(signal.coverage_pct.is_some_and(|p| p < 100));
    }

    #[test]
    fn coverage_confidence_high_when_all_covered() {
        let diff = mock_diff(vec![
            mock_file_change("src/lib.rs", FileStatus::Modified, 10, 5),
            mock_file_change("tests/lib_test.rs", FileStatus::Modified, 5, 2),
        ]);

        let signal = compute_coverage_signal(&[diff], None, None);
        assert_eq!(signal.confidence, "high");
    }

    #[test]
    fn artifact_consistency_stem_match_across_different_modules_is_low_confidence() {
        let diff = mock_diff(vec![
            mock_file_change("src/a/util.rs", FileStatus::Modified, 10, 5),
            mock_file_change("tests/b/util_test.rs", FileStatus::Modified, 5, 2),
        ]);

        let signal = compute_coverage_signal(&[diff], None, None);

        assert_eq!(signal.covered_count, 1);
        assert_eq!(
            signal.covered_files[0],
            (
                "src/a/util.rs".to_string(),
                "tests/b/util_test.rs".to_string(),
                CoverageMatchTier::Low,
            )
        );
        assert_eq!(signal.confidence, "medium");
    }

    #[test]
    fn coverage_delta_excludes_non_code_files_from_source_count() {
        let diff = mock_diff(vec![
            mock_file_change("src/lib.rs", FileStatus::Modified, 10, 5),
            mock_file_change("tests/lib_test.rs", FileStatus::Modified, 5, 2),
            mock_file_change(".gitignore", FileStatus::Modified, 1, 0),
            mock_file_change("Makefile", FileStatus::Added, 12, 0),
            mock_file_change("docs/setup_hooks.md", FileStatus::Added, 20, 0),
            mock_file_change("README.md", FileStatus::Modified, 8, 1),
        ]);

        let signal = compute_coverage_signal(&[diff], None, None);
        assert_eq!(signal.total_source_files, 1);
        assert_eq!(signal.covered_count, 1);
        assert_eq!(signal.non_code_count, 4);
        assert_eq!(signal.coverage_pct, Some(100));
    }

    #[test]
    fn coverage_pairs_python_and_shell_selftest_suites() {
        let diff = mock_diff(vec![
            mock_file_change("hooks/pre_commit.py", FileStatus::Modified, 25, 4),
            mock_file_change("hooks/pre_commit-selftest.py", FileStatus::Modified, 30, 2),
            mock_file_change("hooks/post_merge.py", FileStatus::Modified, 18, 1),
            mock_file_change("hooks/post_merge-selftest.py", FileStatus::Modified, 22, 0),
            mock_file_change("hooks/pre_push.py", FileStatus::Added, 40, 0),
            mock_file_change("hooks/pre_push-selftest.py", FileStatus::Added, 35, 0),
            mock_file_change("scripts/installer.sh", FileStatus::Modified, 15, 3),
            mock_file_change("scripts/installer-selftest.sh", FileStatus::Modified, 20, 2),
        ]);

        let signal = compute_coverage_signal(&[diff], None, None);
        assert_eq!(signal.total_source_files, 4);
        assert_eq!(signal.covered_count, 4);
        assert_eq!(signal.non_code_count, 0);
        assert_eq!(signal.coverage_pct, Some(100));
        assert!(signal.uncovered_files.is_empty());
        assert_eq!(signal.confidence, "high");
        assert!(
            signal
                .covered_files
                .iter()
                .all(|(_, _, tier)| *tier == CoverageMatchTier::High)
        );
        assert!(signal.covered_files.contains(&(
            "scripts/installer.sh".to_string(),
            "scripts/installer-selftest.sh".to_string(),
            CoverageMatchTier::High,
        )));
    }

    #[test]
    fn coverage_pairs_underscore_and_dot_selftest_and_flags_untested_shell_script() {
        let diff = mock_diff(vec![
            mock_file_change("hooks/check.py", FileStatus::Modified, 10, 2),
            mock_file_change("hooks/check_selftest.py", FileStatus::Modified, 12, 1),
            mock_file_change("install.sh", FileStatus::Modified, 10, 2),
            mock_file_change("install.selftest.sh", FileStatus::Modified, 12, 1),
            mock_file_change("scripts/deploy.sh", FileStatus::Modified, 8, 1),
        ]);

        let signal = compute_coverage_signal(&[diff], None, None);
        assert_eq!(signal.total_source_files, 3);
        assert_eq!(signal.covered_count, 2);
        assert_eq!(signal.non_code_count, 0);
        assert_eq!(signal.coverage_pct, Some(66));
        assert_eq!(signal.uncovered_files, vec!["scripts/deploy.sh"]);
        assert!(signal.covered_files.contains(&(
            "hooks/check.py".to_string(),
            "hooks/check_selftest.py".to_string(),
            CoverageMatchTier::High,
        )));
        assert!(signal.covered_files.contains(&(
            "install.sh".to_string(),
            "install.selftest.sh".to_string(),
            CoverageMatchTier::High,
        )));
    }

    #[test]
    fn coverage_pairs_mixed_case_selftest_suffixes() {
        for (source, test) in [
            ("install.sh", "install-SelfTest.sh"),
            ("install.sh", "install.SelfTest.sh"),
            ("hooks/check.py", "hooks/check_SELFTEST.py"),
        ] {
            let diff = mock_diff(vec![
                mock_file_change(source, FileStatus::Modified, 10, 2),
                mock_file_change(test, FileStatus::Modified, 12, 1),
            ]);
            let signal = compute_coverage_signal(&[diff], None, None);
            assert_eq!(signal.total_source_files, 1, "{source} / {test}");
            assert_eq!(signal.covered_count, 1, "{source} / {test}");
            assert!(signal.uncovered_files.is_empty(), "{source} / {test}");
            assert_eq!(
                signal.covered_files,
                vec![(
                    source.to_string(),
                    test.to_string(),
                    CoverageMatchTier::High,
                )],
                "{source} / {test}"
            );
        }
    }

    #[test]
    fn coverage_shell_import_recovery_matches_source_and_dot_commands() {
        let source = mock_file_change("scripts/deploy.sh", FileStatus::Modified, 10, 2);
        let test = mock_file_change("tests/smoke.sh", FileStatus::Modified, 15, 1);

        for line in [
            "source ./scripts/deploy.sh",
            "  source   \"$ROOT/scripts/deploy.sh\"",
            "source '${SCRIPT_DIR}/deploy.sh' --dry-run",
            ". ./scripts/deploy.sh",
            "  .   \"./scripts/deploy.sh\" # load helper",
            "source -- ./scripts/deploy.sh",
            ". $(dirname \"$0\")/deploy.sh",
        ] {
            let content = format!("#!/usr/bin/env bash\nset -euo pipefail\n{line}\n");
            let contents = HashMap::from([(test.path.clone(), content)]);
            let matched = find_test_by_import(&source, &[&test], &contents);
            assert_eq!(
                matched.map(|(fc, tier)| (fc.path.as_str(), tier)),
                Some(("tests/smoke.sh", CoverageMatchTier::Medium)),
                "expected shell import match for: {line}"
            );
        }

        // End-to-end via compute_coverage_signal with on-disk test content
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join("tests")).unwrap();
        fs::write(
            tmp.path().join("tests/smoke.sh"),
            "#!/usr/bin/env bash\n. \"./scripts/deploy.sh\"\n",
        )
        .unwrap();
        let diff = mock_diff(vec![source.clone(), test.clone()]);
        let signal = compute_coverage_signal(&[diff], Some(tmp.path()), None);
        assert_eq!(signal.covered_count, 1);
        assert!(signal.uncovered_files.is_empty());
        assert_eq!(
            signal.covered_files,
            vec![(
                "scripts/deploy.sh".to_string(),
                "tests/smoke.sh".to_string(),
                CoverageMatchTier::Medium,
            )]
        );
    }

    #[test]
    fn coverage_shell_import_recovery_ignores_comments_prose_and_unrelated_lines() {
        let source = mock_file_change("scripts/deploy.sh", FileStatus::Modified, 10, 2);
        let test = mock_file_change("tests/smoke.sh", FileStatus::Modified, 15, 1);

        for line in [
            "# source ./scripts/deploy.sh",
            "# . ./scripts/deploy.sh",
            "echo \"source ./scripts/deploy.sh\"",
            "source_file=\"./scripts/deploy.sh\"",
            "./scripts/deploy.sh",
            "source ./scripts/other.sh # ./scripts/deploy.sh",
            ". ./scripts/other-deploy.sh",
            ". ./scripts/deploy_helper.sh",
            ". deploy is a plain sentence",
            ". # ./scripts/deploy.sh",
            "source \"./scripts/deploy.sh",
        ] {
            let content = format!("#!/usr/bin/env bash\n{line}\n");
            let contents = HashMap::from([(test.path.clone(), content)]);
            assert!(
                find_test_by_import(&source, &[&test], &contents).is_none(),
                "unexpected shell import match for: {line}"
            );
        }
    }

    #[test]
    fn coverage_ghost_test_detects_orphaned_shell_selftest() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join("scripts")).unwrap();
        fs::write(
            tmp.path().join("scripts/installer-selftest.sh"),
            "#!/usr/bin/env sh\n",
        )
        .unwrap();

        let diff = mock_diff(vec![mock_file_change(
            "scripts/installer.sh",
            FileStatus::Deleted,
            20,
            0,
        )]);

        let signal = compute_coverage_signal(&[diff], Some(tmp.path()), None);
        assert_eq!(
            signal.ghost_tests,
            vec![(
                "scripts/installer.sh".to_string(),
                "scripts/installer-selftest.sh".to_string(),
            )]
        );
    }

    #[test]
    fn coverage_ghost_test_detects_dot_selftest_under_tests_and_rust_selftest() {
        // tests/{stem}.selftest.{ext}
        let tmp_sh = TempDir::new().unwrap();
        fs::create_dir_all(tmp_sh.path().join("tests")).unwrap();
        fs::write(
            tmp_sh.path().join("tests/deploy.selftest.sh"),
            "#!/usr/bin/env sh\n",
        )
        .unwrap();
        let diff_sh = mock_diff(vec![mock_file_change(
            "scripts/deploy.sh",
            FileStatus::Deleted,
            15,
            0,
        )]);
        let signal_sh = compute_coverage_signal(&[diff_sh], Some(tmp_sh.path()), None);
        assert_eq!(
            signal_sh.ghost_tests,
            vec![(
                "scripts/deploy.sh".to_string(),
                "tests/deploy.selftest.sh".to_string(),
            )]
        );

        // Rust selftest: src/parser-selftest.rs
        let tmp_rs = TempDir::new().unwrap();
        fs::create_dir_all(tmp_rs.path().join("src")).unwrap();
        fs::write(
            tmp_rs.path().join("src/parser-selftest.rs"),
            "#[test] fn t() {}\n",
        )
        .unwrap();
        let diff_rs = mock_diff(vec![mock_file_change(
            "src/parser.rs",
            FileStatus::Deleted,
            20,
            0,
        )]);
        let signal_rs = compute_coverage_signal(&[diff_rs], Some(tmp_rs.path()), None);
        assert_eq!(
            signal_rs.ghost_tests,
            vec![(
                "src/parser.rs".to_string(),
                "src/parser-selftest.rs".to_string(),
            )]
        );

        // Rust selftest under tests/: tests/parser.selftest.rs
        let tmp_rs_tests = TempDir::new().unwrap();
        fs::create_dir_all(tmp_rs_tests.path().join("tests")).unwrap();
        fs::write(
            tmp_rs_tests.path().join("tests/parser.selftest.rs"),
            "#[test] fn t() {}\n",
        )
        .unwrap();
        let diff_rs_tests = mock_diff(vec![mock_file_change(
            "src/parser.rs",
            FileStatus::Deleted,
            20,
            0,
        )]);
        let signal_rs_tests =
            compute_coverage_signal(&[diff_rs_tests], Some(tmp_rs_tests.path()), None);
        assert_eq!(
            signal_rs_tests.ghost_tests,
            vec![(
                "src/parser.rs".to_string(),
                "tests/parser.selftest.rs".to_string(),
            )]
        );
    }

    #[test]
    fn coverage_pairs_case_insensitive_shell_extension() {
        let diff = mock_diff(vec![
            mock_file_change("installer.sh", FileStatus::Modified, 10, 2),
            mock_file_change("installer-selftest.SH", FileStatus::Modified, 12, 1),
        ]);
        let signal = compute_coverage_signal(&[diff], None, None);
        assert_eq!(signal.total_source_files, 1);
        assert_eq!(signal.covered_count, 1);
        assert!(signal.uncovered_files.is_empty());
        assert_eq!(
            signal.covered_files,
            vec![(
                "installer.sh".to_string(),
                "installer-selftest.SH".to_string(),
                CoverageMatchTier::High,
            )]
        );
        assert!(compatible_test_language(
            "installer.sh",
            "installer-selftest.SH"
        ));
        assert!(!compatible_test_language(
            "src/parser.rs",
            "src/parser-selftest.RS"
        ));
        assert!(!compatible_test_language(
            "hooks/check.py",
            "hooks/check-selftest.PY"
        ));
    }

    #[test]
    fn coverage_shell_word_boundaries_handle_redirections_and_midword_hash() {
        let source = mock_file_change("scripts/deploy.sh", FileStatus::Modified, 10, 2);
        let test = mock_file_change("tests/smoke.sh", FileStatus::Modified, 15, 1);

        for line in [
            "source ./scripts/deploy.sh>/dev/null",
            "source ./scripts/deploy.sh</dev/null",
            ". $(cat <foo)/deploy.sh",
        ] {
            let content = format!("#!/usr/bin/env bash\n{line}\n");
            let contents = HashMap::from([(test.path.clone(), content)]);
            let matched = find_test_by_import(&source, &[&test], &contents);
            assert_eq!(
                matched.map(|(fc, tier)| (fc.path.as_str(), tier)),
                Some(("tests/smoke.sh", CoverageMatchTier::Medium)),
                "expected shell import match for: {line}"
            );
        }

        for line in [
            "source ./scripts/deploy.sh#unused",
            "source -- # ./scripts/deploy.sh",
            ". # ./scripts/deploy.sh",
        ] {
            let content = format!("#!/usr/bin/env bash\n{line}\n");
            let contents = HashMap::from([(test.path.clone(), content)]);
            assert!(
                find_test_by_import(&source, &[&test], &contents).is_none(),
                "unexpected shell import match for: {line}"
            );
        }
    }

    #[test]
    fn coverage_ghost_test_detects_mixed_case_selftest_suffix_and_sh_ext() {
        // Deleted install.sh with on-disk install-SelfTest.sh
        let tmp_local = TempDir::new().unwrap();
        fs::write(
            tmp_local.path().join("install-SelfTest.sh"),
            "#!/usr/bin/env sh\n",
        )
        .unwrap();
        let diff_local = mock_diff(vec![mock_file_change(
            "install.sh",
            FileStatus::Deleted,
            20,
            0,
        )]);
        let signal_local = compute_coverage_signal(&[diff_local], Some(tmp_local.path()), None);
        assert_eq!(
            signal_local.ghost_tests,
            vec![("install.sh".to_string(), "install-SelfTest.sh".to_string())]
        );

        // Uppercase .SH extension for shell selftest
        let tmp_ext = TempDir::new().unwrap();
        fs::create_dir_all(tmp_ext.path().join("scripts")).unwrap();
        fs::write(
            tmp_ext.path().join("scripts/install-SelfTest.SH"),
            "#!/usr/bin/env sh\n",
        )
        .unwrap();
        let diff_ext = mock_diff(vec![mock_file_change(
            "scripts/install.sh",
            FileStatus::Deleted,
            20,
            0,
        )]);
        let signal_ext = compute_coverage_signal(&[diff_ext], Some(tmp_ext.path()), None);
        assert_eq!(
            signal_ext.ghost_tests,
            vec![(
                "scripts/install.sh".to_string(),
                "scripts/install-SelfTest.SH".to_string(),
            )]
        );

        // Flat tests/ dir with uppercase selftest suffix
        let tmp_flat = TempDir::new().unwrap();
        fs::create_dir_all(tmp_flat.path().join("tests")).unwrap();
        fs::write(
            tmp_flat.path().join("tests/install_SELFTEST.sh"),
            "#!/usr/bin/env sh\n",
        )
        .unwrap();
        let diff_flat = mock_diff(vec![mock_file_change(
            "scripts/install.sh",
            FileStatus::Deleted,
            20,
            0,
        )]);
        let signal_flat = compute_coverage_signal(&[diff_flat], Some(tmp_flat.path()), None);
        assert_eq!(
            signal_flat.ghost_tests,
            vec![(
                "scripts/install.sh".to_string(),
                "tests/install_SELFTEST.sh".to_string(),
            )]
        );

        // Exact stem case is required; wrong stem case does not match
        let tmp_stem_case = TempDir::new().unwrap();
        fs::write(
            tmp_stem_case.path().join("INSTALL-selftest.sh"),
            "#!/usr/bin/env sh\n",
        )
        .unwrap();
        let diff_stem_case = mock_diff(vec![mock_file_change(
            "install.sh",
            FileStatus::Deleted,
            20,
            0,
        )]);
        let signal_stem_case =
            compute_coverage_signal(&[diff_stem_case], Some(tmp_stem_case.path()), None);
        assert!(signal_stem_case.ghost_tests.is_empty());

        // Non-shell extension case is not loosened
        let tmp_rs_ext = TempDir::new().unwrap();
        fs::create_dir_all(tmp_rs_ext.path().join("src")).unwrap();
        fs::write(
            tmp_rs_ext.path().join("src/parser-SelfTest.RS"),
            "#[test] fn t() {}\n",
        )
        .unwrap();
        let diff_rs_ext = mock_diff(vec![mock_file_change(
            "src/parser.rs",
            FileStatus::Deleted,
            20,
            0,
        )]);
        let signal_rs_ext = compute_coverage_signal(&[diff_rs_ext], Some(tmp_rs_ext.path()), None);
        assert!(signal_rs_ext.ghost_tests.is_empty());
    }

    #[test]
    fn coverage_ghost_test_mirrors_only_exact_src_path_component() {
        // Selftest mirror: src/srclib/parser.rs -> tests/srclib/parser-selftest.rs
        let tmp_selftest = TempDir::new().unwrap();
        fs::create_dir_all(tmp_selftest.path().join("tests/srclib")).unwrap();
        fs::write(
            tmp_selftest.path().join("tests/srclib/parser-selftest.rs"),
            "#[test] fn t() {}\n",
        )
        .unwrap();
        let diff_selftest = mock_diff(vec![mock_file_change(
            "src/srclib/parser.rs",
            FileStatus::Deleted,
            20,
            0,
        )]);
        let signal_selftest =
            compute_coverage_signal(&[diff_selftest], Some(tmp_selftest.path()), None);
        assert_eq!(
            signal_selftest.ghost_tests,
            vec![(
                "src/srclib/parser.rs".to_string(),
                "tests/srclib/parser-selftest.rs".to_string(),
            )]
        );

        // Legacy mirror: src/srclib/parser.rs -> tests/srclib/parser.rs
        let tmp_legacy = TempDir::new().unwrap();
        fs::create_dir_all(tmp_legacy.path().join("tests/srclib")).unwrap();
        fs::write(
            tmp_legacy.path().join("tests/srclib/parser.rs"),
            "#[test] fn t() {}\n",
        )
        .unwrap();
        let diff_legacy = mock_diff(vec![mock_file_change(
            "src/srclib/parser.rs",
            FileStatus::Deleted,
            20,
            0,
        )]);
        let signal_legacy = compute_coverage_signal(&[diff_legacy], Some(tmp_legacy.path()), None);
        assert_eq!(
            signal_legacy.ghost_tests,
            vec![(
                "src/srclib/parser.rs".to_string(),
                "tests/srclib/parser.rs".to_string(),
            )]
        );

        // Must not rewrite substring "src" inside "srclib" to "testslib"
        let tmp_wrong = TempDir::new().unwrap();
        fs::create_dir_all(tmp_wrong.path().join("tests/testslib")).unwrap();
        fs::write(
            tmp_wrong.path().join("tests/testslib/parser.rs"),
            "#[test] fn t() {}\n",
        )
        .unwrap();
        let diff_wrong = mock_diff(vec![mock_file_change(
            "src/srclib/parser.rs",
            FileStatus::Deleted,
            20,
            0,
        )]);
        let signal_wrong = compute_coverage_signal(&[diff_wrong], Some(tmp_wrong.path()), None);
        assert!(signal_wrong.ghost_tests.is_empty());
    }

    #[test]
    fn coverage_signal_only_warns_about_inline_rust_tests_when_rust_files_are_uncovered() {
        let uncovered = compute_coverage_signal(
            &[mock_diff(vec![mock_file_change(
                "src/lib.rs",
                FileStatus::Modified,
                10,
                2,
            )])],
            None,
            None,
        );
        assert_eq!(uncovered.confidence, "medium");
        assert!(
            uncovered
                .limitations
                .iter()
                .any(|item| item.contains("Inline #[cfg(test)] modules"))
        );

        let covered = compute_coverage_signal(
            &[mock_diff(vec![
                mock_file_change("src/lib.rs", FileStatus::Modified, 10, 2),
                mock_file_change("tests/lib_test.rs", FileStatus::Modified, 5, 1),
            ])],
            None,
            None,
        );
        assert_eq!(covered.confidence, "high");
        assert!(
            !covered
                .limitations
                .iter()
                .any(|item| item.contains("Inline #[cfg(test)] modules"))
        );
    }

    #[test]
    fn coverage_signal_import_recovery_respects_underscore_identifier_boundaries() {
        let (_tmp, repo, base_id, target_id) = make_test_repo(&[
            (
                "src/api.rs",
                "pub fn api() {}\n",
                "pub fn api() -> bool { true }\n",
            ),
            (
                "tests/client.rs",
                "use api_client::Client;\n\n#[test]\nfn works() {}\n",
                "use api_client::Client;\n\n#[test]\nfn works() {\n    let _ = Client::new();\n}\n",
            ),
        ]);
        let diff = make_diff_with_ids(
            base_id,
            target_id,
            vec![
                mock_file_change("src/api.rs", FileStatus::Modified, 1, 1),
                mock_file_change("tests/client.rs", FileStatus::Modified, 2, 1),
            ],
        );

        let signal = compute_coverage_signal(&[diff], None, Some(&repo));

        assert_eq!(signal.covered_count, 0);
        assert_eq!(signal.uncovered_files, vec!["src/api.rs"]);
    }

    #[test]
    fn coverage_inline_cfg_test_counts_as_covered() {
        // A changed source file carrying an inline #[cfg(test)] module is
        // self-tested; the filename heuristic alone misses it (TOOLING-11).
        let new = "pub fn add(a: i32, b: i32) -> i32 { a + b }\n\
                   #[cfg(test)]\n\
                   mod tests {\n    #[test]\n    fn t() { assert_eq!(super::add(1, 1), 2); }\n}\n";
        let (_tmp, repo, base_id, target_id) = make_test_repo(&[(
            "src/calc.rs",
            "pub fn add(a: i32, b: i32) -> i32 { a + b }\n",
            new,
        )]);
        let diff = make_diff_with_ids(
            base_id,
            target_id,
            vec![mock_file_change("src/calc.rs", FileStatus::Modified, 5, 0)],
        );

        let signal = compute_coverage_signal(&[diff], None, Some(&repo));
        assert!(signal.inline_tests_checked);
        assert_eq!(signal.inline_tested_count, 1);
        assert!(
            signal.uncovered_files.is_empty(),
            "inline-tested file must not be counted as uncovered"
        );
        assert_eq!(signal.coverage_pct, Some(100));
        assert!(
            signal
                .covered_files
                .iter()
                .any(|(s, t, _)| s == "src/calc.rs" && t.contains("inline")),
            "inline-tested file should appear as covered with an inline label"
        );
    }

    #[test]
    fn coverage_inline_cfg_test_helper_only_not_counted() {
        // A `#[cfg(test)]` attribute on a mere import/helper, with NO `#[test]`,
        // must NOT count the file as self-covered (would be a false PASS).
        let new = "pub fn add(a: i32, b: i32) -> i32 { a + b }\n\
                   #[cfg(test)]\n\
                   use std::fmt;\n";
        let (_tmp, repo, base_id, target_id) = make_test_repo(&[(
            "src/calc.rs",
            "pub fn add(a: i32, b: i32) -> i32 { a + b }\n",
            new,
        )]);
        let diff = make_diff_with_ids(
            base_id,
            target_id,
            vec![mock_file_change("src/calc.rs", FileStatus::Modified, 2, 0)],
        );

        let signal = compute_coverage_signal(&[diff], None, Some(&repo));
        assert!(signal.inline_tests_checked);
        assert_eq!(
            signal.inline_tested_count, 0,
            "a cfg(test) import without #[test] must not count as inline-tested"
        );
        assert_eq!(signal.uncovered_files, vec!["src/calc.rs"]);
        assert!(signal.coverage_pct.is_some_and(|p| p < 100));
    }

    #[test]
    fn coverage_delta_empty_reports_not_measured_not_100() {
        let tmp = TempDir::new().unwrap();
        let diff = mock_diff(vec![]);

        let signal = compute_coverage_signal(&[diff], None, None);
        assert_eq!(
            signal.coverage_pct, None,
            "0/0 must be an absent measurement, not a percentage"
        );
        generate_coverage_delta(tmp.path(), &signal).unwrap();

        let content = fs::read_to_string(tmp.path().join("coverage-delta.txt")).unwrap();
        assert!(content.contains("0/0"));
        assert!(
            content.contains(COVERAGE_NOT_MEASURED),
            "empty scan must be labelled '{COVERAGE_NOT_MEASURED}', got:\n{content}"
        );
        assert!(
            !content.contains("100%"),
            "empty scan must never claim 100% coverage, got:\n{content}"
        );
    }

    #[test]
    fn coverage_zero_of_n_is_a_real_zero_percent_measurement() {
        // 0/N (N > 0) IS a measurement: source changed, no test changed.
        // It must stay 0%, not degrade into "not measured".
        let diff = mock_diff(vec![
            mock_file_change("src/lib.rs", FileStatus::Modified, 10, 5),
            mock_file_change("src/utils.rs", FileStatus::Added, 20, 0),
        ]);

        let signal = compute_coverage_signal(&[diff], None, None);
        assert_eq!(signal.total_source_files, 2);
        assert_eq!(signal.covered_count, 0);
        assert_eq!(signal.coverage_pct, Some(0));

        let tmp = TempDir::new().unwrap();
        generate_coverage_delta(tmp.path(), &signal).unwrap();
        let content = fs::read_to_string(tmp.path().join("coverage-delta.txt")).unwrap();
        assert!(content.contains("0/2"));
        assert!(
            content.contains("(0%)"),
            "0/N must render as a real 0%, got:\n{content}"
        );
        assert!(!content.contains(COVERAGE_NOT_MEASURED));
    }

    #[test]
    fn coverage_text_and_struct_are_consistent() {
        // Guard test: the text artifact and the structured CoverageDelta
        // must report the same numbers when derived from the same signal.
        let diff = mock_diff(vec![
            mock_file_change("src/lib.rs", FileStatus::Modified, 10, 5),
            mock_file_change("src/utils.rs", FileStatus::Added, 20, 0),
            mock_file_change("tests/lib_test.rs", FileStatus::Modified, 5, 2),
        ]);

        let signal = compute_coverage_signal(&[diff], None, None);
        let delta = CoverageDelta::from_signal(&signal);

        let tmp = TempDir::new().unwrap();
        generate_coverage_delta(tmp.path(), &signal).unwrap();
        let text = fs::read_to_string(tmp.path().join("coverage-delta.txt")).unwrap();

        // Text must contain the same numbers as structured
        assert!(
            text.contains(&format!("{}/{}", delta.covered_count, delta.total_source)),
            "Text artifact must show {}/{} but got:\n{}",
            delta.covered_count,
            delta.total_source,
            text
        );
        assert!(
            text.contains(&format_coverage_pct(delta.pct)),
            "Text artifact must show {} but got:\n{}",
            format_coverage_pct(delta.pct),
            text
        );
        assert!(
            text.contains(&format!("Confidence: {}", signal.confidence)),
            "Text artifact must show Confidence: {} but got:\n{}",
            signal.confidence,
            text
        );

        // Structured delta must match signal
        assert_eq!(delta.covered_count, signal.covered_count);
        assert_eq!(delta.total_source, signal.total_source_files);
        assert_eq!(delta.pct, signal.coverage_pct);
    }

    #[test]
    fn coverage_ghost_test_deleted_source_test_remains() {
        let tmp = TempDir::new().unwrap();
        // Create a physical test file so the scanner finds it
        fs::create_dir_all(tmp.path().join("src/foo")).unwrap();
        fs::write(tmp.path().join("src/foo/bar_test.rs"), "test code").unwrap();

        let diff = mock_diff(vec![mock_file_change(
            "src/foo/bar.rs",
            FileStatus::Deleted,
            10,
            5,
        )]);

        let signal = compute_coverage_signal(&[diff], Some(tmp.path()), None);
        assert_eq!(signal.ghost_tests.len(), 1);
        assert_eq!(signal.ghost_tests[0].0, "src/foo/bar.rs");
        assert_eq!(signal.ghost_tests[0].1, "src/foo/bar_test.rs");

        generate_coverage_delta(tmp.path(), &signal).unwrap();
        let content = fs::read_to_string(tmp.path().join("coverage-delta.txt")).unwrap();
        assert!(content.contains("ORPHANED_TEST_DETECTED"));
        assert!(content.contains("src/foo/bar.rs -> likely ghost test: src/foo/bar_test.rs"));
    }

    #[test]
    fn coverage_ghost_test_deleted_source_and_test_together() {
        let tmp = TempDir::new().unwrap();
        // Even if physical file existed, git diff includes the deletion of the test file.
        // But since we simulate tempfs, let's not create it (meaning it was deleted).
        let diff = mock_diff(vec![
            mock_file_change("src/api.rs", FileStatus::Deleted, 10, 5),
            mock_file_change("src/api_test.rs", FileStatus::Deleted, 10, 5),
        ]);

        let signal = compute_coverage_signal(&[diff], Some(tmp.path()), None);
        // Both were deleted, diff hygiene is clean.
        assert_eq!(signal.ghost_tests.len(), 0);
    }

    #[test]
    fn coverage_ghost_test_deleted_source_no_test_ever() {
        let tmp = TempDir::new().unwrap();
        let diff = mock_diff(vec![mock_file_change(
            "src/main.rs",
            FileStatus::Deleted,
            10,
            5,
        )]);

        let signal = compute_coverage_signal(&[diff], Some(tmp.path()), None);
        // Source deleted, and there happens to be NO test for it on disk anyway.
        assert_eq!(signal.ghost_tests.len(), 0);
        let delta = CoverageDelta::from_signal(&signal);
        assert_eq!(delta.ghost_tests.len(), 0);
    }

    #[test]
    fn coverage_ghost_test_multiple_deleted() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join("src")).unwrap();
        fs::write(tmp.path().join("src/a_test.rs"), "test code").unwrap();
        fs::write(tmp.path().join("src/b_test.rs"), "test code").unwrap();

        let diff = mock_diff(vec![
            mock_file_change("src/a.rs", FileStatus::Deleted, 10, 5),
            mock_file_change("src/b.rs", FileStatus::Deleted, 10, 5),
            mock_file_change("src/c.rs", FileStatus::Deleted, 10, 5),
        ]);

        let signal = compute_coverage_signal(&[diff], Some(tmp.path()), None);
        // 'a' i 'b' osierocone, 'c' w ogóle nie miał testów.
        assert_eq!(signal.ghost_tests.len(), 2);
    }
}
