//! Coverage delta — cross-reference changed source with test files.

use super::common::{
    contains_token_match, is_non_code_file, parse_diff_git_target_path, parse_plus_header_path,
};
use super::coverage_js_ts::{JsTsTestIndex, is_js_ts_file};
use super::coverage_script_paths::ScriptPathTestCache;
use crate::git::{Diff, FileChange, Repository};
use crate::owned_output::fs;
use crate::paths::normalize_path_display;
use crate::regression::tests::is_test_file;
use crate::rust_source::SourceScanner;
use anyhow::Result;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as FmtWrite;
use std::path::{Component, Path};

// ── Coverage match tiers ─────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CoverageMatchTier {
    High,   // exact stem match, path-mirrored, or verified inline test hunk
    Medium, // explicit import or internal Rust module test recovery
    Low, // low-confidence heuristic (keyword overlap, cross-module stem, or Rust integration crate+symbol)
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

/// Compute coverage signal from diffs without pre-generated patch slices
/// (resolves per-file patches via libgit2 when commit IDs and repository are available).
pub fn compute_coverage_signal(
    diffs: &[Diff],
    repo_root: Option<&Path>,
    repo: Option<&Repository>,
) -> CoverageSignal {
    compute_coverage_signal_with_patches(diffs, repo_root, repo, &[])
}

/// Compute coverage signal using pre-generated unified diff patch texts when available.
///
/// Passing `patch_texts` avoids re-diffing each `.rs` file through libgit2 during
/// pack generation while still inspecting exact added hunks for Rust inline tests
/// and touched symbols for Rust module/integration test pairing.
pub fn compute_coverage_signal_with_patches(
    diffs: &[Diff],
    repo_root: Option<&Path>,
    repo: Option<&Repository>,
    patch_texts: &[String],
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

    let mut filename_covered: Vec<(&FileChange, &FileChange, CoverageMatchTier)> = Vec::new();
    let mut uncovered: Vec<&FileChange> = Vec::new();

    // Filename heuristic, path-mirrored names, and filename keyword overlap.
    for src in &source_files {
        if let Some((test, tier)) = find_matching_test(src, &test_files) {
            filename_covered.push((*src, test, tier));
        } else {
            uncovered.push(*src);
        }
    }

    let target_commit = diffs.first().map(|d| d.target_commit_id.as_str());
    let base_commit = diffs.first().map(|d| d.base_commit_id.as_str());
    let read_file = |path: &str| -> Option<String> {
        if let (Some(r), Some(commit)) = (repo, target_commit) {
            r.file_at_commit(commit, path).ok()
        } else if let Some(root) = repo_root {
            std::fs::read_to_string(root.join(path)).ok()
        } else {
            None
        }
    };

    let patch_slices: Vec<&str> = patch_texts.iter().map(String::as_str).collect();
    let has_precomputed_patches = patch_slices.iter().any(|s| !s.is_empty());
    let indexed_patches = if has_precomputed_patches {
        index_patch_sections(&patch_slices)
    } else {
        HashMap::new()
    };
    let mut cached_file_patches: HashMap<String, String> = HashMap::new();
    let mut cached_src_contents: HashMap<String, String> = HashMap::new();

    // Strategy 5 (import, JS/TS module resolution, & Rust module/integration recovery):
    // content-backed matching for still-uncovered files and verification/upgrade of
    // low-confidence JS/TS filename heuristics.
    let mut covered: Vec<(&FileChange, &FileChange, CoverageMatchTier)> =
        Vec::with_capacity(filename_covered.len());
    let mut used_import_recovery = false;
    let mut used_js_ts_import_recovery = false;
    let mut used_js_ts_indirect_recovery = false;
    let mut used_js_ts_unresolved_recovery = false;
    let mut used_rust_integration_recovery = false;
    let mut used_script_path_recovery = false;
    if repo_root.is_some() || repo.is_some() {
        let mut test_contents: HashMap<String, String> = HashMap::new();
        let mut rust_test_code_only: HashMap<String, String> = HashMap::new();
        for test in &test_files {
            if let Some(c) = read_file(&test.path) {
                if test.path.ends_with(".rs") {
                    rust_test_code_only.insert(test.path.clone(), rust_code_only(&c));
                }
                test_contents.insert(test.path.clone(), c);
            }
        }

        let mut js_ts_index = JsTsTestIndex::build(&test_files, &test_contents, &read_file);
        js_ts_index.resolve_sources(&source_files, &read_file);

        // Re-evaluate low-confidence JS/TS pairs from Strategies 1-3:
        // - upgrade to Medium when a changed JS/TS test has a sound import link
        //   (relative/barrel, same-package alias, or real package name) to `src.path`,
        // - veto the pair (move `src` to `uncovered`, where strict 1-hop indirect
        //   matching may still apply) only when the matched test fully mocks the
        //   source or imports a same-named twin module instead; an unresolvable
        //   specifier is never that evidence.
        for (src, matched_test, tier) in filename_covered {
            // A test module the source itself declares outranks any name or
            // import guess.
            if src.path.ends_with(".rs") {
                if !cached_src_contents.contains_key(&src.path)
                    && let Some(content) = read_file(&src.path)
                {
                    cached_src_contents.insert(src.path.clone(), content);
                }
                if let Some(test) = find_declared_test_module(
                    src,
                    &test_files,
                    cached_src_contents.get(&src.path).map(String::as_str),
                    &rust_test_code_only,
                ) {
                    covered.push((src, test, CoverageMatchTier::High));
                    continue;
                }
            }
            if is_js_ts_file(&src.path) && tier == CoverageMatchTier::Low {
                if let Some(best_test) =
                    js_ts_index.find_direct_or_barrel_test(src, &test_files, &read_file)
                {
                    used_js_ts_import_recovery = true;
                    covered.push((src, best_test, CoverageMatchTier::Medium));
                    continue;
                }
                // Keep the first filename candidate that survives the veto;
                // only when every candidate is vetoed is the source uncovered.
                let kept = filename_match_candidates(src, &test_files)
                    .into_iter()
                    .map(|(test, _)| test)
                    .find(|test| {
                        !js_ts_index
                            .should_veto_low_filename_match(&src.path, &test.path, &read_file)
                    });
                match kept {
                    Some(test) => covered.push((src, test, CoverageMatchTier::Low)),
                    None => uncovered.push(src),
                }
                continue;
            }
            covered.push((src, matched_test, tier));
        }

        let mut cargo_crate_names: HashMap<String, Option<String>> = HashMap::new();
        let mut script_path_cache = ScriptPathTestCache::new(&test_files, &test_contents);
        let mut import_recovered: Vec<(&FileChange, &FileChange, CoverageMatchTier)> = Vec::new();
        for src in &uncovered {
            if is_js_ts_file(&src.path) {
                if let Some(test) =
                    js_ts_index.find_direct_or_barrel_test(src, &test_files, &read_file)
                {
                    used_js_ts_import_recovery = true;
                    import_recovered.push((*src, test, CoverageMatchTier::Medium));
                } else if let Some(test) =
                    js_ts_index.find_indirect_test(src, &test_files, &read_file)
                {
                    used_js_ts_indirect_recovery = true;
                    import_recovered.push((*src, test, CoverageMatchTier::Low));
                } else if let Some(test) =
                    js_ts_index.find_unresolved_import_test(src, &test_files, &read_file)
                {
                    used_js_ts_unresolved_recovery = true;
                    import_recovered.push((*src, test, CoverageMatchTier::Low));
                }
                continue;
            }
            if src.path.ends_with(".rs") {
                if !cached_src_contents.contains_key(&src.path)
                    && let Some(content) = read_file(&src.path)
                {
                    cached_src_contents.insert(src.path.clone(), content);
                }
                if let Some(test) = find_declared_test_module(
                    src,
                    &test_files,
                    cached_src_contents.get(&src.path).map(String::as_str),
                    &rust_test_code_only,
                ) {
                    import_recovered.push((*src, test, CoverageMatchTier::High));
                    continue;
                }
            }
            if let Some((test, tier)) = find_test_by_import(src, &test_files, &test_contents) {
                used_import_recovery = true;
                import_recovered.push((*src, test, tier));
                continue;
            }
            // A changed test that names the script by path drives it even
            // without importing it (a hook run by a Python test, a hyphenated
            // module loaded with `spec_from_file_location`).
            if let Some((test, tier)) = script_path_cache.find(src) {
                used_script_path_recovery = true;
                import_recovered.push((*src, test, tier));
                continue;
            }
            if src.path.ends_with(".rs") {
                if !cached_src_contents.contains_key(&src.path)
                    && let Some(content) = read_file(&src.path)
                {
                    cached_src_contents.insert(src.path.clone(), content);
                }
                let src_content = cached_src_contents.get(&src.path).map(String::as_str);
                if let Some((test, tier, is_integration)) = find_rust_module_or_integration_test(
                    src,
                    &test_files,
                    &rust_test_code_only,
                    src_content,
                    &read_file,
                    &mut cargo_crate_names,
                ) {
                    used_import_recovery = true;
                    if is_integration {
                        used_rust_integration_recovery = true;
                    }
                    import_recovered.push((*src, test, tier));
                }
            }
        }
        if !import_recovered.is_empty() {
            for (src, test, tier) in &import_recovered {
                covered.push((*src, *test, *tier));
            }
            let recovered_paths: HashSet<&str> = import_recovered
                .iter()
                .map(|(s, _, _)| s.path.as_str())
                .collect();
            uncovered.retain(|s| !recovered_paths.contains(s.path.as_str()));
        }
    } else {
        covered.extend(filename_covered);
    }

    // Strategy 6 (hunk-aware inline-test recovery): a changed `.rs` source file
    // is counted as inline-tested ONLY when the diff actually adds substantive
    // code inside an inline `#[cfg(test)]` test module (containing real `#[test]`
    // functions) or a standalone `#[test]` function. Untouched pre-existing
    // `#[cfg(test)]` modules MUST NOT inflate coverage when only production code
    // changed.
    let mut inline_tested_paths: Vec<String> = Vec::new();
    let mut inline_tests_checked = false;
    let has_repo_diff = repo.is_some()
        && base_commit.is_some_and(|c| !c.is_empty())
        && target_commit.is_some_and(|c| !c.is_empty());
    let has_patch_source = has_precomputed_patches || has_repo_diff;
    if repo_root.is_some() || repo.is_some() || has_precomputed_patches {
        let mut inline_set: HashSet<&str> = HashSet::new();
        let mut checked_any_rs = false;
        let mut all_uncovered_rs_checked = true;
        for src in &uncovered {
            if !src.path.ends_with(".rs") {
                continue;
            }
            if !cached_src_contents.contains_key(&src.path)
                && let Some(content) = read_file(&src.path)
            {
                cached_src_contents.insert(src.path.clone(), content);
            }
            let head_content = cached_src_contents.get(&src.path).map(String::as_str);

            let (checked, recovered) = if has_patch_source {
                let file_patch = resolve_rust_file_patch(
                    &src.path,
                    &indexed_patches,
                    repo,
                    base_commit,
                    target_commit,
                    &mut cached_file_patches,
                );
                if let Some(patch_ref) = file_patch.as_deref() {
                    (
                        true,
                        rust_inline_test_hunk_changed(&src.path, &[patch_ref], head_content),
                    )
                } else if src.status == crate::git::FileStatus::Added {
                    if let Some(content) = head_content {
                        (true, has_inline_rust_tests(content))
                    } else {
                        (false, false)
                    }
                } else {
                    // File had no patch section in precomputed patches or repo diff;
                    // do not claim inline tests were verified for it.
                    (false, false)
                }
            } else if src.status == crate::git::FileStatus::Added {
                if let Some(content) = head_content {
                    (true, has_inline_rust_tests(content))
                } else {
                    (false, false)
                }
            } else {
                // Without patch hunks we cannot tell whether an existing inline
                // test module was touched — fail closed instead of inflating.
                (false, false)
            };

            if checked {
                checked_any_rs = true;
            }
            if recovered {
                inline_set.insert(src.path.as_str());
                inline_tested_paths.push(src.path.clone());
            } else if !checked {
                all_uncovered_rs_checked = false;
            }
        }
        if !inline_set.is_empty() {
            uncovered.retain(|s| !inline_set.contains(s.path.as_str()));
        }
        let has_remaining_uncovered_rs = uncovered.iter().any(|s| s.path.ends_with(".rs"));
        inline_tests_checked = if has_remaining_uncovered_rs {
            checked_any_rs && all_uncovered_rs_checked
        } else {
            checked_any_rs || ((repo_root.is_some() || repo.is_some()) && has_patch_source)
        };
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
    if used_js_ts_import_recovery {
        limitations.push(
            "JS/TS import-based matching pairs changed modules via static import/re-export resolution and does not assert full runtime coverage",
        );
    }
    if used_js_ts_indirect_recovery {
        limitations.push(
            "JS/TS 1-hop indirect matching only signals a plausible module link via an intermediate module and exported symbol reference without claiming execution coverage",
        );
    }
    if used_js_ts_unresolved_recovery {
        limitations.push(
            "JS/TS unresolved-import matching pairs a source only because a test imports a path alias or package specifier that could not be resolved but ends in the source's module name; it is a weak hint, not resolution",
        );
    }
    if used_rust_integration_recovery {
        limitations.push(
            "Rust integration test pairing links crate/symbol references heuristically and does not prove full execution coverage",
        );
    }
    if used_script_path_recovery {
        limitations.push(
            "Script path matching pairs a changed script with a changed test that spells out its path in code; it does not prove the test runs it",
        );
    }
    if has_low {
        limitations.push(
            "Some matches are low-confidence heuristics (keyword overlap, cross-module stem, 1-hop indirect JS/TS link, unresolved JS/TS import naming the source, script file name joined onto an unresolved base, or Rust integration crate/symbol reference; verify manually)",
        );
    }

    let confidence = if rust_uncovered > 0
        || used_import_recovery
        || used_js_ts_import_recovery
        || used_js_ts_indirect_recovery
        || used_js_ts_unresolved_recovery
        || used_script_path_recovery
        || has_medium
        || has_low
    {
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
    !find_rust_inline_test_regions(content).0.is_empty()
}

/// Resolve unified diff text for a single Rust file from pre-indexed patches
/// or directly via libgit2 when commit IDs are available.
fn resolve_rust_file_patch(
    file_path: &str,
    indexed_patches: &HashMap<String, String>,
    repo: Option<&Repository>,
    base_commit: Option<&str>,
    target_commit: Option<&str>,
    cache: &mut HashMap<String, String>,
) -> Option<String> {
    if let Some(cached) = cache.get(file_path) {
        return Some(cached.clone());
    }
    if let Some(extracted) = indexed_patches.get(file_path)
        && !extracted.is_empty()
    {
        cache.insert(file_path.to_string(), extracted.clone());
        return Some(extracted.clone());
    }
    if let (Some(r), Some(base), Some(target)) = (repo, base_commit, target_commit)
        && !base.is_empty()
        && !target.is_empty()
        && let Ok(diff_text) = r.file_diff(base, target, file_path)
        && !diff_text.is_empty()
    {
        cache.insert(file_path.to_string(), diff_text.clone());
        return Some(diff_text);
    }
    None
}

/// Index unified diff sections once by their target repo-relative path, tracking
/// hunk line counts so body lines like `--- old` or `+++ b/src/other.rs` inside
/// a hunk never split or poison file sections.
fn index_patch_sections(patch_slices: &[&str]) -> HashMap<String, String> {
    let mut by_path: HashMap<String, String> = HashMap::new();
    let flush = |by_path: &mut HashMap<String, String>,
                 target: &mut Option<String>,
                 section: &mut String| {
        if let Some(path) = target.take()
            && !section.is_empty()
        {
            by_path.entry(path).or_default().push_str(section);
        }
        section.clear();
    };

    for patch in patch_slices {
        let mut diff_git_target: Option<String> = None;
        let mut current_target: Option<String> = None;
        let mut section = String::new();
        let mut old_remaining = 0usize;
        let mut new_remaining = 0usize;

        for line in patch.lines() {
            if old_remaining > 0 || new_remaining > 0 {
                section.push_str(line);
                section.push('\n');
                if line.starts_with('+') {
                    new_remaining = new_remaining.saturating_sub(1);
                } else if line.starts_with('-') {
                    old_remaining = old_remaining.saturating_sub(1);
                } else if line.starts_with('\\') {
                    // "\ No newline at end of file" does not consume hunk counts.
                } else {
                    old_remaining = old_remaining.saturating_sub(1);
                    new_remaining = new_remaining.saturating_sub(1);
                }
                continue;
            }

            if line.starts_with("diff --git ") {
                flush(&mut by_path, &mut current_target, &mut section);
                diff_git_target = parse_diff_git_target_path(line);
                section.push_str(line);
                section.push('\n');
                continue;
            }
            if line.starts_with("--- ") {
                // In a bare unified diff without `diff --git`, a new `--- ` starts a new file.
                if current_target.is_some() {
                    flush(&mut by_path, &mut current_target, &mut section);
                    diff_git_target = None;
                }
                section.push_str(line);
                section.push('\n');
                continue;
            }
            if line.starts_with("+++ ") {
                if current_target.is_some() {
                    flush(&mut by_path, &mut current_target, &mut section);
                    diff_git_target = None;
                }
                current_target = parse_plus_header_path(line, diff_git_target.as_deref());
                section.push_str(line);
                section.push('\n');
                continue;
            }
            if line.starts_with("@@ ") {
                if let Some((old_len, _new_start, new_len)) = parse_hunk_header(line) {
                    old_remaining = old_len;
                    new_remaining = new_len;
                }
                section.push_str(line);
                section.push('\n');
                continue;
            }

            section.push_str(line);
            section.push('\n');
        }

        flush(&mut by_path, &mut current_target, &mut section);
    }

    by_path
}

fn is_diff_metadata_header(line: &str) -> bool {
    line.starts_with("diff --git ")
        || line.starts_with("--- ")
        || line.starts_with("+++ ")
        || line.starts_with("index ")
        || line.starts_with("Binary files ")
        || line.starts_with("GIT binary patch")
        || line.starts_with("rename from ")
        || line.starts_with("rename to ")
        || line.starts_with("copy from ")
        || line.starts_with("copy to ")
        || line.starts_with("old mode ")
        || line.starts_with("new mode ")
        || line.starts_with("deleted file mode ")
        || line.starts_with("new file mode ")
        || line.starts_with("similarity index ")
        || line.starts_with("dissimilarity index ")
}

/// Parse `@@ -old_start[,old_len] +new_start[,new_len] @@` into `(old_len, new_start, new_len)`.
fn parse_hunk_header(line: &str) -> Option<(usize, usize, usize)> {
    let after_open = line.strip_prefix("@@ ")?;
    let (range_part, _) = after_open.split_once(" @@")?;
    let mut parts = range_part.split_whitespace();
    let old_tok = parts.next()?.strip_prefix('-')?;
    let new_tok = parts.next()?.strip_prefix('+')?;
    let old_len = match old_tok.split_once(',') {
        Some((start, len)) => {
            start.parse::<usize>().ok()?;
            len.parse::<usize>().ok()?
        }
        None => {
            old_tok.parse::<usize>().ok()?;
            1
        }
    };
    let (new_start, new_len) = match new_tok.split_once(',') {
        Some((start, len)) => (start.parse::<usize>().ok()?, len.parse::<usize>().ok()?),
        None => (new_tok.parse::<usize>().ok()?, 1),
    };
    Some((old_len, new_start, new_len))
}

/// Extract `(new_file_line_number, line_without_leading_plus)` for every added
/// line belonging to `file_path` across the supplied unified diffs.
/// Context lines (`' '`) and removed lines (`'-'`) are never returned.
///
/// Tracks `old_remaining` / `new_remaining` from each `@@ ... @@` hunk header so
/// content lines inside a hunk that begin with `--- ` or `+++ ` are treated strictly
/// by their 1-character diff prefix and never mistaken for file headers.
fn added_lines_for_file<'a>(file_path: &str, patch_texts: &[&'a str]) -> Vec<(usize, &'a str)> {
    let mut added = Vec::new();
    for patch in patch_texts {
        let mut diff_git_target: Option<String> = None;
        let mut in_file = false;
        let mut current_new_line: Option<usize> = None;
        let mut old_remaining = 0usize;
        let mut new_remaining = 0usize;

        for line in patch.lines() {
            if old_remaining > 0 || new_remaining > 0 {
                if let Some(content) = line.strip_prefix('+') {
                    if let Some(ln) = current_new_line {
                        if in_file {
                            added.push((ln, content));
                        }
                        current_new_line = Some(ln + 1);
                    }
                    new_remaining = new_remaining.saturating_sub(1);
                } else if line.starts_with('-') {
                    old_remaining = old_remaining.saturating_sub(1);
                } else if line.starts_with('\\') {
                    // Deletions and "\ No newline at end of file" do not advance new-file line numbers.
                } else {
                    // Context line (`' '`, blank context `""`, or context whose leading space was trimmed).
                    if let Some(ln) = current_new_line {
                        current_new_line = Some(ln + 1);
                    }
                    old_remaining = old_remaining.saturating_sub(1);
                    new_remaining = new_remaining.saturating_sub(1);
                }
                continue;
            }

            if line.starts_with("diff --git ") {
                diff_git_target = parse_diff_git_target_path(line);
                in_file = false;
                current_new_line = None;
                continue;
            }
            if line.starts_with("+++ ") {
                in_file = parse_plus_header_path(line, diff_git_target.as_deref())
                    .is_some_and(|target| target == file_path);
                current_new_line = None;
                continue;
            }
            if line.starts_with("@@ ") {
                if let Some((old_len, new_start, new_len)) = parse_hunk_header(line) {
                    old_remaining = old_len;
                    new_remaining = new_len;
                    current_new_line = Some(new_start);
                } else {
                    current_new_line = None;
                }
                continue;
            }
            if is_diff_metadata_header(line) {
                if line.starts_with("--- ") && in_file {
                    // Bare unified diff transitioning to another file without `diff --git`.
                    in_file = false;
                    diff_git_target = None;
                }
                current_new_line = None;
            }
        }
    }
    added
}

fn rust_code_only(source: &str) -> String {
    let mut scanner = SourceScanner::default();
    let mut out = String::with_capacity(source.len());
    for line in source.lines() {
        out.push_str(&scanner.code_only(line));
        out.push('\n');
    }
    out
}

fn strip_balanced_parens(input: &str) -> Option<&str> {
    let bytes = input.as_bytes();
    if bytes.first() != Some(&b'(') || bytes.last() != Some(&b')') {
        return None;
    }
    let mut depth = 0usize;
    for (idx, &b) in bytes.iter().enumerate() {
        match b {
            b'(' => depth += 1,
            b')' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 && idx + 1 != bytes.len() {
                    return None;
                }
            }
            _ => {}
        }
    }
    (depth == 0).then(|| &input[1..input.len() - 1])
}

fn split_top_level_commas(input: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (idx, ch) in input.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push(&input[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    parts.push(&input[start..]);
    parts
}

/// Evaluate a Rust `cfg(...)` predicate expression for test-targeting semantics.
///
/// Supports `test`, `all(...)`, `any(...)`, and explicitly rejects `not(...)`
/// so `#[cfg(not(test))]` never matches as a test gate.
fn cfg_predicate_targets_test(expr: &str) -> bool {
    let trimmed = expr.trim();
    if trimmed.is_empty() {
        return false;
    }
    let ident_end = trimmed
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(trimmed.len());
    if ident_end == 0 {
        return false;
    }
    let ident = &trimmed[..ident_end];
    let rest = trimmed[ident_end..].trim();
    if rest.is_empty() {
        return ident == "test";
    }
    let Some(inner) = strip_balanced_parens(rest) else {
        return false;
    };
    match ident {
        "not" => false,
        "all" | "any" => split_top_level_commas(inner)
            .into_iter()
            .any(cfg_predicate_targets_test),
        _ => false,
    }
}

fn is_cfg_test_attribute_body(body: &str) -> bool {
    let trimmed = body.trim();
    let path_end = trimmed
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == ':'))
        .unwrap_or(trimmed.len());
    let attr_path = &trimmed[..path_end];
    if attr_path != "cfg" && !attr_path.ends_with("::cfg") {
        return false;
    }
    let rest = trimmed[path_end..].trim();
    let Some(inner) = strip_balanced_parens(rest) else {
        return false;
    };
    cfg_predicate_targets_test(inner)
}

/// Check if a Rust code buffer carries ANY `#[cfg(...)]` attribute targeting `test`
/// (such as `#[cfg(test)]`, `#[cfg(all(test, unix))]`, multi-line `#[cfg(all(\n test, ...))]`,
/// or a second attribute like `#[cfg(unix)] #[cfg(all(test, feature = "x"))]`).
/// Rejects `#[cfg(not(test))]` and `#[cfg(feature = "test")]`.
fn is_cfg_test_attribute(code: &str) -> bool {
    let cleaned = rust_code_only(code);
    let mut chars = cleaned.char_indices().peekable();
    while let Some((idx, ch)) = chars.next() {
        if ch == '#'
            && let Some(&(open_idx, '[')) = chars.peek()
        {
            chars.next();
            let mut depth = 1usize;
            let body_start = open_idx + 1;
            let mut body_end = None;
            for (i, inner_ch) in chars.by_ref() {
                match inner_ch {
                    '[' => depth += 1,
                    ']' => {
                        depth -= 1;
                        if depth == 0 {
                            body_end = Some(i);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            if let Some(end) = body_end
                && is_cfg_test_attribute_body(&cleaned[body_start..end])
            {
                return true;
            }
        }
        let _ = idx;
    }
    false
}

fn is_rust_test_attribute_body(body: &str) -> bool {
    let trimmed = body.trim_start();
    let attr_path: String = trimmed
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == ':')
        .collect();
    let lower = attr_path.as_str();
    lower == "test"
        || lower.ends_with("::test")
        || lower == "rstest"
        || lower.ends_with("::rstest")
        || lower == "test_case"
        || lower.ends_with("::test_case")
        || lower == "proptest"
        || lower.ends_with("::proptest")
        || lower == "wasm_bindgen_test"
        || lower.ends_with("::wasm_bindgen_test")
}

/// Check if a Rust code line carries an actual test attribute such as `#[test]`,
/// `#[tokio::test]`, `#[async_std::test]`, `#[rstest]`, `#[test_case(...)]`,
/// `#[proptest]`, or `#[wasm_bindgen_test]`. Never matches `#[cfg(test)]`.
pub(crate) fn is_rust_test_attribute(code_line: &str) -> bool {
    let mut rest = code_line;
    while let Some(idx) = rest.find("#[") {
        let after = &rest[idx + 2..];
        if is_rust_test_attribute_body(after) {
            return true;
        }
        rest = after;
    }
    false
}

fn line_declares_inline_mod(code_trimmed: &str, tests_only: bool) -> bool {
    let tokens: Vec<&str> = code_trimmed
        .split(|c: char| c.is_whitespace() || c == '{' || c == ';')
        .filter(|t| !t.is_empty())
        .collect();
    for (idx, tok) in tokens.iter().enumerate() {
        if *tok == "mod" {
            let Some(name) = tokens.get(idx + 1) else {
                continue;
            };
            if tests_only && !(*name == "tests" || name.ends_with("_tests") || *name == "test") {
                continue;
            }
            // External module declaration `mod tests;` is not an inline block.
            if code_trimmed.contains(';') && !code_trimmed.contains('{') {
                return false;
            }
            return true;
        }
    }
    false
}

/// Find 1-indexed inclusive line ranges of verified inline Rust test blocks in `content`,
/// along with the set of 1-indexed lines that carry non-comment Rust tokens (including
/// string/raw-string literal lines via `SourceScanner::code_with_literals`):
/// - `#[cfg(test)] mod ... { ... }` blocks that contain at least one real `#[test]`
///   attribute (bare `#[cfg(test)] use ...;` or helper-only modules without tests are excluded).
/// - Bare `mod tests { ... }` blocks that contain at least one real `#[test]`.
/// - Standalone `#[test]` / `#[tokio::test]` functions outside a test module.
fn find_rust_inline_test_regions(
    content: &str,
) -> (Vec<std::ops::RangeInclusive<usize>>, HashSet<usize>) {
    struct ModFrame {
        start_line: usize,
        open_depth: usize,
        has_test_attr: bool,
        awaiting_open_brace: bool,
    }
    struct FnFrame {
        start_line: usize,
        open_depth: usize,
        awaiting_open_brace: bool,
    }

    let mut regions = Vec::new();
    let mut substantive_lines = HashSet::new();
    let mut mod_frames: Vec<ModFrame> = Vec::new();
    let mut fn_frames: Vec<FnFrame> = Vec::new();
    let mut pending_cfg_test: Option<usize> = None;
    let mut pending_test_fn: Option<usize> = None;

    let mut code_scanner = SourceScanner::default();
    let mut literal_scanner = SourceScanner::default();
    let mut brace_depth = 0usize;
    let mut attr_bracket_depth = 0usize;
    let mut attr_start_line: Option<usize> = None;
    let mut attr_buf = String::new();

    for (idx, raw_line) in content.lines().enumerate() {
        let line_no = idx + 1;
        let code = code_scanner.code_only(raw_line);
        let with_literals = literal_scanner.code_with_literals(raw_line);
        if !with_literals.trim().is_empty() {
            substantive_lines.insert(line_no);
        }

        let mut completed_attrs: Vec<(usize, String)> = Vec::new();
        let mut non_attr_code = String::with_capacity(code.len());

        let mut chars = code.chars().peekable();
        while let Some(ch) = chars.next() {
            if attr_bracket_depth > 0 {
                attr_buf.push(ch);
                match ch {
                    '[' => attr_bracket_depth += 1,
                    ']' => {
                        attr_bracket_depth -= 1;
                        if attr_bracket_depth == 0 {
                            let start = attr_start_line.take().unwrap_or(line_no);
                            completed_attrs.push((start, std::mem::take(&mut attr_buf)));
                        }
                    }
                    _ => {}
                }
            } else if ch == '#' && chars.peek() == Some(&'[') {
                chars.next();
                attr_bracket_depth = 1;
                attr_start_line = Some(line_no);
                attr_buf.clear();
                attr_buf.push_str("#[");
            } else {
                non_attr_code.push(ch);
            }
        }
        if attr_bracket_depth > 0 {
            attr_buf.push('\n');
        }

        let mut line_has_test_attr = false;
        for (start_line, attr_text) in &completed_attrs {
            if is_cfg_test_attribute(attr_text) && pending_cfg_test.is_none() {
                pending_cfg_test = Some(*start_line);
            }
            if is_rust_test_attribute(attr_text) {
                line_has_test_attr = true;
                for frame in &mut mod_frames {
                    frame.has_test_attr = true;
                }
                if mod_frames.is_empty() && pending_test_fn.is_none() {
                    pending_test_fn = Some(pending_cfg_test.unwrap_or(*start_line));
                }
            }
        }

        let trimmed = non_attr_code.trim();
        let depth_before = brace_depth;
        let in_multiline_attr = attr_bracket_depth > 0;

        if !trimmed.is_empty() {
            let is_visibility_only =
                trimmed == "pub" || (trimmed.starts_with("pub(") && trimmed.ends_with(')'));
            if let Some(cfg_start) = pending_cfg_test {
                if line_declares_inline_mod(trimmed, false) {
                    mod_frames.push(ModFrame {
                        start_line: cfg_start,
                        open_depth: depth_before,
                        has_test_attr: line_has_test_attr,
                        awaiting_open_brace: !trimmed.contains('{'),
                    });
                    pending_cfg_test = None;
                } else if !in_multiline_attr && !line_has_test_attr && !is_visibility_only {
                    pending_cfg_test = None;
                }
            } else if mod_frames.is_empty() && line_declares_inline_mod(trimmed, true) {
                mod_frames.push(ModFrame {
                    start_line: line_no,
                    open_depth: depth_before,
                    has_test_attr: line_has_test_attr,
                    awaiting_open_brace: !trimmed.contains('{'),
                });
            }

            if let Some(fn_start) = pending_test_fn
                && contains_token_match(trimmed, "fn")
            {
                fn_frames.push(FnFrame {
                    start_line: fn_start,
                    open_depth: depth_before,
                    awaiting_open_brace: !trimmed.contains('{'),
                });
                pending_test_fn = None;
                pending_cfg_test = None;
            }
        }

        for ch in non_attr_code.chars() {
            match ch {
                '{' => {
                    for frame in &mut mod_frames {
                        if frame.awaiting_open_brace && brace_depth == frame.open_depth {
                            frame.awaiting_open_brace = false;
                        }
                    }
                    for frame in &mut fn_frames {
                        if frame.awaiting_open_brace && brace_depth == frame.open_depth {
                            frame.awaiting_open_brace = false;
                        }
                    }
                    brace_depth += 1;
                }
                '}' => {
                    brace_depth = brace_depth.saturating_sub(1);
                    while let Some(top) = fn_frames.last() {
                        if !top.awaiting_open_brace && brace_depth == top.open_depth {
                            let closed = fn_frames.pop().unwrap();
                            regions.push(closed.start_line..=line_no);
                        } else {
                            break;
                        }
                    }
                    while let Some(top) = mod_frames.last() {
                        if !top.awaiting_open_brace && brace_depth == top.open_depth {
                            let closed = mod_frames.pop().unwrap();
                            if closed.has_test_attr {
                                // Deliberate trade-off: retain the entire span of a verified
                                // `#[cfg(test)] mod ... { ... }` module so edits to shared
                                // assertion helpers or fixtures inside the test module still
                                // count as inline test changes (avoiding false negatives).
                                regions.push(closed.start_line..=line_no);
                            }
                        } else {
                            break;
                        }
                    }
                }
                _ => {}
            }
        }
    }

    (regions, substantive_lines)
}

/// Returns `true` iff `patch_texts` actually adds substantive Rust code inside
/// an inline test block of `file_path`.
///
/// - When `head_content` is available, added line numbers from `@@ ... +start @@`
///   hunks are intersected with verified inline test line spans (a `#[cfg(test)]`
///   or `mod tests` block containing a real `#[test]`, or a standalone `#[test]` fn).
///   Untouched pre-existing inline tests and context/removed lines never match.
/// - When `head_content` is `None` (patch-only fallback), strips comments and
///   string literals via `SourceScanner::code_only` and requires an added (`+`)
///   line carrying a real test attribute (`#[test]`, `#[tokio::test]`, etc.);
///   context lines (` `) and removed lines (`-`) are ignored.
pub(crate) fn rust_inline_test_hunk_changed(
    file_path: &str,
    patch_texts: &[&str],
    head_content: Option<&str>,
) -> bool {
    if !file_path.ends_with(".rs") {
        return false;
    }
    let added = added_lines_for_file(file_path, patch_texts);
    if added.is_empty() {
        return false;
    }

    if let Some(content) = head_content {
        let (regions, substantive_lines) = find_rust_inline_test_regions(content);
        if regions.is_empty() {
            return false;
        }
        return added.iter().any(|(line_no, _)| {
            substantive_lines.contains(line_no)
                && regions.iter().any(|range| range.contains(line_no))
        });
    }

    let mut scanner = SourceScanner::default();
    let mut prev_line_no: Option<usize> = None;
    added.iter().any(|(line_no, text)| {
        if prev_line_no.is_some_and(|prev| *line_no != prev + 1) {
            scanner.reset();
        }
        prev_line_no = Some(*line_no);
        let code = scanner.code_only(text);
        let trimmed = code.trim();
        !trimmed.is_empty() && is_rust_test_attribute(trimmed)
    })
}

/// Extract non-generic Rust item identifiers declared in `source` (functions,
/// structs, enums, traits, type aliases, consts, statics, modules).
fn extract_rust_declared_symbols(source: &str) -> Vec<String> {
    const GENERIC_SYMBOLS: &[&str] = &[
        "main", "tests", "test", "new", "default", "from", "into", "clone", "error", "result",
        "config", "state", "value", "data", "item", "info", "meta", "name", "path", "read",
        "write", "build", "parse", "check", "format", "render", "handle", "process", "create",
        "update", "delete", "run", "init", "load", "save", "open", "close", "start", "stop",
        "send", "recv", "push", "pop", "len", "get", "set",
    ];
    let mut symbols = Vec::new();
    let mut seen = HashSet::new();
    let mut scanner = SourceScanner::default();

    for raw in source.lines() {
        let code = scanner.code_only(raw);
        let tokens: Vec<&str> = code
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .filter(|t| !t.is_empty())
            .collect();
        for window in tokens.windows(2) {
            if matches!(
                window[0],
                "fn" | "struct" | "enum" | "trait" | "type" | "const" | "static" | "mod"
            ) {
                let ident = window[1];
                if ident.len() >= 4
                    && !GENERIC_SYMBOLS.contains(&ident.to_lowercase().as_str())
                    && seen.insert(ident.to_string())
                {
                    symbols.push(ident.to_string());
                }
            }
        }
    }
    symbols
}

fn rust_crate_root_for_src(path: &str) -> Option<&str> {
    if path.starts_with("src/") {
        Some("")
    } else if let Some((prefix, _)) = path.split_once("/src/") {
        Some(prefix)
    } else {
        None
    }
}

fn rust_crate_root_for_integration_test(path: &str) -> Option<&str> {
    if path.starts_with("tests/") {
        Some("")
    } else if let Some((prefix, _)) = path.split_once("/tests/")
        && !prefix.ends_with("/src")
        && prefix != "src"
    {
        Some(prefix)
    } else {
        None
    }
}

fn parse_cargo_crate_ident(cargo_toml: &str) -> Option<String> {
    let doc: toml::Value = toml::from_str(cargo_toml).ok()?;
    let raw_name = doc
        .get("lib")
        .and_then(|lib| lib.get("name"))
        .and_then(toml::Value::as_str)
        .or_else(|| {
            doc.get("package")
                .and_then(|pkg| pkg.get("name"))
                .and_then(toml::Value::as_str)
        })?;
    let cleaned = raw_name.trim();
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned.replace('-', "_"))
    }
}

/// Match an external top-level `mod tests;` declaration (with optional `pub`/`pub(...)`
/// visibility and attributes, NEVER an inline `mod tests { ... }` block).
static RUST_FILE_MOD_DECL: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(
        r#"((?:#\s*\[\]\s*)*)(?:pub(?:\s*\([^)]*\))?\s+)?\bmod\s+([A-Za-z_][A-Za-z0-9_]*)\s*;"#,
    )
    .expect("module declaration regex")
});

/// The meaning of an outer attribute, saved at the end of its `#[]` marker
/// in the declaration text. The attribute's contents never enter that text.
struct RustModuleAttribute {
    end: usize,
    cfg_test: bool,
    path_value: Option<String>,
}

/// A directly specified path can be an ordinary or raw Rust string. Only
/// accept simple, repository-relative values; leave ambiguous expressions and
/// escaped paths unresolved, never substitute the module's default location.
fn rust_module_path_value(value: &str) -> Option<&str> {
    let path = if let Some(raw) = value.strip_prefix('r') {
        let hashes = raw.bytes().take_while(|&b| b == b'#').count();
        let delimiter = &raw[..hashes];
        let body = raw[hashes..]
            .strip_prefix('"')?
            .strip_suffix(delimiter)?
            .strip_suffix('"')?;
        if body
            .match_indices('"')
            .any(|(pos, _)| body[pos + 1..].starts_with(delimiter))
        {
            return None;
        }
        body
    } else {
        let body = value.strip_prefix('"')?.strip_suffix('"')?;
        if body.contains('"') {
            return None;
        }
        body
    };
    (!path.is_empty() && !path.starts_with('/') && !path.contains('\\')).then_some(path)
}

/// Keep only syntax at the file's top level and the attributes on that syntax.
/// Module declarations inside delimiter groups, including any of the three
/// macro token-tree forms, are not evidence of an actual top-level module.
fn rust_module_declaration_input(src_content: &str) -> (String, Vec<RustModuleAttribute>) {
    let mut scanner = SourceScanner::default();
    let mut top_level = String::new();
    let mut groups = Vec::new();
    // Retain attribute text separately, so a literal or nested token sequence
    // in any attribute cannot look like an out-of-line module declaration.
    let mut attr_depth = 0usize;
    let mut attr_body = String::new();
    let mut attributes = Vec::new();
    let mut prev = '\0';
    for line in src_content.lines() {
        // The scanner says which bytes are literal values — strings carried
        // across lines, raw strings with any number of hashes, byte strings,
        // char literals — so a brace in `'{'` is not a block and a
        // declaration inside a multi-line string is not a declaration. A
        // lifetime (`'a`) stays code.
        let (code, spans) = scanner.code_with_literal_spans(line);
        let mut spans = spans.into_iter().peekable();
        for (pos, ch) in code.char_indices() {
            while spans.next_if(|span| span.end <= pos).is_some() {}
            if let Some(span) = spans.peek().filter(|span| span.start <= pos) {
                if attr_depth > 0 {
                    attr_body.push(ch);
                } else if groups.is_empty() && span.start == pos {
                    top_level.push_str("\"\"");
                }
                prev = '"';
                continue;
            }
            if attr_depth > 0 {
                match ch {
                    '[' => attr_depth += 1,
                    ']' => attr_depth -= 1,
                    _ => {}
                }
                if attr_depth == 0 {
                    top_level.push(']');
                    attributes.push(RustModuleAttribute {
                        end: top_level.len(),
                        cfg_test: is_cfg_test_attribute_body(&rust_code_only(&attr_body)),
                        path_value: attr_body
                            .trim_start()
                            .strip_prefix("path")
                            .and_then(|rest| rest.trim_start().strip_prefix('='))
                            .map(|value| value.trim().to_string()),
                    });
                    attr_body.clear();
                    prev = ']';
                } else {
                    attr_body.push(ch);
                }
                continue;
            }
            match ch {
                '[' if groups.is_empty() && prev == '#' => {
                    attr_depth = 1;
                    top_level.push(ch);
                }
                '(' | '[' | '{' => {
                    // Retain an opaque group marker. In particular, `()`
                    // preserves restricted visibility such as `pub(crate)`.
                    let (close, marker) = match ch {
                        '(' => (')', "()"),
                        '[' => (']', "[]"),
                        _ => ('}', " {} ;"),
                    };
                    if groups.is_empty() {
                        top_level.push_str(marker);
                    }
                    groups.push(close);
                }
                ')' | ']' | '}' => {
                    if groups.last() == Some(&ch) {
                        groups.pop();
                    }
                }
                _ if groups.is_empty() => top_level.push(ch),
                _ => {}
            }
            if !ch.is_whitespace() {
                prev = ch;
            }
        }
        if attr_depth > 0 {
            attr_body.push('\n');
        } else if groups.is_empty() {
            top_level.push('\n');
        }
    }

    (top_level, attributes)
}

/// Files `source_path` declares as its own out-of-line modules
/// (`mod name;`, `#[path = "file.rs"] mod name;`), resolved the way rustc
/// resolves them. Only declarations at the file's top level are read: one
/// inside an inline `mod { … }` resolves against a nested directory, and
/// guessing it would pair the wrong file.
///
/// A declared module is the compiler's own link between two files, so a
/// changed test file declared here is the test module of this source.
fn rust_declared_module_files(source_path: &str, src_content: &str) -> Vec<DeclaredModule> {
    let (top_level, attributes) = rust_module_declaration_input(src_content);

    let source = Path::new(source_path);
    let dir = source.parent().and_then(Path::to_str).unwrap_or("");
    let join = |relative: &str| {
        if dir.is_empty() {
            relative.to_string()
        } else {
            format!("{dir}/{relative}")
        }
    };
    let is_mod_rs = matches!(
        source.file_name().and_then(|name| name.to_str()),
        Some("mod.rs" | "lib.rs" | "main.rs")
    );
    let stem = source
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("");

    let mut files = Vec::new();
    let mut attributes = attributes.into_iter().peekable();
    for caps in RUST_FILE_MOD_DECL.captures_iter(&top_level) {
        let matched_attrs = caps.get(1).expect("attribute capture");
        let name = &caps[2];
        let mut cfg_test = false;
        let mut path_value = None;
        // Both the markers and the declaration matches are in source order.
        // Each attribute is visited once, discarding those on other items.
        while let Some(attr) = attributes.next_if(|attr| attr.end <= matched_attrs.end()) {
            if attr.end > matched_attrs.start() {
                cfg_test |= attr.cfg_test;
                if path_value.is_none() {
                    path_value = attr.path_value;
                }
            }
        }
        let mut push = |path: String| files.push(DeclaredModule { path, cfg_test });
        if let Some(value) = path_value {
            if let Some(relative) = rust_module_path_value(&value)
                && let Some(path) = normalize_relative_path(&join(relative))
            {
                push(path);
            }
            continue;
        }
        if is_mod_rs {
            push(join(&format!("{name}.rs")));
            push(join(&format!("{name}/mod.rs")));
        } else {
            push(join(&format!("{stem}/{name}.rs")));
            push(join(&format!("{stem}/{name}/mod.rs")));
        }
    }
    files
}

/// An out-of-line module a source file declares, and whether the declaration
/// itself is compiled only for tests.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DeclaredModule {
    path: String,
    cfg_test: bool,
}

/// `a/b/../c.rs` → `a/c.rs`; `.` segments are dropped. `None` for a path
/// that climbs above the repository root (`src/../../x.rs`): it names no file
/// of this repository.
fn normalize_relative_path(path: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    Some(parts.join("/"))
}

/// A changed test file that `source` declares as one of its own test modules.
///
/// A file name that merely looks like a test (`test_filter.rs`, `ab_test.rs`,
/// `spec.rs`) is not enough: a production child module can be named that way.
/// The declaration must be `#[cfg(test)]`, or the declared file must hold a
/// test of its own.
fn find_declared_test_module<'a>(
    source: &FileChange,
    test_files: &[&'a FileChange],
    src_content: Option<&str>,
    rust_test_code_only: &HashMap<String, String>,
) -> Option<&'a FileChange> {
    if !source.path.ends_with(".rs") {
        return None;
    }
    let declared = rust_declared_module_files(&source.path, src_content?);
    test_files.iter().copied().find(|test| {
        declared.iter().any(|module| {
            module.path == test.path
                && (module.cfg_test
                    || rust_test_code_only
                        .get(&test.path)
                        .is_some_and(|code| code.lines().any(is_rust_test_attribute)))
        })
    })
}

fn rust_source_declares_tests_mod(src_content: &str) -> bool {
    let (top_level, _) = rust_module_declaration_input(src_content);
    RUST_FILE_MOD_DECL
        .captures_iter(&top_level)
        .any(|caps| &caps[2] == "tests")
}

/// Check if `code` (already stripped of comments/strings) references `prefix_with_colons`
/// (e.g. `acme_service::` or `crate::`) on a left identifier boundary so
/// `other_acme_service::foo` never matches `acme_service::`.
fn contains_rust_path_prefix(code: &str, prefix_with_colons: &str) -> bool {
    let bytes = code.as_bytes();
    code.match_indices(prefix_with_colons).any(|(pos, _)| {
        pos == 0 || !(bytes[pos - 1].is_ascii_alphanumeric() || bytes[pos - 1] == b'_')
    })
}

fn contains_rust_extern_crate(code: &str, crate_ident: &str) -> bool {
    let tokens: Vec<&str> = code
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|t| !t.is_empty())
        .collect();
    tokens
        .windows(3)
        .any(|w| w[0] == "extern" && w[1] == "crate" && w[2] == crate_ident)
}

/// Strategy 5b for Rust:
/// 1. Internal Rust module tests (`<dir>/tests/*.rs` or `<dir>/tests.rs`) when
///    the owning root module (`<dir>/lib.rs`, `<dir>/main.rs`, `<dir>/mod.rs`)
///    changed and the test actually imports from `crate::` / `super::` with
///    module or symbol evidence (`CoverageMatchTier::Medium`).
/// 2. Same-crate Rust integration tests (`<crate>/tests/*.rs`) that both import
///    the crate from `Cargo.toml` AND reference a specific symbol declared in
///    the changed source file (`CoverageMatchTier::Low` — heuristic only, never
///    claiming full execution coverage).
fn find_rust_module_or_integration_test<'a>(
    source: &FileChange,
    test_files: &[&'a FileChange],
    rust_test_code_only: &HashMap<String, String>,
    src_content: Option<&str>,
    read_file: &dyn Fn(&str) -> Option<String>,
    cargo_crate_names: &mut HashMap<String, Option<String>>,
) -> Option<(&'a FileChange, CoverageMatchTier, bool)> {
    let src_path = Path::new(&source.path);
    let src_basename = src_path.file_name().and_then(|s| s.to_str()).unwrap_or("");
    let src_parent = src_path.parent().and_then(|p| p.to_str()).unwrap_or("");

    // Extract declared symbols from full `src_content` via `SourceScanner` so
    // lexer state for multi-line raw strings and block comments stays accurate.
    let src_symbols: Vec<String> = src_content
        .map(extract_rust_declared_symbols)
        .unwrap_or_default();

    // 1. Internal Rust module test tree: <dir>/lib.rs | main.rs | mod.rs <-> <dir>/tests/*.rs | <dir>/tests.rs
    let is_module_root = matches!(src_basename, "lib.rs" | "main.rs" | "mod.rs");
    if is_module_root {
        let internal_tests_prefix = if src_parent.is_empty() {
            "tests/".to_string()
        } else {
            format!("{src_parent}/tests/")
        };
        let internal_tests_file = if src_parent.is_empty() {
            "tests.rs".to_string()
        } else {
            format!("{src_parent}/tests.rs")
        };
        let declares_tests_mod = src_content.is_some_and(rust_source_declares_tests_mod);

        for test in test_files {
            if !test.path.ends_with(".rs") {
                continue;
            }
            let is_owned_test_module =
                test.path.starts_with(&internal_tests_prefix) || test.path == internal_tests_file;
            if !is_owned_test_module {
                continue;
            }
            let Some(test_code) = rust_test_code_only.get(&test.path) else {
                continue;
            };
            let imports_owning_module = contains_rust_path_prefix(test_code, "crate::")
                || contains_rust_path_prefix(test_code, "super::");
            if !imports_owning_module {
                continue;
            }
            let mentions_src_symbol = src_symbols
                .iter()
                .any(|sym| contains_token_match(test_code, sym));
            if mentions_src_symbol || declares_tests_mod {
                return Some((test, CoverageMatchTier::Medium, false));
            }
        }
    }

    // 2. Same-crate Rust integration tests: <crate>/src/**/*.rs <-> <crate>/tests/**/*.rs
    let crate_root = rust_crate_root_for_src(&source.path)?;
    if src_symbols.is_empty() {
        return None;
    }
    let cargo_path = if crate_root.is_empty() {
        "Cargo.toml".to_string()
    } else {
        format!("{crate_root}/Cargo.toml")
    };
    let crate_ident = cargo_crate_names
        .entry(cargo_path.clone())
        .or_insert_with(|| read_file(&cargo_path).and_then(|raw| parse_cargo_crate_ident(&raw)))
        .clone()?;

    let crate_use_prefix = format!("{crate_ident}::");
    for test in test_files {
        if !test.path.ends_with(".rs") {
            continue;
        }
        if rust_crate_root_for_integration_test(&test.path) != Some(crate_root) {
            continue;
        }
        let Some(test_code) = rust_test_code_only.get(&test.path) else {
            continue;
        };
        if !contains_rust_path_prefix(test_code, &crate_use_prefix)
            && !contains_rust_extern_crate(test_code, &crate_ident)
        {
            continue;
        }
        if src_symbols
            .iter()
            .any(|sym| contains_token_match(test_code, sym))
        {
            return Some((test, CoverageMatchTier::Low, true));
        }
    }

    None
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
            "WEAK_TEST_MATCH (low confidence - heuristic match such as keyword overlap, 1-hop indirect JS/TS link, unresolved JS/TS import naming the source, or Rust integration crate/symbol reference, verify manually):\n",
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
            "Recovered {} .rs file(s) as covered via changed inline #[cfg(test)] test hunks.",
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

pub(super) fn stripped_test_stem(test_path: &str) -> &str {
    let test_stem = Path::new(test_path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("");

    test_stem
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
                Path::new(test_path)
                    .extension()
                    .and_then(|extension| extension.to_str())
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("swift"))
            })
        })
        .unwrap_or(test_stem)
}

/// Find a test file that corresponds to a given source file.
///
/// Matching strategies (in order):
/// 1. Exact stem match: `foo.rs` <-> `foo_test.rs` / `test_foo.rs` / `foo.test.ts` / `foo-selftest.py` / `foo-selftest.sh`
/// 2. Path-mirrored: `src/foo/bar.rs` <-> `tests/foo/bar.rs`
/// 3. Filename keyword overlap: `core/audio/chunker.rs` <-> `tests/e2e_audio_chunker.rs`
///
/// Strategies 1 and 2 return the first same-module (`High`) match even when an
/// earlier test only matched across modules (`Low`), for every language.
/// Shared directories alone are not evidence of a source-to-test relationship.
fn find_matching_test<'a>(
    source: &FileChange,
    test_files: &[&'a FileChange],
) -> Option<(&'a FileChange, CoverageMatchTier)> {
    filename_match_candidates(source, test_files)
        .into_iter()
        .next()
}

/// Every filename match of `source`, best first: a single same-module (`High`)
/// match, or else the cross-module stem and path-mirrored `Low` matches in
/// test order followed by keyword-overlap `Low` matches (highest overlap
/// first). [`find_matching_test`] takes the first; a caller that vetoes a
/// `Low` candidate tries the next one, so the result does not depend on the
/// order of the changed tests.
fn filename_match_candidates<'a>(
    source: &FileChange,
    test_files: &[&'a FileChange],
) -> Vec<(&'a FileChange, CoverageMatchTier)> {
    let src_stem = Path::new(&source.path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("");

    let mut lows: Vec<&'a FileChange> = Vec::new();
    let push_low = |test: &'a FileChange, lows: &mut Vec<&'a FileChange>| {
        if !lows.iter().any(|known| known.path == test.path) {
            lows.push(test);
        }
    };

    // Strategy 1: Exact stem match (strip test prefix/suffix).
    // Prefer a same-module (`High`) match over an earlier cross-module (`Low`) match.
    for test in test_files {
        if !compatible_test_language(&source.path, &test.path) {
            continue;
        }
        let test_base = stripped_test_stem(&test.path);

        if test_base == src_stem {
            if same_coverage_module(&source.path, &test.path) {
                return vec![(test, CoverageMatchTier::High)];
            }
            push_low(test, &mut lows);
        }
    }

    // Strategy 2: Path-mirrored (tests/foo/bar.rs <-> src/foo/bar.rs).
    // Continue searching for a `High` match before falling back to `Low`.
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
                if same_coverage_module(&source.path, &test.path) {
                    return vec![(test, CoverageMatchTier::High)];
                }
                push_low(test, &mut lows);
            }
        }
    }

    let mut candidates: Vec<(&'a FileChange, CoverageMatchTier)> = lows
        .iter()
        .map(|test| (*test, CoverageMatchTier::Low))
        .collect();

    // Strategy 3: Keyword overlap — source path segments appear in test filename → Low
    // e.g. core/audio/chunker.rs <-> tests/e2e_audio_chunker.rs
    let src_segments: Vec<&str> = source
        .path
        .split('/')
        .filter(|s| !matches!(*s, "src" | "core" | "lib" | "mod.rs" | "app"))
        .collect();

    if src_segments.len() >= 2 {
        let mut keyword_matches: Vec<(&'a FileChange, usize)> = Vec::new();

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
                        .or_else(|| seg_lower.strip_suffix(".mts"))
                        .or_else(|| seg_lower.strip_suffix(".cts"))
                        .or_else(|| seg_lower.strip_suffix(".js"))
                        .or_else(|| seg_lower.strip_suffix(".jsx"))
                        .or_else(|| seg_lower.strip_suffix(".mjs"))
                        .or_else(|| seg_lower.strip_suffix(".cjs"))
                        .unwrap_or(&seg_lower);
                    seg_clean.len() >= 3 && test_lower.contains(seg_clean)
                })
                .count();

            if overlap >= 2 {
                keyword_matches.push((test, overlap));
            }
        }

        // Stable: equal overlaps keep test order, as the single best match did.
        keyword_matches.sort_by_key(|(_, overlap)| std::cmp::Reverse(*overlap));
        for (test, _) in keyword_matches {
            if !candidates.iter().any(|(known, _)| known.path == test.path) {
                candidates.push((test, CoverageMatchTier::Low));
            }
        }
    }

    candidates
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

pub(super) fn parse_shell_word(input: &str) -> Option<(String, &str)> {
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
    if is_js_ts_file(&source.path) {
        let no_fs = |_: &str| None;
        return JsTsTestIndex::build(test_files, test_contents, &no_fs)
            .find_direct_or_barrel_test(source, test_files, &no_fs)
            .map(|test| (test, CoverageMatchTier::Medium));
    }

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
    fn rust_declared_module_files_follow_rustc_resolution() {
        let declared = |source: &str, content: &str| -> Vec<(String, bool)> {
            rust_declared_module_files(source, content)
                .into_iter()
                .map(|module| (module.path, module.cfg_test))
                .collect()
        };
        let parser = "pub fn run() {}\n\n#[cfg(test)]\nmod tests {\n    #[path = \"inner_tests.rs\"]\n    mod inner;\n}\n\n// #[path = \"commented_tests.rs\"] mod commented;\n#[cfg(test)]\n#[path = \"parser_limits_tests.rs\"]\nmod limits_tests;\n#[cfg(test)] mod plain_tests;\nconst NOTE: &str = \"mod fake_tests;\";\n";
        assert_eq!(
            declared("src/formats/containers/parser.rs", parser),
            vec![
                (
                    "src/formats/containers/parser_limits_tests.rs".to_string(),
                    true
                ),
                (
                    "src/formats/containers/parser/plain_tests.rs".to_string(),
                    true
                ),
                (
                    "src/formats/containers/parser/plain_tests/mod.rs".to_string(),
                    true
                ),
            ],
            "top-level declarations only: not inside an inline module, a comment or a string"
        );
        assert_eq!(
            declared(
                "src/store/mod.rs",
                "mod target_tests;\npub(crate) mod io;\n"
            ),
            vec![
                ("src/store/target_tests.rs".to_string(), false),
                ("src/store/target_tests/mod.rs".to_string(), false),
                ("src/store/io.rs".to_string(), false),
                ("src/store/io/mod.rs".to_string(), false),
            ]
        );
        assert_eq!(
            declared("src/a.rs", "#[path = \"../shared/a_tests.rs\"] mod t;\n"),
            vec![("shared/a_tests.rs".to_string(), false)]
        );
    }

    /// A declaration spelled inside a literal that spans lines is text, and a
    /// brace inside a char literal opens no block; a lifetime stays code.
    #[test]
    fn declared_modules_skip_literal_text_and_char_braces() {
        let declared = |source: &str, content: &str| -> Vec<String> {
            rust_declared_module_files(source, content)
                .into_iter()
                .map(|module| module.path)
                .collect()
        };
        for fixture in [
            "const EXAMPLE: &str = r#\"\n#[cfg(test)]\n#[path = \"unrelated_tests.rs\"]\nmod cases;\n\"#;\n",
            "const EXAMPLE: &str = r##\"\n\"# still inside\n#[cfg(test)] #[path = \"unrelated_tests.rs\"] mod cases;\n\"##;\n",
            "const EXAMPLE: &[u8] = b\"\n#[cfg(test)] #[path = \\\"unrelated_tests.rs\\\"] mod cases;\n\";\n",
            "const EXAMPLE: &str = \"first \\\"\n#[cfg(test)] #[path = \\\"unrelated_tests.rs\\\"] mod cases;\n\";\n",
        ] {
            assert_eq!(
                declared("src/lexer.rs", fixture),
                Vec::<String>::new(),
                "{fixture}"
            );
        }
        let real = "pub fn next<'a>(s: &'a str) -> &'a str { s }\nconst OPEN: char = '{';\nconst CLOSE: u8 = b'}';\nconst RAW: &str = r#\"a \"quoted\" }\"#;\n#[cfg(test)]\n#[path = \"edge_cases_tests.rs\"]\nmod checks;\n";
        assert_eq!(
            declared("src/lexer.rs", real),
            vec!["src/edge_cases_tests.rs".to_string()]
        );
    }

    #[test]
    fn declared_modules_do_not_read_documentation_as_code() {
        for fixture in [
            r#"#[doc = "mod unrelated_tests;"] pub struct Foo;"#,
            r##"#[doc = r#"
#[cfg(test)] #[path = "unrelated_tests.rs"] mod cases;
"#] pub struct Foo;"##,
        ] {
            assert!(
                rust_declared_module_files("src/lexer.rs", fixture).is_empty(),
                "{fixture}"
            );
        }
        let real = r##"#[doc = r#"#[cfg(test)] #[path = "unrelated_tests.rs"]"#]
#[path = "edge_cases_tests.rs"] mod checks;"##;
        assert_eq!(
            rust_declared_module_files("src/lexer.rs", real),
            vec![DeclaredModule {
                path: "src/edge_cases_tests.rs".to_string(),
                cfg_test: false,
            }]
        );
    }

    #[test]
    fn declared_modules_skip_all_macro_token_tree_delimiters() {
        let definition = "macro_rules! ignore { ($($t:tt)*) => {} }\n";
        for invocation in [
            "ignore!(#[cfg(test)] #[path = \"unrelated_tests.rs\"] mod tests;);",
            "ignore![#[cfg(test)] #[path = \"unrelated_tests.rs\"] mod tests;];",
            "ignore!{#[cfg(test)] #[path = \"unrelated_tests.rs\"] mod tests;}",
            "ignore!(\n [ { \"[\", r#\")\"#, '}' } ]\n #[cfg(test)] #[path = \"unrelated_tests.rs\"] mod tests;\n);",
        ] {
            let macro_only = format!("{definition}{invocation}\n");
            assert!(
                rust_declared_module_files("src/lexer.rs", &macro_only).is_empty(),
                "{macro_only}"
            );
            assert!(!rust_source_declares_tests_mod(&macro_only), "{macro_only}");

            let real = format!(
                "{macro_only}#[cfg(test)] #[path = \"edge_cases_tests.rs\"] pub(in crate::lexer) mod checks;\npub(crate) mod tests;\n"
            );
            assert_eq!(
                rust_declared_module_files("src/lexer.rs", &real),
                vec![
                    DeclaredModule {
                        path: "src/edge_cases_tests.rs".to_string(),
                        cfg_test: true,
                    },
                    DeclaredModule {
                        path: "src/lexer/tests.rs".to_string(),
                        cfg_test: false,
                    },
                    DeclaredModule {
                        path: "src/lexer/tests/mod.rs".to_string(),
                        cfg_test: false,
                    },
                ],
                "{real}"
            );
            assert!(rust_source_declares_tests_mod(&real), "{real}");
        }
    }

    #[test]
    fn macro_tokens_do_not_pair_unrelated_test_files() {
        for invocation in [
            "ignore!(#[cfg(test)] #[path = \"unrelated_tests.rs\"] mod cases;);",
            "ignore![#[cfg(test)] #[path = \"unrelated_tests.rs\"] mod cases;];",
        ] {
            let target = format!(
                "pub fn start() {{}}\nmacro_rules! ignore {{ ($($t:tt)*) => {{}} }}\n{invocation}\n"
            );
            let (_tmp, repo, base_id, target_id) = make_test_repo(&[
                ("src/lexer.rs", "pub fn start() {}\n", target.as_str()),
                (
                    "src/unrelated_tests.rs",
                    "#[test]\nfn works() {}\n",
                    "#[test]\nfn works() { assert_eq!(2 + 2, 4); }\n",
                ),
            ]);
            let diff = make_diff_with_ids(
                base_id,
                target_id,
                vec![
                    mock_file_change("src/lexer.rs", FileStatus::Modified, 2, 0),
                    mock_file_change("src/unrelated_tests.rs", FileStatus::Modified, 1, 1),
                ],
            );
            let signal = compute_coverage_signal(&[diff], None, Some(&repo));
            assert!(signal.covered_files.is_empty(), "{target}: {signal:?}");
            assert_eq!(signal.uncovered_files, vec!["src/lexer.rs"], "{target}");
        }
    }

    #[test]
    fn raw_path_attributes_do_not_fall_back_to_default_modules() {
        for fixture in [
            r#"#[cfg(test)] #[path = r"../../outside_tests.rs"] mod unrelated_tests;"#,
            r##"#[cfg(test)] #[path = r#"../../outside_tests.rs"#] mod unrelated_tests;"##,
        ] {
            assert!(
                rust_declared_module_files("src/lexer.rs", fixture).is_empty(),
                "{fixture}"
            );
        }
        for fixture in [
            r#"#[cfg(test)] #[path = r"../shared_tests.rs"] mod unrelated_tests;"#,
            r##"#[cfg(test)] #[path = r#"../shared_tests.rs"#] mod unrelated_tests;"##,
        ] {
            assert_eq!(
                rust_declared_module_files("src/lexer.rs", fixture),
                vec![DeclaredModule {
                    path: "shared_tests.rs".to_string(),
                    cfg_test: true,
                }],
                "{fixture}"
            );
        }
    }

    #[test]
    fn unrelated_tests_are_not_paired_by_doc_text_or_an_external_raw_path() {
        for target in [
            "#[doc = \"mod unrelated_tests;\"] pub struct Foo;\n",
            "#[cfg(test)] #[path = r\"../../outside_tests.rs\"] mod unrelated_tests;\n",
        ] {
            let (_tmp, repo, base_id, target_id) = make_test_repo(&[
                ("src/lexer.rs", "pub struct Foo;\n", target),
                (
                    "src/lexer/unrelated_tests.rs",
                    "#[test]\nfn works() {}\n",
                    "#[test]\nfn works() { assert_eq!(2 + 2, 4); }\n",
                ),
            ]);
            let diff = make_diff_with_ids(
                base_id,
                target_id,
                vec![
                    mock_file_change("src/lexer.rs", FileStatus::Modified, 1, 1),
                    mock_file_change("src/lexer/unrelated_tests.rs", FileStatus::Modified, 1, 1),
                ],
            );
            let signal = compute_coverage_signal(&[diff], None, Some(&repo));
            assert!(signal.covered_files.is_empty(), "{target}: {signal:?}");
            assert_eq!(signal.uncovered_files, vec!["src/lexer.rs"], "{target}");
        }
    }

    /// Every char-boundary prefix of non-ASCII Rust: the declaration reader
    /// and the scanner under it must not panic, whatever they cut through.
    #[test]
    fn declared_modules_survive_every_prefix_of_non_ascii_source() {
        let sample = "const S: char = '\u{142}'; /* za\u{17c}\u{f3}\u{142}\u{107} \" { */\nconst R: &str = r##\"\u{142}\u{f3}d\u{17a} }\"# \"##;\nconst B: &[u8] = b\"\\\"{\";\nfn f<'a>(x: &'a str) -> char { '\\'' }\n#[cfg(test)]\n#[path = \"g\u{119}\u{15b}_tests.rs\"]\nmod t;\n";
        for (end, _) in sample.char_indices().chain([(sample.len(), ' ')]) {
            let _ = rust_declared_module_files("src/lexer.rs", &sample[..end]);
        }
        assert_eq!(
            rust_declared_module_files("src/lexer.rs", sample)
                .into_iter()
                .map(|module| module.path)
                .collect::<Vec<_>>(),
            vec!["src/g\u{119}\u{15b}_tests.rs".to_string()]
        );
    }

    #[test]
    fn a_declared_path_above_the_repository_root_names_no_file() {
        let declared = |source: &str, content: &str| -> Vec<String> {
            rust_declared_module_files(source, content)
                .into_iter()
                .map(|module| module.path)
                .collect()
        };
        assert_eq!(
            declared(
                "src/lexer.rs",
                "#[cfg(test)]\n#[path = \"../../outside_tests.rs\"]\nmod t;\n"
            ),
            Vec::<String>::new()
        );
        assert_eq!(
            declared(
                "src/lexer.rs",
                "#[cfg(test)]\n#[path = \"../shared_tests.rs\"]\nmod t;\n"
            ),
            vec!["shared_tests.rs".to_string()]
        );
    }

    #[test]
    fn a_declared_test_module_after_a_char_brace_pairs_at_high() {
        let (_tmp, repo, base_id, target_id) = make_test_repo(&[
            (
                "src/lexer.rs",
                "pub fn start() {}\n",
                "pub fn start() -> char { OPEN }\nconst OPEN: char = '{';\n\n#[cfg(test)]\n#[path = \"edge_cases_tests.rs\"]\nmod checks;\n",
            ),
            (
                "src/edge_cases_tests.rs",
                "use super::*;\n",
                "use super::*;\n\n#[test]\nfn opens() { assert_eq!(start(), '{'); }\n",
            ),
        ]);
        let diff = make_diff_with_ids(
            base_id,
            target_id,
            vec![
                mock_file_change("src/lexer.rs", FileStatus::Modified, 5, 1),
                mock_file_change("src/edge_cases_tests.rs", FileStatus::Modified, 3, 0),
            ],
        );
        let signal = compute_coverage_signal(&[diff], None, Some(&repo));
        assert_eq!(
            signal.covered_files,
            vec![(
                "src/lexer.rs".to_string(),
                "src/edge_cases_tests.rs".to_string(),
                CoverageMatchTier::High
            )]
        );
    }

    #[test]
    fn a_production_module_named_like_a_test_is_not_a_test_module() {
        for (module, has_test, paired) in [
            ("pub fn split() -> u8 { 1 }\n", false, false),
            (
                "pub fn split() -> u8 { 1 }\n\n#[test]\nfn splits() { assert_eq!(split(), 1); }\n",
                true,
                true,
            ),
        ] {
            let (_tmp, repo, base_id, target_id) = make_test_repo(&[
                (
                    "src/lib.rs",
                    "pub fn a() {}\n",
                    "pub fn a() -> u8 { 2 }\nmod ab_test;\n",
                ),
                ("src/ab_test.rs", "pub fn split() {}\n", module),
            ]);
            let diff = make_diff_with_ids(
                base_id,
                target_id,
                vec![
                    mock_file_change("src/lib.rs", FileStatus::Modified, 2, 1),
                    mock_file_change("src/ab_test.rs", FileStatus::Modified, 2, 1),
                ],
            );
            let signal = compute_coverage_signal(&[diff], None, Some(&repo));
            let high_pair = signal.covered_files.contains(&(
                "src/lib.rs".to_string(),
                "src/ab_test.rs".to_string(),
                CoverageMatchTier::High,
            ));
            assert_eq!(
                high_pair, paired,
                "has_test={has_test}: {:?}",
                signal.covered_files
            );
        }
    }

    #[test]
    fn a_declared_test_module_outranks_an_import_guess() {
        let (_tmp, repo, base_id, target_id) = make_test_repo(&[
            (
                "src/formats/containers/parser.rs",
                "pub fn start() {}\n",
                "pub fn start() -> u8 { 1 }\n\n#[cfg(test)]\n#[path = \"parser_limits_tests.rs\"]\nmod limits_tests;\n",
            ),
            (
                "src/formats/containers/parser_limits_tests.rs",
                "use super::*;\n",
                "use super::*;\n\n#[test]\nfn expires() { assert_eq!(start(), 1); }\n",
            ),
            (
                "src/messages/routing/messages_tests.rs",
                "use crate::formats::containers::parser;\n",
                "use crate::formats::containers::parser;\n\n#[test]\nfn uses_parser() {}\n",
            ),
        ]);
        let diff = make_diff_with_ids(
            base_id,
            target_id,
            vec![
                mock_file_change(
                    "src/formats/containers/parser.rs",
                    FileStatus::Modified,
                    4,
                    1,
                ),
                mock_file_change(
                    "src/formats/containers/parser_limits_tests.rs",
                    FileStatus::Modified,
                    3,
                    0,
                ),
                mock_file_change(
                    "src/messages/routing/messages_tests.rs",
                    FileStatus::Modified,
                    3,
                    0,
                ),
            ],
        );

        let signal = compute_coverage_signal(&[diff], None, Some(&repo));

        assert_eq!(
            signal.covered_files,
            vec![(
                "src/formats/containers/parser.rs".to_string(),
                "src/formats/containers/parser_limits_tests.rs".to_string(),
                CoverageMatchTier::High
            )]
        );
    }

    #[test]
    fn changed_tests_that_spell_out_a_script_path_pair_with_the_script() {
        let hook_test = "import subprocess\nfrom pathlib import Path\nROOT = Path(__file__).resolve().parents[1]\nNOTIFY = ROOT / \"hooks\" / \"notify.sh\"\n\ndef test_notify():\n    subprocess.run([NOTIFY], check=True)\n";
        let loader_test = "import importlib.util\nfrom pathlib import Path\nSPEC = importlib.util.spec_from_file_location(\"router\", Path(__file__).resolve().parents[1] / \"event-router.py\")\n";
        let (_tmp, repo, base_id, target_id) = make_test_repo(&[
            ("hooks/notify.sh", "echo a\n", "echo b\n"),
            ("hooks/untested.sh", "echo a\n", "echo b\n"),
            ("tests/test_hooks.py", "# placeholder\n", hook_test),
            ("scripts/event-router.py", "A = 1\n", "A = 2\n"),
            (
                "scripts/tests/test_router.py",
                "# placeholder\n",
                loader_test,
            ),
        ]);
        let diff = make_diff_with_ids(
            base_id,
            target_id,
            vec![
                mock_file_change("hooks/notify.sh", FileStatus::Modified, 1, 1),
                mock_file_change("hooks/untested.sh", FileStatus::Modified, 1, 1),
                mock_file_change("tests/test_hooks.py", FileStatus::Modified, 5, 1),
                mock_file_change("scripts/event-router.py", FileStatus::Modified, 1, 1),
                mock_file_change("scripts/tests/test_router.py", FileStatus::Modified, 3, 1),
            ],
        );

        let signal = compute_coverage_signal(&[diff], None, Some(&repo));

        assert_eq!(
            signal.covered_files,
            vec![
                (
                    "hooks/notify.sh".to_string(),
                    "tests/test_hooks.py".to_string(),
                    CoverageMatchTier::Medium
                ),
                (
                    "scripts/event-router.py".to_string(),
                    "scripts/tests/test_router.py".to_string(),
                    CoverageMatchTier::Medium
                ),
            ]
        );
        // A script no changed test names stays uncovered.
        assert_eq!(signal.uncovered_files, vec!["hooks/untested.sh"]);
        assert_eq!(signal.confidence, "medium");
        assert!(
            signal
                .limitations
                .iter()
                .any(|limitation| limitation.starts_with("Script path matching"))
        );
    }

    #[test]
    fn each_changed_script_test_is_parsed_once_per_coverage_computation() {
        use super::super::coverage_script_paths::with_script_parse_counts;
        use CoverageMatchTier::{Low, Medium};

        let tmp = TempDir::new().unwrap();
        let east_test = "zones/east/tests/test_contract.py";
        let west_test = "zones/west/tests/runner.bats";
        let tests = [
            (
                east_test,
                "import subprocess\nsubprocess.run(['bash', '../alpha.sh'])\nsubprocess.run(['bash', '../beta.sh'])\nexpected = '../gamma.sh'\n",
            ),
            (
                "zones/east/tests/test_duplicate.py",
                "import subprocess\nsubprocess.run(['bash', '../alpha.sh'])\n",
            ),
            ("zones/west/tests/test_empty.py", "assert True\n"),
            (
                west_test,
                "run python3 ../delta.py\nrun bash ../epsilon.sh\n",
            ),
            ("zones/east/tests/notes.sh", "printf 'hello'\n"),
            ("zones/east/tests/ignored.rs", "// another language\n"),
        ];
        let mut files = Vec::new();
        for (path, content) in tests {
            let full = tmp.path().join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, content).unwrap();
            files.push(mock_file_change(path, FileStatus::Modified, 1, 0));
        }
        files.push(mock_file_change(
            "zones/west/tests/test_missing.py",
            FileStatus::Modified,
            1,
            0,
        ));
        let sources = [
            ("zones/east/alpha.sh", Some((east_test, Medium))),
            ("zones/east/beta.sh", Some((east_test, Medium))),
            ("zones/east/gamma.sh", Some((east_test, Low))),
            ("zones/west/delta.py", Some((west_test, Medium))),
            ("zones/west/epsilon.sh", Some((west_test, Medium))),
            // The identical relative filename in another directory is not a match.
            ("zones/west/alpha.sh", None),
            ("zones/west/absent.sh", None),
        ];
        for &(path, _) in &sources {
            files.push(mock_file_change(path, FileStatus::Modified, 1, 1));
        }
        let diff = mock_diff(files);
        let (signal, counts) =
            with_script_parse_counts(|| compute_coverage_signal(&[diff], Some(tmp.path()), None));
        assert_eq!(counts, [3, 2], "Python and shell analyses");
        let expected = sources
            .iter()
            .filter_map(|&(source, pair)| {
                pair.map(|(test, tier)| (source.to_string(), test.to_string(), tier))
            })
            .collect::<Vec<_>>();
        assert_eq!(signal.covered_files, expected);
        assert_eq!(
            signal.uncovered_files,
            vec!["zones/west/absent.sh", "zones/west/alpha.sh"]
        );
    }

    #[test]
    fn script_test_parse_cache_is_lazy_and_scoped_to_one_computation() {
        use super::super::coverage_script_paths::with_script_parse_counts;
        use CoverageMatchTier::{Low, Medium};

        let tmp = TempDir::new().unwrap();
        let test = "tests/test_contract.py";
        let test_full = tmp.path().join(test);
        std::fs::create_dir_all(test_full.parent().unwrap()).unwrap();
        std::fs::write(
            &test_full,
            "import subprocess\nsubprocess.run(['bash', 'scripts/action.sh'])\n",
        )
        .unwrap();
        let compute = |source| {
            with_script_parse_counts(|| {
                compute_coverage_signal(
                    &[mock_diff(vec![
                        mock_file_change(source, FileStatus::Modified, 1, 1),
                        mock_file_change(test, FileStatus::Modified, 1, 1),
                    ])],
                    Some(tmp.path()),
                    None,
                )
            })
        };
        // A non-script source never triggers the script parsers.
        assert_eq!(compute("src/unrelated.rs").1, [0, 0]);
        let (first, counts) = compute("scripts/action.sh");
        assert_eq!(counts, [1, 0]);
        assert_eq!(
            first.covered_files,
            vec![("scripts/action.sh".to_string(), test.to_string(), Medium)]
        );
        // New content must be parsed afresh by the next computation.
        std::fs::write(&test_full, "expected = 'scripts/action.sh'\n").unwrap();
        let (second, counts) = compute("scripts/action.sh");
        assert_eq!(counts, [1, 0]);
        assert_eq!(
            second.covered_files,
            vec![("scripts/action.sh".to_string(), test.to_string(), Low)]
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

    #[test]
    fn coverage_untouched_preexisting_inline_tests_do_not_inflate_ratio() {
        // 15 changed `.rs` files where 6 have real matching test changes, 6 carry
        // pre-existing untouched `#[cfg(test)]` modules (including edits 2 lines
        // above `#[cfg(test)]` so it appears as diff context, and a test deletion
        // without additions), and 3 have no tests.
        // Coverage MUST stay 6/15 (40%), NOT inflate to 12/15 (80%).
        let preexisting_test_mod = "\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn preexisting_test() {\n        assert_eq!(1 + 1, 2);\n    }\n}\n";
        let mut repo_files: Vec<(String, String, String)> = Vec::new();
        let mut diff_changes: Vec<FileChange> = Vec::new();

        // 6 files with real changed external test files
        for i in 1..=6 {
            let src = format!("src/mod_{i}.rs");
            let test = format!("tests/mod_{i}_test.rs");
            repo_files.push((
                src.clone(),
                format!("pub fn f_{i}() -> u32 {{ {i} }}\n"),
                format!("pub fn f_{i}() -> u32 {{ {} }}\n", i + 10),
            ));
            repo_files.push((
                test.clone(),
                format!("#[test]\nfn test_f_{i}() {{}}\n"),
                format!("#[test]\nfn test_f_{i}() {{ assert_eq!({i}, {i}); }}\n"),
            ));
            diff_changes.push(mock_file_change(&src, FileStatus::Modified, 1, 1));
            diff_changes.push(mock_file_change(&test, FileStatus::Modified, 1, 1));
        }

        // router.rs: edited 2 lines above `#[cfg(test)]` so `#[cfg(test)]` is a context `' '` line
        repo_files.push((
            "src/router.rs".to_string(),
            format!(
                "pub fn dispatch_route() -> &'static str {{\n    \"v1\"\n}}{preexisting_test_mod}"
            ),
            format!(
                "pub fn dispatch_route() -> &'static str {{\n    \"v2\"\n}}{preexisting_test_mod}"
            ),
        ));
        diff_changes.push(mock_file_change(
            "src/router.rs",
            FileStatus::Modified,
            1,
            1,
        ));

        // worker.rs: deletes an existing inline test (`-` lines only, zero added test code)
        repo_files.push((
            "src/worker.rs".to_string(),
            "pub fn run_worker() -> u32 { 1 }\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn old_test() { assert_eq!(1, 1); }\n    #[test]\n    fn kept_test() { assert_eq!(2, 2); }\n}\n".to_string(),
            "pub fn run_worker() -> u32 { 2 }\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn kept_test() { assert_eq!(2, 2); }\n}\n".to_string(),
        ));
        diff_changes.push(mock_file_change(
            "src/worker.rs",
            FileStatus::Modified,
            1,
            3,
        ));

        // 4 more files with untouched pre-existing inline tests far below production change
        let filler: String = (0..15)
            .map(|n| format!("pub fn pad_{n}() {{}}\n"))
            .collect();
        for name in ["src/u3.rs", "src/u4.rs", "src/u5.rs", "src/u6.rs"] {
            repo_files.push((
                name.to_string(),
                format!("pub fn run() -> u32 {{ 1 }}\n{filler}{preexisting_test_mod}"),
                format!("pub fn run() -> u32 {{ 2 }}\n{filler}{preexisting_test_mod}"),
            ));
            diff_changes.push(mock_file_change(name, FileStatus::Modified, 1, 1));
        }

        // 3 files with no tests at all
        for name in ["src/raw1.rs", "src/raw2.rs", "src/raw3.rs"] {
            repo_files.push((
                name.to_string(),
                "pub fn raw() -> u32 { 1 }\n".to_string(),
                "pub fn raw() -> u32 { 2 }\n".to_string(),
            ));
            diff_changes.push(mock_file_change(name, FileStatus::Modified, 1, 1));
        }

        let file_refs: Vec<(&str, &str, &str)> = repo_files
            .iter()
            .map(|(p, o, n)| (p.as_str(), o.as_str(), n.as_str()))
            .collect();
        let (_tmp, repo, base_id, target_id) = make_test_repo(&file_refs);
        let diff = make_diff_with_ids(base_id, target_id, diff_changes);

        let signal = compute_coverage_signal(&[diff], None, Some(&repo));
        assert_eq!(signal.total_source_files, 15);
        assert_eq!(signal.covered_count, 6);
        assert_eq!(signal.inline_tested_count, 0);
        assert_eq!(signal.coverage_pct, Some(40));
        assert!(
            signal
                .uncovered_files
                .contains(&"src/router.rs".to_string())
        );
        assert!(
            signal
                .uncovered_files
                .contains(&"src/worker.rs".to_string())
        );
    }

    #[test]
    fn coverage_modified_inside_existing_inline_test_module_counts_as_covered() {
        let base_mod: String = (0..12)
            .map(|n| format!("    #[test]\n    fn existing_{n}() {{ assert_eq!({n}, {n}); }}\n"))
            .collect();
        let old_src = format!(
            "pub fn compute(x: i32) -> i32 {{ x + 1 }}\n\n#[cfg(test)]\nmod tests {{\n{base_mod}}}\n"
        );
        let new_src = format!(
            "pub fn compute(x: i32) -> i32 {{ x + 2 }}\n\n#[cfg(test)]\nmod tests {{\n{base_mod}    #[test]\n    fn new_case() {{ assert_eq!(super::compute(2), 4); }}\n}}\n"
        );
        let (_tmp, repo, base_id, target_id) =
            make_test_repo(&[("src/engine.rs", &old_src, &new_src)]);
        let diff = make_diff_with_ids(
            base_id,
            target_id,
            vec![mock_file_change(
                "src/engine.rs",
                FileStatus::Modified,
                3,
                1,
            )],
        );

        let signal = compute_coverage_signal(&[diff], None, Some(&repo));
        assert_eq!(signal.inline_tested_count, 1);
        assert_eq!(signal.covered_count, 1);
        assert_eq!(signal.coverage_pct, Some(100));
        assert!(signal.uncovered_files.is_empty());
    }

    #[test]
    fn coverage_comment_only_edit_inside_inline_test_module_does_not_count() {
        let old_src = "pub fn compute(x: i32) -> i32 { x + 1 }\n\n\
                       #[cfg(test)]\n\
                       mod tests {\n\
                           #[test]\n\
                           fn existing() { assert_eq!(super::compute(1), 2); }\n\
                       }\n";
        let new_src = "pub fn compute(x: i32) -> i32 { x + 2 }\n\n\
                       #[cfg(test)]\n\
                       mod tests {\n\
                           // comment-only edit inside test module\n\
                           /* multi-line\n\
                              comment only */\n\
                           #[test]\n\
                           fn existing() { assert_eq!(super::compute(1), 2); }\n\
                       }\n";
        let (_tmp, repo, base_id, target_id) =
            make_test_repo(&[("src/engine.rs", old_src, new_src)]);
        let diff = make_diff_with_ids(
            base_id,
            target_id,
            vec![mock_file_change(
                "src/engine.rs",
                FileStatus::Modified,
                4,
                1,
            )],
        );

        let signal = compute_coverage_signal(&[diff], None, Some(&repo));
        assert_eq!(signal.inline_tested_count, 0);
        assert_eq!(signal.uncovered_files, vec!["src/engine.rs"]);
    }

    #[test]
    fn coverage_mnemonic_prefix_and_noprefix_diffs_detect_inline_hunks() {
        let head = "pub fn f() -> u32 { 2 }\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() { assert_eq!(super::f(), 2); }\n}\n";
        for header in [
            "+++ b/src/foo.rs",
            "+++ c/src/foo.rs",
            "+++ w/src/foo.rs",
            "+++ src/foo.rs",
        ] {
            let added_patch = format!(
                "diff --git a/src/foo.rs b/src/foo.rs\n--- a/src/foo.rs\n{header}\n@@ -1,6 +1,7 @@\n pub fn f() -> u32 {{ 2 }}\n \n #[cfg(test)]\n mod tests {{\n+    #[test]\n+    fn t() {{ assert_eq!(super::f(), 2); }}\n }}\n"
            );
            assert!(
                rust_inline_test_hunk_changed("src/foo.rs", &[&added_patch], Some(head)),
                "header `{header}` must match added inline test hunk"
            );
            let context_only_patch = format!(
                "diff --git a/src/foo.rs b/src/foo.rs\n--- a/src/foo.rs\n{header}\n@@ -1,6 +1,6 @@\n-pub fn f() -> u32 {{ 1 }}\n+pub fn f() -> u32 {{ 2 }}\n \n #[cfg(test)]\n mod tests {{\n     #[test]\n     fn t() {{ assert_eq!(super::f(), 2); }}\n }}\n"
            );
            assert!(
                !rust_inline_test_hunk_changed("src/foo.rs", &[&context_only_patch], Some(head)),
                "header `{header}` must NOT match untouched context lines"
            );
        }
    }

    #[test]
    fn coverage_rust_module_root_pairs_with_internal_tests_module_both_directions() {
        // `src/lib.rs` (and workspace `crates/.../src/mod.rs`) modified alongside
        // internal `src/tests/drafting.rs` MUST pair (`Medium`), while an unrelated
        // non-root source file or a test without `crate::`/`super::` stays uncovered.
        let (_tmp, repo, base_id, target_id) = make_test_repo(&[
            (
                "src/lib.rs",
                "pub mod other;\n#[cfg(test)]\nmod tests;\npub fn draft_note() -> u32 { 1 }\n",
                "pub mod other;\n#[cfg(test)]\nmod tests;\npub fn draft_note() -> u32 { 2 }\n",
            ),
            (
                "src/other.rs",
                "pub fn unrelated_calc() -> u32 { 1 }\n",
                "pub fn unrelated_calc() -> u32 { 2 }\n",
            ),
            (
                "src/tests/drafting.rs",
                "use crate::draft_note;\n#[test]\nfn draft_works() { assert_eq!(draft_note(), 1); }\n",
                "use crate::draft_note;\n#[test]\nfn draft_works() { assert_eq!(draft_note(), 2); }\n",
            ),
            (
                "crates/notes/src/mod.rs",
                "pub fn format_note() -> u32 { 1 }\n#[cfg(test)]\nmod tests;\n",
                "pub fn format_note() -> u32 { 2 }\n#[cfg(test)]\nmod tests;\n",
            ),
            (
                "crates/notes/src/tests/drafting.rs",
                "use super::format_note;\n#[test]\nfn format_works() { assert_eq!(format_note(), 1); }\n",
                "use super::format_note;\n#[test]\nfn format_works() { assert_eq!(format_note(), 2); }\n",
            ),
        ]);
        let diff = make_diff_with_ids(
            base_id,
            target_id,
            vec![
                mock_file_change("src/lib.rs", FileStatus::Modified, 1, 1),
                mock_file_change("src/other.rs", FileStatus::Modified, 1, 1),
                mock_file_change("src/tests/drafting.rs", FileStatus::Modified, 1, 1),
                mock_file_change("crates/notes/src/mod.rs", FileStatus::Modified, 1, 1),
                mock_file_change(
                    "crates/notes/src/tests/drafting.rs",
                    FileStatus::Modified,
                    1,
                    1,
                ),
            ],
        );

        let signal = compute_coverage_signal(&[diff], None, Some(&repo));
        assert!(signal.covered_files.contains(&(
            "src/lib.rs".to_string(),
            "src/tests/drafting.rs".to_string(),
            CoverageMatchTier::Medium,
        )));
        assert!(signal.covered_files.contains(&(
            "crates/notes/src/mod.rs".to_string(),
            "crates/notes/src/tests/drafting.rs".to_string(),
            CoverageMatchTier::Medium,
        )));
        assert_eq!(signal.uncovered_files, vec!["src/other.rs"]);

        // Negative direction: `src/lib.rs` with NO `mod tests;` and a test file with NO `crate::`/`super::`
        let (_tmp2, repo2, base2, target2) = make_test_repo(&[
            (
                "src/lib.rs",
                "pub fn isolated_api() -> u32 { 1 }\n",
                "pub fn isolated_api() -> u32 { 2 }\n",
            ),
            (
                "src/tests/standalone.rs",
                "#[test]\nfn math() { assert_eq!(2 + 2, 4); }\n",
                "#[test]\nfn math() { assert_eq!(2 + 3, 5); }\n",
            ),
        ]);
        let diff2 = make_diff_with_ids(
            base2,
            target2,
            vec![
                mock_file_change("src/lib.rs", FileStatus::Modified, 1, 1),
                mock_file_change("src/tests/standalone.rs", FileStatus::Modified, 1, 1),
            ],
        );
        let signal2 = compute_coverage_signal(&[diff2], None, Some(&repo2));
        assert_eq!(signal2.covered_count, 0);
        assert_eq!(signal2.uncovered_files, vec!["src/lib.rs"]);
    }

    #[test]
    fn coverage_same_crate_rust_integration_test_links_only_via_crate_and_symbol() {
        // Same-crate `tests/*.rs` links via Cargo.toml crate ident + symbol match
        // at `CoverageMatchTier::Low` with an explicit heuristic limitation note;
        // unrelated files in the same crate and files in another crate stay uncovered.
        let (_tmp, repo, base_id, target_id) = make_test_repo(&[
            (
                "crates/service/Cargo.toml",
                "[package]\nname = \"acme-service\"\nversion = \"0.1.0\"\n",
                "[package]\nname = \"acme-service\"\nversion = \"0.1.0\"\n",
            ),
            (
                "crates/service/src/auth.rs",
                "pub fn verify_member(id: &str) -> bool { !id.is_empty() }\n",
                "pub fn verify_member(id: &str) -> bool { id.len() > 2 }\n",
            ),
            (
                "crates/service/src/billing.rs",
                "pub fn compute_invoice(cents: u64) -> u64 { cents }\n",
                "pub fn compute_invoice(cents: u64) -> u64 { cents + 1 }\n",
            ),
            (
                "crates/service/tests/member_flow.rs",
                "use acme_service::verify_member;\n#[test]\nfn accepts_member() { assert!(verify_member(\"u1\")); }\n",
                "use acme_service::verify_member;\n#[test]\nfn accepts_member() { assert!(verify_member(\"u12\")); }\n",
            ),
            (
                "crates/other/Cargo.toml",
                "[package]\nname = \"acme-other\"\nversion = \"0.1.0\"\n",
                "[package]\nname = \"acme-other\"\nversion = \"0.1.0\"\n",
            ),
            (
                "crates/other/src/auth.rs",
                "pub fn verify_member(id: &str) -> bool { !id.is_empty() }\n",
                "pub fn verify_member(id: &str) -> bool { id.len() > 3 }\n",
            ),
        ]);
        let diff = make_diff_with_ids(
            base_id,
            target_id,
            vec![
                mock_file_change("crates/service/src/auth.rs", FileStatus::Modified, 1, 1),
                mock_file_change("crates/service/src/billing.rs", FileStatus::Modified, 1, 1),
                mock_file_change(
                    "crates/service/tests/member_flow.rs",
                    FileStatus::Modified,
                    1,
                    1,
                ),
                mock_file_change("crates/other/src/auth.rs", FileStatus::Modified, 1, 1),
            ],
        );

        let signal = compute_coverage_signal(&[diff], None, Some(&repo));
        assert_eq!(signal.covered_count, 1);
        assert_eq!(
            signal.covered_files,
            vec![(
                "crates/service/src/auth.rs".to_string(),
                "crates/service/tests/member_flow.rs".to_string(),
                CoverageMatchTier::Low,
            )]
        );
        assert_eq!(
            signal.uncovered_files,
            vec![
                "crates/other/src/auth.rs".to_string(),
                "crates/service/src/billing.rs".to_string(),
            ]
        );
        assert!(
            signal
                .limitations
                .iter()
                .any(|lim| lim.contains("does not prove full execution coverage")),
            "integration recovery must state it does not prove full execution coverage: {:?}",
            signal.limitations
        );
    }

    #[test]
    fn cfg_test_attribute_rejects_not_test_and_handles_multiline_and_multiple_cfgs() {
        // Negative cases: `not(test)`, `not(all(...))`, `feature = "test"`.
        assert!(!is_cfg_test_attribute("#[cfg(not(test))]"));
        assert!(!is_cfg_test_attribute("#[cfg(all(not(test), unix))]"));
        assert!(!is_cfg_test_attribute("#[cfg(not(all(test, unix)))]"));
        assert!(!is_cfg_test_attribute("#[cfg(feature = \"test\")]"));
        assert!(!is_cfg_test_attribute("#[cfg(unix)]"));

        // Positive cases: multi-line `all(...)`, second `#[cfg(...)]` on the same line.
        assert!(is_cfg_test_attribute("#[cfg(test)]"));
        assert!(is_cfg_test_attribute(
            "#[cfg(all(\n    test,\n    unix,\n))]"
        ));
        assert!(is_cfg_test_attribute(
            "#[cfg(unix)] #[cfg(all(test, feature = \"x\"))]"
        ));
        assert!(is_cfg_test_attribute(
            "#[cfg(all(unix, any(feature = \"bench\", test)))]"
        ));

        // End-to-end region detection: `#[cfg(not(test))] mod prod_only` must NOT be a test region.
        let prod_only_src = "#[cfg(not(test))]\n\
mod prod_only {\n\
    pub fn helper() -> u32 { 1 }\n\
}\n";
        assert!(
            find_rust_inline_test_regions(prod_only_src).0.is_empty(),
            "#[cfg(not(test))] mod prod_only must never be classified as inline test"
        );

        // End-to-end: multi-line `#[cfg(all(\n test, unix))] mod custom_suite` IS detected.
        let multiline_cfg_old = "pub fn calc() -> u32 { 1 }\n";
        let multiline_cfg_new = "pub fn calc() -> u32 { 2 }\n\n\
#[cfg(all(\n\
    test,\n\
    unix,\n\
))]\n\
mod custom_suite {\n\
    #[test]\n\
    fn works() { assert_eq!(super::calc(), 2); }\n\
}\n";
        let (_tmp, repo, base, target) =
            make_test_repo(&[("src/multiline.rs", multiline_cfg_old, multiline_cfg_new)]);
        let diff = make_diff_with_ids(
            base,
            target,
            vec![mock_file_change(
                "src/multiline.rs",
                FileStatus::Modified,
                8,
                1,
            )],
        );
        let signal = compute_coverage_signal(&[diff], None, Some(&repo));
        assert_eq!(signal.inline_tested_count, 1);
        assert!(signal.uncovered_files.is_empty());

        // End-to-end: multiple `#[cfg(...)]` on one line before `mod custom_suite`.
        let multi_attr_new = "pub fn calc() -> u32 { 2 }\n\n\
#[cfg(unix)] #[cfg(all(test, feature = \"x\"))]\n\
mod custom_suite {\n\
    #[test]\n\
    fn works() { assert_eq!(super::calc(), 2); }\n\
}\n";
        let (_tmp2, repo2, base2, target2) =
            make_test_repo(&[("src/multi_attr.rs", multiline_cfg_old, multi_attr_new)]);
        let diff2 = make_diff_with_ids(
            base2,
            target2,
            vec![mock_file_change(
                "src/multi_attr.rs",
                FileStatus::Modified,
                6,
                1,
            )],
        );
        let signal2 = compute_coverage_signal(&[diff2], None, Some(&repo2));
        assert_eq!(signal2.inline_tested_count, 1);
        assert!(signal2.uncovered_files.is_empty());
    }

    #[test]
    fn diff_hunk_tracking_survives_triple_dash_and_blocks_cross_file_poison() {
        // 1. Removed `-- old` renders as `--- old` inside the hunk; hunk tracking
        //    must NOT drop the hunk before the subsequent `+#[test]` addition.
        let head_a = "pub fn render() -> &'static str {\n\
    \"new\"\n\
}\n\
#[cfg(test)]\n\
mod tests {\n\
    #[test]\n\
    fn renders_new() { assert_eq!(super::render(), \"new\"); }\n\
}\n";
        let patch_with_triple_dash = "\
diff --git a/src/a.rs b/src/a.rs
--- a/src/a.rs
+++ b/src/a.rs
@@ -1,6 +1,8 @@
 pub fn render() -> &'static str {
--- old
+    \"new\"
 }
 #[cfg(test)]
 mod tests {
+    #[test]
+    fn renders_new() { assert_eq!(super::render(), \"new\"); }
 }
";
        assert!(
            rust_inline_test_hunk_changed("src/a.rs", &[patch_with_triple_dash], Some(head_a)),
            "`--- old` inside a hunk must not abort hunk line tracking"
        );

        // 2. Added `++ b/src/other.rs` renders as `+++ b/src/other.rs` inside `src/fixture.rs`'s
        //    hunk; it must NOT poison `src/other.rs` as having added inline tests.
        let head_other = "pub fn other() -> u32 { 1 }\n\
#[cfg(test)]\n\
mod tests {\n\
    #[test]\n\
    fn existing() { assert_eq!(super::other(), 1); }\n\
}\n";
        let patch_with_poison = "\
diff --git a/src/fixture.rs b/src/fixture.rs
--- a/src/fixture.rs
+++ b/src/fixture.rs
@@ -1,2 +1,7 @@
 pub const PATCH: &str = \"
+++ b/src/other.rs
+@@ -1,5 +1,6 @@
+#[test]
+fn poisoned() {}
 \";
diff --git a/src/other.rs b/src/other.rs
--- a/src/other.rs
+++ b/src/other.rs
@@ -1,3 +1,3 @@
-pub fn other() -> u32 { 0 }
+pub fn other() -> u32 { 1 }
 #[cfg(test)]
 mod tests {
";
        let indexed = index_patch_sections(&[patch_with_poison]);
        assert!(
            !indexed
                .get("src/other.rs")
                .is_some_and(|sec| sec.contains("fn poisoned()")),
            "poisoned `+++ b/src/other.rs` inside another hunk must stay in src/fixture.rs"
        );
        assert!(
            !rust_inline_test_hunk_changed("src/other.rs", &[patch_with_poison], Some(head_other)),
            "cross-file `+++ b/src/other.rs` inside another file's hunk must never cover src/other.rs"
        );
        assert!(
            !rust_inline_test_hunk_changed("src/other.rs", &[patch_with_poison], None),
            "patch-only fallback must also reject cross-file `+++ b/src/other.rs` poison"
        );
    }

    #[test]
    fn source_scanner_handles_multiline_raw_string_edit_in_test_and_blocks_patch_only_fps() {
        // 1. Editing inside a multi-line `r#"..."#` fixture inside `#[test]` is substantive.
        let old_src = "pub fn parse_cfg(s: &str) -> bool { !s.is_empty() }\n\n\
#[cfg(test)]\n\
mod tests {\n\
    #[test]\n\
    fn parses_fixture() {\n\
        let fixture = r#\"\n\
// fixture header\n\
mode = v1\n\
\"#;\n\
        assert!(super::parse_cfg(fixture));\n\
    }\n\
}\n";
        let new_src = "pub fn parse_cfg(s: &str) -> bool { s.contains(\"v2\") }\n\n\
#[cfg(test)]\n\
mod tests {\n\
    #[test]\n\
    fn parses_fixture() {\n\
        let fixture = r#\"\n\
// fixture header\n\
mode = v2\n\
\"#;\n\
        assert!(super::parse_cfg(fixture));\n\
    }\n\
}\n";
        let (_tmp, repo, base, target) = make_test_repo(&[("src/cfg_parser.rs", old_src, new_src)]);
        let diff = make_diff_with_ids(
            base,
            target,
            vec![mock_file_change(
                "src/cfg_parser.rs",
                FileStatus::Modified,
                2,
                2,
            )],
        );
        let signal = compute_coverage_signal(&[diff], None, Some(&repo));
        assert_eq!(
            signal.inline_tested_count, 1,
            "editing a multi-line raw string inside #[test] must count as a substantive test change"
        );
        assert!(signal.uncovered_files.is_empty());

        // 2. Patch-only fallback (`head_content = None`) must reject `#[tokio::test]` in strings
        //    and `#[test]` inside trailing line comments.
        let false_positive_patch = "\
diff --git a/src/prod.rs b/src/prod.rs
--- a/src/prod.rs
+++ b/src/prod.rs
@@ -1,1 +1,3 @@
 pub fn run() {
+    let label = \"#[tokio::test]\";
+    let _ = label; // #[test]
 }
";
        assert!(
            !rust_inline_test_hunk_changed("src/prod.rs", &[false_positive_patch], None),
            "string literals and comments carrying #[test] must not match in patch-only fallback"
        );
    }

    #[test]
    fn strategy_5b_hardens_mod_tests_symbols_crate_prefix_and_toml_parsing() {
        // 1. `rust_source_declares_tests_mod` matches ONLY external `mod tests;`, never inline `mod tests { ... }`.
        assert!(rust_source_declares_tests_mod("#[cfg(test)]\nmod tests;\n"));
        assert!(rust_source_declares_tests_mod("pub(crate) mod tests;\n"));
        assert!(!rust_source_declares_tests_mod(
            "#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() {}\n}\n"
        ));
        assert!(!rust_source_declares_tests_mod("// mod tests;\n"));
        assert!(!rust_source_declares_tests_mod(
            "const S: &str = \"mod tests;\";\n"
        ));

        // 2. `parse_cargo_crate_ident` uses real TOML parsing (`[lib].name` overrides `[package].name`,
        //    handles inline tables, whitespace, `#` inside strings, and rejects invalid TOML).
        assert_eq!(
            parse_cargo_crate_ident(
                "[package]\nname = \"pkg-name\"\n\n[ lib ]\nname = \"custom-lib\"\n"
            ),
            Some("custom_lib".to_string())
        );
        assert_eq!(
            parse_cargo_crate_ident("package = { name = \"inline-crate\", version = \"0.1.0\" }\n"),
            Some("inline_crate".to_string())
        );
        assert_eq!(parse_cargo_crate_ident("not = [valid toml"), None);

        // 3. `src_symbols` uses full `src_content` via `SourceScanner` (ignores `fn fake_symbol`
        //    inside multi-line raw strings) and `test_body` strips comments/strings + enforces
        //    left token boundary on `{crate_ident}::` (`other_acme_service::` does NOT match `acme_service::`).
        let (_tmp, repo, base, target) = make_test_repo(&[
            (
                "crates/service/Cargo.toml",
                "[package]\nname = \"acme-service\"\nversion = \"0.1.0\"\n",
                "[package]\nname = \"acme-service\"\nversion = \"0.1.0\"\n",
            ),
            (
                "crates/service/src/lib.rs",
                "pub fn root_only() -> u32 { 1 }\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn inline_only() {}\n}\n",
                "pub fn root_only() -> u32 { 2 }\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn inline_only() {}\n}\n",
            ),
            (
                "crates/service/src/tests/unrelated.rs",
                "use crate::something_else;\n#[test]\nfn t() {}\n",
                "use crate::something_else;\n#[test]\nfn t() { let _ = 1; }\n",
            ),
            (
                "crates/service/src/docs_only.rs",
                "pub const DOC: &str = r#\"\nfn fake_symbol() {}\n\"#;\n",
                "pub const DOC: &str = r#\"\nfn fake_symbol() {}\nfn added_fake_symbol() {}\n\"#;\n",
            ),
            (
                "crates/service/src/auth.rs",
                "pub fn verify_member(id: &str) -> bool { !id.is_empty() }\n",
                "pub fn verify_member(id: &str) -> bool { id.len() > 2 }\n",
            ),
            (
                "crates/service/tests/other_crate_prefix.rs",
                "use other_acme_service::verify_member;\n// acme_service::verify_member\n#[test]\nfn t() { let _ = \"acme_service::verify_member\"; }\n",
                "use other_acme_service::verify_member;\n// acme_service::verify_member\n#[test]\nfn t() { let _ = \"acme_service::verify_member\"; let _ = 2; }\n",
            ),
            (
                "crates/service/tests/fake_symbol_ref.rs",
                "use acme_service::other;\n#[test]\nfn t() { let _ = added_fake_symbol; }\n",
                "use acme_service::other;\n#[test]\nfn t() { let _ = added_fake_symbol; let _ = 2; }\n",
            ),
        ]);
        let diff = make_diff_with_ids(
            base,
            target,
            vec![
                mock_file_change("crates/service/src/lib.rs", FileStatus::Modified, 1, 1),
                mock_file_change(
                    "crates/service/src/tests/unrelated.rs",
                    FileStatus::Modified,
                    1,
                    1,
                ),
                mock_file_change(
                    "crates/service/src/docs_only.rs",
                    FileStatus::Modified,
                    1,
                    0,
                ),
                mock_file_change("crates/service/src/auth.rs", FileStatus::Modified, 1, 1),
                mock_file_change(
                    "crates/service/tests/other_crate_prefix.rs",
                    FileStatus::Modified,
                    1,
                    1,
                ),
                mock_file_change(
                    "crates/service/tests/fake_symbol_ref.rs",
                    FileStatus::Modified,
                    1,
                    1,
                ),
            ],
        );

        let signal = compute_coverage_signal(&[diff], None, Some(&repo));
        assert_eq!(
            signal.covered_count, 0,
            "inline `mod tests {{}}`, raw-string `fn`, and `other_acme_service::`/comment refs must not match: {:?}",
            signal.covered_files
        );
        assert_eq!(
            signal.uncovered_files,
            vec![
                "crates/service/src/auth.rs",
                "crates/service/src/docs_only.rs",
                "crates/service/src/lib.rs",
            ]
        );
    }

    #[test]
    fn empty_or_partial_patch_slices_fall_back_to_repo_and_fail_closed_without_repo() {
        let old_src = "pub fn val() -> u32 { 1 }\n";
        let new_src = "pub fn val() -> u32 { 2 }\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() { assert_eq!(super::val(), 2); }\n}\n";
        let (_tmp, repo, base, target) = make_test_repo(&[("src/lib.rs", old_src, new_src)]);
        let diff = make_diff_with_ids(
            base,
            target,
            vec![mock_file_change("src/lib.rs", FileStatus::Modified, 5, 1)],
        );

        // 1. Empty string inside `patch_texts` must NOT suppress `repo.file_diff` fallback.
        let signal_with_empty_patch = compute_coverage_signal_with_patches(
            std::slice::from_ref(&diff),
            None,
            Some(&repo),
            &[String::new()],
        );
        assert!(signal_with_empty_patch.inline_tests_checked);
        assert_eq!(signal_with_empty_patch.inline_tested_count, 1);

        // 2. Partial `patch_texts` missing `src/lib.rs` must still fall back to `repo.file_diff`.
        let unrelated_patch =
            "diff --git a/src/other.rs b/src/other.rs\n--- a/src/other.rs\n+++ b/src/other.rs\n@@ -1 +1 @@\n-a\n+b\n"
                .to_string();
        let signal_with_partial_patch = compute_coverage_signal_with_patches(
            std::slice::from_ref(&diff),
            None,
            Some(&repo),
            &[unrelated_patch],
        );
        assert!(signal_with_partial_patch.inline_tests_checked);
        assert_eq!(signal_with_partial_patch.inline_tested_count, 1);

        // 3. Empty string inside `patch_texts` WITHOUT `repo` must NOT claim `inline_tests_checked`.
        let signal_without_repo =
            compute_coverage_signal_with_patches(&[diff], None, None, &[String::new()]);
        assert!(
            !signal_without_repo.inline_tests_checked,
            "empty patch slice without repo must leave inline_tests_checked = false"
        );
        assert_eq!(signal_without_repo.inline_tested_count, 0);
    }

    #[test]
    fn find_matching_test_prefers_later_high_over_earlier_low() {
        let src = mock_file_change(
            "apps/desktop/src/scheduler/time.ts",
            FileStatus::Modified,
            5,
            1,
        );
        let foreign_test = mock_file_change(
            "apps/desktop/src/other-module/__tests__/time.test.ts",
            FileStatus::Modified,
            5,
            1,
        );
        let local_test = mock_file_change(
            "apps/desktop/src/scheduler/__tests__/time.test.ts",
            FileStatus::Modified,
            5,
            1,
        );

        let matched = find_matching_test(&src, &[&foreign_test, &local_test]);
        assert_eq!(
            matched.map(|(fc, tier)| (fc.path.as_str(), tier)),
            Some((
                "apps/desktop/src/scheduler/__tests__/time.test.ts",
                CoverageMatchTier::High,
            ))
        );
    }

    #[test]
    fn ts_extractor_handles_require_dynamic_import_import_actual_side_effect_and_tsx() {
        let content = r#"
// import { commentedOut } from "../commented";
/*
  import { blockCommented } from "../block";
*/
import "./side-effect";
import {
  formatDate,
  type DateOptions,
} from "../time";
import type { OnlyType } from "../only-type";
import { type OnlyA, type OnlyB } from "../inline-types";
const cjs = require("../cjs-mod");
const dyn = await import("../dyn-mod");
const actual = await vi.importActual<typeof import("../actual-mod")>("../actual-mod");
const jestActual = jest.requireActual("../jest-actual");
vi.mock("../mocked-vi", () => ({ ok: true }));
jest.mock("../mocked-jest");
export * from "./reexported";
export type { IgnoredType } from "./type-reexport";
const re = /"from '..\/fake-regex'"/;
const tpl = `import { x } from "../fake-template"`;
export function View() {
  return <><div>hello</div><span>world</span></>;
}
"#;
        let (refs, _) = super::super::coverage_js_ts::extract_js_ts_module_refs_and_exports(
            "sample.tsx",
            content,
        );
        assert_eq!(
            refs.runtime_imports,
            vec![
                "./side-effect",
                "../time",
                "../cjs-mod",
                "../dyn-mod",
                "../actual-mod",
                "../jest-actual",
            ]
        );
        assert_eq!(refs.reexports, vec!["./reexported"]);
        assert_eq!(refs.mocked_modules, vec!["../mocked-vi", "../mocked-jest"]);
    }

    #[test]
    fn ts_multiline_es_import_pairs_with_sibling_tests_dir() {
        let tmp = TempDir::new().unwrap();
        let src_rel = "apps/desktop/src/scheduler/time.ts";
        let test_rel = "apps/desktop/src/scheduler/__tests__/localeDateTime.test.tsx";
        fs::create_dir_all(tmp.path().join("apps/desktop/src/scheduler/__tests__")).unwrap();
        fs::write(
            tmp.path().join(src_rel),
            "export function formatCalendarTime(iso: string) { return iso; }\n\
             export function parseCalendarDate(iso: string) { return new Date(iso); }\n",
        )
        .unwrap();
        fs::write(
            tmp.path().join(test_rel),
            "import {\n  formatCalendarTime,\n  parseCalendarDate,\n} from \"../time\";\n\
             test('formats', () => { expect(formatCalendarTime('2026-01-01')).toBeTruthy(); });\n",
        )
        .unwrap();

        let diff = mock_diff(vec![
            mock_file_change(src_rel, FileStatus::Modified, 8, 2),
            mock_file_change(test_rel, FileStatus::Modified, 12, 1),
        ]);
        let signal = compute_coverage_signal(&[diff], Some(tmp.path()), None);

        assert_eq!(signal.total_source_files, 1);
        assert_eq!(signal.covered_count, 1);
        assert!(signal.uncovered_files.is_empty());
        assert_eq!(
            signal.covered_files,
            vec![(
                src_rel.to_string(),
                test_rel.to_string(),
                CoverageMatchTier::Medium,
            )]
        );
        assert!(
            signal
                .limitations
                .iter()
                .any(|lim| lim.contains("does not assert full runtime coverage")),
            "expected explicit import limitation: {:?}",
            signal.limitations
        );
    }

    #[test]
    fn ts_sibling_tests_dir_upgrades_low_stem_match_for_logic_subdir() {
        let tmp = TempDir::new().unwrap();
        let src_rel = "apps/desktop/src/workspace/logic/itemsModel.ts";
        let incidental_test_rel = "apps/desktop/src/workspace/__tests__/workspacePanel.test.tsx";
        let stem_test_rel = "apps/desktop/src/workspace/__tests__/itemsModel.test.ts";

        fs::create_dir_all(tmp.path().join("apps/desktop/src/workspace/logic")).unwrap();
        fs::create_dir_all(tmp.path().join("apps/desktop/src/workspace/__tests__")).unwrap();
        fs::write(
            tmp.path().join(src_rel),
            "export function buildItemsModel() { return []; }\n",
        )
        .unwrap();
        fs::write(
            tmp.path().join(incidental_test_rel),
            "import { buildItemsModel } from \"../logic/itemsModel\";\n",
        )
        .unwrap();
        fs::write(
            tmp.path().join(stem_test_rel),
            "import { buildItemsModel } from \"../logic/itemsModel\";\n",
        )
        .unwrap();

        let diff = mock_diff(vec![
            mock_file_change(src_rel, FileStatus::Modified, 10, 3),
            mock_file_change(incidental_test_rel, FileStatus::Modified, 6, 1),
            mock_file_change(stem_test_rel, FileStatus::Modified, 14, 2),
        ]);
        let signal = compute_coverage_signal(&[diff], Some(tmp.path()), None);
        let delta = CoverageDelta::from_signal(&signal);
        let weak_match_count = delta
            .covered
            .iter()
            .filter(|pair| pair.tier == CoverageMatchTier::Low)
            .count();

        assert_eq!(signal.covered_count, 1);
        assert!(signal.uncovered_files.is_empty());
        assert_eq!(weak_match_count, 0);
        assert_eq!(
            signal.covered_files,
            vec![(
                src_rel.to_string(),
                stem_test_rel.to_string(),
                CoverageMatchTier::Medium,
            )]
        );
    }

    #[test]
    fn ts_negative_controls_reject_foreign_modules_and_veto_false_low_stem_match() {
        // Negative control 1: foreign `other-module/time.ts` vs `scheduler/__tests__/localeDateTime.test.tsx`
        // (both single-line and multiline `"../time"`).
        for import_snippet in [
            "import { formatDate } from \"../time\";\n",
            "import {\n  formatDate,\n  parseDate,\n} from \"../time\";\n",
        ] {
            let tmp = TempDir::new().unwrap();
            let foreign_src = "apps/desktop/src/other-module/time.ts";
            let test_rel = "apps/desktop/src/scheduler/__tests__/localeDateTime.test.tsx";
            fs::create_dir_all(tmp.path().join("apps/desktop/src/other-module")).unwrap();
            fs::create_dir_all(tmp.path().join("apps/desktop/src/scheduler/__tests__")).unwrap();
            fs::write(
                tmp.path().join(foreign_src),
                "export function formatDate() { return 'x'; }\n",
            )
            .unwrap();
            fs::write(tmp.path().join(test_rel), import_snippet).unwrap();

            let diff = mock_diff(vec![
                mock_file_change(foreign_src, FileStatus::Modified, 5, 1),
                mock_file_change(test_rel, FileStatus::Modified, 5, 1),
            ]);
            let signal = compute_coverage_signal(&[diff], Some(tmp.path()), None);
            assert_eq!(
                signal.covered_count, 0,
                "foreign module must not match for: {import_snippet}"
            );
            assert_eq!(signal.uncovered_files, vec![foreign_src]);
        }

        // A bare package specifier is never a sound link. Unresolved, it is at most
        // a weak hint; declared as a dependency, it is a real package and no hint.
        for (package_json, expected) in [
            (
                None,
                vec![(
                    "apps/desktop/src/other-module/time.ts".to_string(),
                    "apps/desktop/src/scheduler/__tests__/localeDateTime.test.tsx".to_string(),
                    CoverageMatchTier::Low,
                )],
            ),
            (
                Some("{ \"name\": \"desktop\", \"dependencies\": { \"time\": \"1.0.0\" } }\n"),
                vec![],
            ),
        ] {
            let mut files = vec![
                (
                    "apps/desktop/src/other-module/time.ts",
                    "export function formatDate() { return 'x'; }\n",
                ),
                (
                    "apps/desktop/src/scheduler/__tests__/localeDateTime.test.tsx",
                    "import { formatDate } from \"time\";\n",
                ),
            ];
            if let Some(package_json) = package_json {
                files.push(("apps/desktop/package.json", package_json));
            }
            let signal = js_ts_pairing_signal(
                &files,
                &[
                    "apps/desktop/src/other-module/time.ts",
                    "apps/desktop/src/scheduler/__tests__/localeDateTime.test.tsx",
                ],
            );
            assert_eq!(signal.covered_files, expected, "{package_json:?}");
        }

        // Negative control 2: foreign `other-module/logic/itemsModel.ts` vs
        // `workspace/__tests__/itemsModel.test.ts` importing `"../logic/itemsModel"`,
        // which exists: the test imports a same-named twin, so the `Low` stem guess
        // MUST be vetoed -> `MODIFIED_NO_TEST_CHANGE` (NOT `WEAK_TEST_MATCH`).
        let tmp = TempDir::new().unwrap();
        let foreign_src = "apps/desktop/src/other-module/logic/itemsModel.ts";
        let test_rel = "apps/desktop/src/workspace/__tests__/itemsModel.test.ts";
        fs::create_dir_all(tmp.path().join("apps/desktop/src/other-module/logic")).unwrap();
        fs::create_dir_all(tmp.path().join("apps/desktop/src/workspace/__tests__")).unwrap();
        fs::create_dir_all(tmp.path().join("apps/desktop/src/workspace/logic")).unwrap();
        fs::write(
            tmp.path()
                .join("apps/desktop/src/workspace/logic/itemsModel.ts"),
            "export function buildItemsModel() { return [1]; }\n",
        )
        .unwrap();
        fs::write(
            tmp.path().join(foreign_src),
            "export function buildItemsModel() { return []; }\n",
        )
        .unwrap();
        fs::write(
            tmp.path().join(test_rel),
            "import { buildItemsModel } from \"../logic/itemsModel\";\n",
        )
        .unwrap();

        let diff = mock_diff(vec![
            mock_file_change(foreign_src, FileStatus::Modified, 5, 1),
            mock_file_change(test_rel, FileStatus::Modified, 5, 1),
        ]);
        let signal = compute_coverage_signal(&[diff], Some(tmp.path()), None);
        assert_eq!(
            signal.covered_count, 0,
            "false Low stem match must be vetoed when test content proves another module is imported"
        );
        assert!(signal.covered_files.is_empty());
        assert_eq!(signal.uncovered_files, vec![foreign_src]);
    }

    #[test]
    fn ts_type_only_imports_comments_strings_and_queries_do_not_match() {
        let src_rel = "apps/desktop/src/scheduler/time.ts";
        let test_rel = "apps/desktop/src/scheduler/__tests__/localeDateTime.test.tsx";

        for non_runtime in [
            "import type { CalendarWindow } from \"../time\";\n",
            "import { type CalendarWindow, type TimeRange } from \"../time\";\n",
            "// import { formatCalendarTime } from \"../time\";\n",
            "/* import { formatCalendarTime } from \"../time\"; */\n",
            "const sample = 'import { formatCalendarTime } from \"../time\";';\n",
            "import rawText from \"../time?raw\";\n",
            "import assetUrl from \"../time?url\";\n",
        ] {
            let tmp = TempDir::new().unwrap();
            fs::create_dir_all(tmp.path().join("apps/desktop/src/scheduler/__tests__")).unwrap();
            fs::write(
                tmp.path().join(src_rel),
                "export interface CalendarWindow { start: string; }\n\
                 export function formatCalendarTime() { return ''; }\n",
            )
            .unwrap();
            fs::write(tmp.path().join(test_rel), non_runtime).unwrap();

            let diff = mock_diff(vec![
                mock_file_change(src_rel, FileStatus::Modified, 4, 1),
                mock_file_change(test_rel, FileStatus::Modified, 4, 1),
            ]);
            let signal = compute_coverage_signal(&[diff], Some(tmp.path()), None);
            assert_eq!(
                signal.covered_count, 0,
                "non-runtime import must not match: {non_runtime}"
            );
            assert_eq!(signal.uncovered_files, vec![src_rel]);
        }

        // Mixed `import { type Foo, runtimeFn }` DOES match at Medium.
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join("apps/desktop/src/scheduler/__tests__")).unwrap();
        fs::write(
            tmp.path().join(src_rel),
            "export interface CalendarWindow { start: string; }\n\
             export function formatCalendarTime() { return ''; }\n",
        )
        .unwrap();
        fs::write(
            tmp.path().join(test_rel),
            "import { type CalendarWindow, formatCalendarTime } from \"../time\";\n",
        )
        .unwrap();
        let diff = mock_diff(vec![
            mock_file_change(src_rel, FileStatus::Modified, 4, 1),
            mock_file_change(test_rel, FileStatus::Modified, 4, 1),
        ]);
        let signal = compute_coverage_signal(&[diff], Some(tmp.path()), None);
        assert_eq!(signal.covered_count, 1);
        assert_eq!(signal.covered_files[0].2, CoverageMatchTier::Medium);
    }

    #[test]
    fn ts_barrel_reexport_and_nodenext_js_extension_resolve_to_medium() {
        // 1. Barrel re-export: test imports `../scheduler` -> `index.ts` -> `./time`
        let tmp = TempDir::new().unwrap();
        let src_rel = "apps/desktop/src/scheduler/time.ts";
        let barrel_rel = "apps/desktop/src/scheduler/index.ts";
        let test_rel = "apps/desktop/src/calendar-ui/calendarConsumer.test.tsx";
        fs::create_dir_all(tmp.path().join("apps/desktop/src/scheduler")).unwrap();
        fs::create_dir_all(tmp.path().join("apps/desktop/src/calendar-ui")).unwrap();
        fs::write(
            tmp.path().join(src_rel),
            "export function formatCalendarTime() { return 'now'; }\n",
        )
        .unwrap();
        fs::write(
            tmp.path().join(barrel_rel),
            "export { formatCalendarTime } from \"./time\";\n",
        )
        .unwrap();
        fs::write(
            tmp.path().join(test_rel),
            "import { formatCalendarTime } from \"../scheduler\";\n",
        )
        .unwrap();

        let diff = mock_diff(vec![
            mock_file_change(src_rel, FileStatus::Modified, 5, 1),
            mock_file_change(test_rel, FileStatus::Modified, 5, 1),
        ]);
        let signal = compute_coverage_signal(&[diff], Some(tmp.path()), None);
        assert_eq!(signal.covered_count, 1);
        assert_eq!(
            signal.covered_files,
            vec![(
                src_rel.to_string(),
                test_rel.to_string(),
                CoverageMatchTier::Medium,
            )]
        );

        // Type-only barrel re-export must NOT match
        fs::write(
            tmp.path().join(barrel_rel),
            "export type { CalendarWindow } from \"./time\";\n",
        )
        .unwrap();
        let diff_type_barrel = mock_diff(vec![
            mock_file_change(src_rel, FileStatus::Modified, 5, 1),
            mock_file_change(test_rel, FileStatus::Modified, 5, 1),
        ]);
        let signal_type_barrel =
            compute_coverage_signal(&[diff_type_barrel], Some(tmp.path()), None);
        assert_eq!(signal_type_barrel.covered_count, 0);

        // 2. NodeNext `.js` -> `.ts`, `.mjs` -> `.mts`, `.cjs` -> `.cts`, `.jsx` -> `.tsx`
        for (src_file, import_spec) in [
            ("apps/desktop/src/scheduler/time.ts", "../time.js"),
            ("apps/desktop/src/scheduler/view.tsx", "../view.jsx"),
            ("apps/desktop/src/scheduler/esm.mts", "../esm.mjs"),
            ("apps/desktop/src/scheduler/cjs.cts", "../cjs.cjs"),
        ] {
            let tmp_nn = TempDir::new().unwrap();
            let nn_test = "apps/desktop/src/scheduler/__tests__/nodenext.test.ts";
            fs::create_dir_all(tmp_nn.path().join("apps/desktop/src/scheduler/__tests__")).unwrap();
            fs::write(tmp_nn.path().join(src_file), "export const ok = true;\n").unwrap();
            fs::write(
                tmp_nn.path().join(nn_test),
                format!("import {{ ok }} from \"{import_spec}\";\n"),
            )
            .unwrap();
            let diff_nn = mock_diff(vec![
                mock_file_change(src_file, FileStatus::Modified, 2, 1),
                mock_file_change(nn_test, FileStatus::Modified, 2, 1),
            ]);
            let signal_nn = compute_coverage_signal(&[diff_nn], Some(tmp_nn.path()), None);
            assert_eq!(
                signal_nn.covered_files,
                vec![(
                    src_file.to_string(),
                    nn_test.to_string(),
                    CoverageMatchTier::Medium,
                )],
                "NodeNext import {import_spec} should resolve to {src_file}"
            );
        }

        // 3. Alias import `@/scheduler/time` matches `scheduler/time.ts`, NOT `other-module/time.ts`
        let tmp_alias = TempDir::new().unwrap();
        let target_src = "apps/desktop/src/scheduler/time.ts";
        let foreign_src = "apps/desktop/src/other-module/time.ts";
        let alias_test = "apps/desktop/src/scheduler/__tests__/alias.test.ts";
        fs::create_dir_all(
            tmp_alias
                .path()
                .join("apps/desktop/src/scheduler/__tests__"),
        )
        .unwrap();
        fs::create_dir_all(tmp_alias.path().join("apps/desktop/src/other-module")).unwrap();
        fs::write(tmp_alias.path().join(target_src), "export const x = 1;\n").unwrap();
        fs::write(tmp_alias.path().join(foreign_src), "export const x = 2;\n").unwrap();
        fs::write(
            tmp_alias.path().join(alias_test),
            "import { x } from \"@/scheduler/time\";\n",
        )
        .unwrap();
        let diff_alias = mock_diff(vec![
            mock_file_change(target_src, FileStatus::Modified, 2, 1),
            mock_file_change(foreign_src, FileStatus::Modified, 2, 1),
            mock_file_change(alias_test, FileStatus::Modified, 2, 1),
        ]);
        let signal_alias = compute_coverage_signal(&[diff_alias], Some(tmp_alias.path()), None);
        assert_eq!(
            signal_alias.covered_files,
            vec![(
                target_src.to_string(),
                alias_test.to_string(),
                CoverageMatchTier::Medium,
            )]
        );
        assert_eq!(signal_alias.uncovered_files, vec![foreign_src]);
    }

    #[test]
    fn ts_strict_one_hop_indirect_links_ipc_and_blocks_mocked_and_foreign() {
        let tmp = TempDir::new().unwrap();
        let consent_ipc = "apps/desktop/src/consent/ipc.ts";
        let auth_ipc = "apps/desktop/src/auth/ipc.ts";
        let review_component = "apps/desktop/src/review/Review.tsx";
        let review_test = "apps/desktop/src/review/Review.flow.test.tsx";

        fs::create_dir_all(tmp.path().join("apps/desktop/src/consent")).unwrap();
        fs::create_dir_all(tmp.path().join("apps/desktop/src/auth")).unwrap();
        fs::create_dir_all(tmp.path().join("apps/desktop/src/review")).unwrap();

        fs::write(
            tmp.path().join(consent_ipc),
            "export async function submitConsent(caseId: string) { return caseId; }\n",
        )
        .unwrap();
        fs::write(
            tmp.path().join(auth_ipc),
            "export async function submitConsent(caseId: string) { return caseId; }\n",
        )
        .unwrap();
        fs::write(
            tmp.path().join(review_component),
            "import { submitConsent } from \"../consent/ipc\";\n\
             export function Review() { return submitConsent; }\n",
        )
        .unwrap();
        fs::write(
            tmp.path().join(review_test),
            "import { Review } from \"./Review\";\n\
             test('handles consent', () => {\n\
               const fnRef = submitConsent;\n\
               expect(Review).toBeDefined();\n\
               expect(fnRef).toBeDefined();\n\
             });\n",
        )
        .unwrap();

        let diff = mock_diff(vec![
            mock_file_change(consent_ipc, FileStatus::Modified, 5, 1),
            mock_file_change(auth_ipc, FileStatus::Modified, 5, 1),
            mock_file_change(review_test, FileStatus::Modified, 10, 2),
        ]);
        let signal = compute_coverage_signal(&[diff], Some(tmp.path()), None);

        assert_eq!(signal.covered_count, 1);
        assert_eq!(
            signal.covered_files,
            vec![(
                consent_ipc.to_string(),
                review_test.to_string(),
                CoverageMatchTier::Low,
            )]
        );
        assert_eq!(signal.uncovered_files, vec![auth_ipc]);
        assert!(
            signal
                .limitations
                .iter()
                .any(|lim| lim.contains("1-hop indirect")
                    && lim.contains("without claiming execution coverage")),
            "1-hop indirect match must include explicit limitation: {:?}",
            signal.limitations
        );

        // When `vi.mock("../consent/ipc", ...)` is present, 1-hop MUST NOT match `consent/ipc.ts`.
        fs::write(
            tmp.path().join(review_test),
            "import { vi } from \"vitest\";\n\
             vi.mock(\"../consent/ipc\", () => ({ submitConsent: vi.fn() }));\n\
             import { Review } from \"./Review\";\n\
             test('mocked', () => {\n\
               const fnRef = submitConsent;\n\
               expect(Review).toBeDefined();\n\
               expect(fnRef).toBeDefined();\n\
             });\n",
        )
        .unwrap();
        let diff_mocked = mock_diff(vec![
            mock_file_change(consent_ipc, FileStatus::Modified, 5, 1),
            mock_file_change(auth_ipc, FileStatus::Modified, 5, 1),
            mock_file_change(review_test, FileStatus::Modified, 10, 2),
        ]);
        let signal_mocked = compute_coverage_signal(&[diff_mocked], Some(tmp.path()), None);
        assert_eq!(
            signal_mocked.covered_count, 0,
            "vi.mock targeting src must suppress 1-hop indirect match"
        );
        assert_eq!(signal_mocked.uncovered_files, vec![auth_ipc, consent_ipc]);

        // When the exported identifier only appears in comments/strings, 1-hop MUST NOT match.
        fs::write(
            tmp.path().join(review_test),
            "import { Review } from \"./Review\";\n\
             // submitConsent\n\
             test('comment and string only', () => {\n\
               expect(\"submitConsent\").toBeTruthy();\n\
               expect(Review).toBeDefined();\n\
             });\n",
        )
        .unwrap();
        let diff_comment_only = mock_diff(vec![
            mock_file_change(consent_ipc, FileStatus::Modified, 5, 1),
            mock_file_change(review_test, FileStatus::Modified, 8, 1),
        ]);
        let signal_comment_only =
            compute_coverage_signal(&[diff_comment_only], Some(tmp.path()), None);
        assert_eq!(
            signal_comment_only.covered_count, 0,
            "comment/string-only identifier mentions must not satisfy 1-hop symbol check"
        );
        assert_eq!(signal_comment_only.uncovered_files, vec![consent_ipc]);
    }

    #[test]
    fn ts_coverage_delta_text_distinguishes_strong_weak_and_uncovered_tiers() {
        let tmp = TempDir::new().unwrap();
        let cal_time = "apps/desktop/src/scheduler/time.ts";
        let cal_test = "apps/desktop/src/scheduler/__tests__/localeDateTime.test.tsx";
        let consent_ipc = "apps/desktop/src/consent/ipc.ts";
        let review_comp = "apps/desktop/src/review/Review.tsx";
        let review_test = "apps/desktop/src/review/Review.flow.test.tsx";
        let foreign_time = "apps/desktop/src/other-module/time.ts";

        fs::create_dir_all(tmp.path().join("apps/desktop/src/scheduler/__tests__")).unwrap();
        fs::create_dir_all(tmp.path().join("apps/desktop/src/consent")).unwrap();
        fs::create_dir_all(tmp.path().join("apps/desktop/src/review")).unwrap();
        fs::create_dir_all(tmp.path().join("apps/desktop/src/other-module")).unwrap();

        fs::write(
            tmp.path().join(cal_time),
            "export function formatCalendarTime() { return ''; }\n",
        )
        .unwrap();
        fs::write(
            tmp.path().join(cal_test),
            "import {\n  formatCalendarTime,\n} from \"../time\";\n",
        )
        .unwrap();
        fs::write(
            tmp.path().join(consent_ipc),
            "export async function submitConsent() { return true; }\n",
        )
        .unwrap();
        fs::write(
            tmp.path().join(review_comp),
            "import { submitConsent } from \"../consent/ipc\";\n\
             export function Review() { return submitConsent; }\n",
        )
        .unwrap();
        fs::write(
            tmp.path().join(review_test),
            "import { Review } from \"./Review\";\n\
             test('indirect', () => { expect(Review).toBeDefined(); expect(submitConsent).toBeDefined(); });\n",
        )
        .unwrap();
        fs::write(
            tmp.path().join(foreign_time),
            "export function formatCalendarTime() { return 'other'; }\n",
        )
        .unwrap();

        let diff = mock_diff(vec![
            mock_file_change(cal_time, FileStatus::Modified, 4, 1),
            mock_file_change(cal_test, FileStatus::Modified, 6, 1),
            mock_file_change(consent_ipc, FileStatus::Modified, 4, 1),
            mock_file_change(review_test, FileStatus::Modified, 6, 1),
            mock_file_change(foreign_time, FileStatus::Modified, 4, 1),
        ]);
        let signal = compute_coverage_signal(&[diff], Some(tmp.path()), None);
        let out_dir = TempDir::new().unwrap();
        generate_coverage_delta(out_dir.path(), &signal).unwrap();
        let text = fs::read_to_string(out_dir.path().join("coverage-delta.txt")).unwrap();

        assert!(
            text.contains("MODIFIED_NO_TEST_CHANGE")
                && text.contains(&format!("  {foreign_time}\n")),
            "expected uncovered section with foreign_time:\n{text}"
        );
        assert!(
            text.contains("HAS_TEST_CHANGE")
                && text.contains(&format!("  {cal_time}  <->  {cal_test}\n")),
            "expected strong section with cal_time <-> cal_test:\n{text}"
        );
        assert!(
            text.contains("WEAK_TEST_MATCH")
                && text.contains(&format!("  {consent_ipc}  <->  {review_test}\n")),
            "expected weak section with consent_ipc <-> review_test:\n{text}"
        );
        assert!(
            text.contains("does not assert full runtime coverage")
                && text.contains("without claiming execution coverage"),
            "expected explicit coverage-scope caveats:\n{text}"
        );
        assert!(
            text.contains("Summary: 2/3 changed code files have matching test changes (66%)"),
            "expected 2/3 summary:\n{text}"
        );
    }

    #[test]
    fn ts_vitest_import_expression_mock_blocks_coverage_match() {
        let tmp = TempDir::new().unwrap();
        let src_rel = "apps/desktop/src/scheduler/time.ts";
        let test_rel = "apps/desktop/src/scheduler/__tests__/mockedConsumer.test.ts";
        fs::create_dir_all(tmp.path().join("apps/desktop/src/scheduler/__tests__")).unwrap();
        fs::write(
            tmp.path().join(src_rel),
            "export function formatCalendarTime() { return 'now'; }\n",
        )
        .unwrap();
        fs::write(
            tmp.path().join(test_rel),
            "import { vi } from \"vitest\";\n\
             vi.mock(import(\"../time\"), () => ({ formatCalendarTime: () => \"stub\" }));\n\
             test('uses mock', () => { expect(true).toBe(true); });\n",
        )
        .unwrap();

        let diff = mock_diff(vec![
            mock_file_change(src_rel, FileStatus::Modified, 4, 1),
            mock_file_change(test_rel, FileStatus::Modified, 6, 1),
        ]);
        let signal = compute_coverage_signal(&[diff], Some(tmp.path()), None);
        assert_eq!(
            signal.covered_count, 0,
            "vi.mock(import(...)) must block direct match: {:?}",
            signal.covered_files
        );
        assert_eq!(signal.uncovered_files, vec![src_rel]);
    }

    #[test]
    fn ts_directory_imports_match_changed_index_files_directly() {
        // 1. Direct matching for `index.ts` (via `find_test_by_import`, since `index.ts`
        //    itself is classified as a config-like barrel in `classify_review_file`).
        for (src_rel, test_rel, import_spec) in [
            (
                "apps/desktop/src/scheduler/index.ts",
                "apps/desktop/src/scheduler/__tests__/calendar.test.ts",
                "..",
            ),
            (
                "apps/desktop/src/scheduler/index.ts",
                "apps/desktop/src/scheduler/calendar.test.ts",
                ".",
            ),
            ("index.ts", "root.test.ts", "."),
            (
                "apps/desktop/src/scheduler/index.ts",
                "apps/desktop/src/calendar-ui/consumer.test.tsx",
                "../scheduler",
            ),
            (
                "apps/desktop/src/scheduler/index.ts",
                "apps/desktop/src/calendar-ui/consumer.test.tsx",
                "@/scheduler",
            ),
        ] {
            let src = mock_file_change(src_rel, FileStatus::Modified, 4, 1);
            let test = mock_file_change(test_rel, FileStatus::Modified, 4, 1);
            let contents = HashMap::from([(
                test_rel.to_string(),
                format!("import {{ bootstrapCalendar }} from \"{import_spec}\";\n"),
            )]);
            assert_eq!(
                find_test_by_import(&src, &[&test], &contents)
                    .map(|(fc, tier)| (fc.path.as_str(), tier)),
                Some((test_rel, CoverageMatchTier::Medium)),
                "directory import {import_spec} from {test_rel} should match {src_rel}"
            );
        }

        // 2. End-to-end `compute_coverage_signal` for code-classified `index.mts` entry points.
        for (src_rel, test_rel, import_spec) in [
            (
                "apps/desktop/src/scheduler/index.mts",
                "apps/desktop/src/scheduler/__tests__/calendar.test.ts",
                "..",
            ),
            (
                "apps/desktop/src/scheduler/index.mts",
                "apps/desktop/src/scheduler/calendar.test.ts",
                ".",
            ),
            ("index.mts", "root.test.ts", "."),
            (
                "apps/desktop/src/scheduler/index.mts",
                "apps/desktop/src/calendar-ui/consumer.test.tsx",
                "../scheduler",
            ),
            (
                "apps/desktop/src/scheduler/index.mts",
                "apps/desktop/src/calendar-ui/consumer.test.tsx",
                "@/scheduler",
            ),
        ] {
            let tmp = TempDir::new().unwrap();
            if let Some(parent) = Path::new(src_rel).parent()
                && !parent.as_os_str().is_empty()
            {
                fs::create_dir_all(tmp.path().join(parent)).unwrap();
            }
            if let Some(parent) = Path::new(test_rel).parent()
                && !parent.as_os_str().is_empty()
            {
                fs::create_dir_all(tmp.path().join(parent)).unwrap();
            }
            fs::write(
                tmp.path().join(src_rel),
                "export function bootstrapCalendar() { return true; }\n",
            )
            .unwrap();
            fs::write(
                tmp.path().join(test_rel),
                format!("import {{ bootstrapCalendar }} from \"{import_spec}\";\n"),
            )
            .unwrap();

            let diff = mock_diff(vec![
                mock_file_change(src_rel, FileStatus::Modified, 4, 1),
                mock_file_change(test_rel, FileStatus::Modified, 4, 1),
            ]);
            let signal = compute_coverage_signal(&[diff], Some(tmp.path()), None);
            assert_eq!(
                signal.covered_files,
                vec![(
                    src_rel.to_string(),
                    test_rel.to_string(),
                    CoverageMatchTier::Medium,
                )],
                "directory import {import_spec} from {test_rel} should match {src_rel}"
            );
        }
    }

    #[test]
    fn ts_one_hop_indirect_blocked_when_intermediate_harness_mocks_source() {
        let tmp = TempDir::new().unwrap();
        let consent_ipc = "apps/desktop/src/consent/ipc.ts";
        let test_harness = "apps/desktop/src/review/viewHarness.ts";
        let review_test = "apps/desktop/src/review/Review.flow.test.tsx";

        fs::create_dir_all(tmp.path().join("apps/desktop/src/consent")).unwrap();
        fs::create_dir_all(tmp.path().join("apps/desktop/src/review")).unwrap();

        fs::write(
            tmp.path().join(consent_ipc),
            "export async function submitConsent(caseId: string) { return caseId; }\n",
        )
        .unwrap();
        fs::write(
            tmp.path().join(test_harness),
            "import { vi } from \"vitest\";\n\
             import { submitConsent } from \"../consent/ipc\";\n\
             vi.mock(\"../consent/ipc\", () => ({ submitConsent: vi.fn() }));\n\
             export function renderReview() { return submitConsent; }\n",
        )
        .unwrap();
        fs::write(
            tmp.path().join(review_test),
            "import { renderReview } from \"./viewHarness\";\n\
             test('uses mocked harness', () => {\n\
               const fnRef = submitConsent;\n\
               expect(renderReview).toBeDefined();\n\
               expect(fnRef).toBeDefined();\n\
             });\n",
        )
        .unwrap();

        let diff = mock_diff(vec![
            mock_file_change(consent_ipc, FileStatus::Modified, 5, 1),
            mock_file_change(review_test, FileStatus::Modified, 10, 2),
        ]);
        let signal = compute_coverage_signal(&[diff], Some(tmp.path()), None);
        assert_eq!(
            signal.covered_count, 0,
            "intermediate harness mocking source must block 1-hop indirect match: {:?}",
            signal.covered_files
        );
        assert_eq!(signal.uncovered_files, vec![consent_ipc]);
    }

    #[test]
    fn ts_strategy3_e2e_playwright_test_is_preserved_while_cross_module_stem_is_vetoed() {
        let tmp = TempDir::new().unwrap();
        let cal_src = "apps/desktop/src/event_calendar/time.ts";
        let e2e_spec = "e2e/event_calendar_time.spec.ts";
        let foreign_tasks = "apps/desktop/src/other-module/logic/itemsModel.ts";
        let workspace_tasks_test = "apps/desktop/src/workspace/__tests__/itemsModel.test.ts";

        fs::create_dir_all(tmp.path().join("apps/desktop/src/event_calendar")).unwrap();
        fs::create_dir_all(tmp.path().join("e2e")).unwrap();
        fs::create_dir_all(tmp.path().join("apps/desktop/src/other-module/logic")).unwrap();
        fs::create_dir_all(tmp.path().join("apps/desktop/src/workspace/__tests__")).unwrap();
        fs::create_dir_all(tmp.path().join("apps/desktop/src/workspace/logic")).unwrap();
        fs::write(
            tmp.path()
                .join("apps/desktop/src/workspace/logic/itemsModel.ts"),
            "export function buildItemsModel() { return [1]; }\n",
        )
        .unwrap();

        fs::write(
            tmp.path().join(cal_src),
            "export function formatCalendarTime(iso: string) { return iso; }\n",
        )
        .unwrap();
        fs::write(
            tmp.path().join(e2e_spec),
            "import { test, expect } from \"@playwright/test\";\n\
             test('calendar time renders', async ({ page }) => {\n\
               await page.goto('/calendar');\n\
               await expect(page.getByText('Today')).toBeVisible();\n\
             });\n",
        )
        .unwrap();
        fs::write(
            tmp.path().join(foreign_tasks),
            "export function buildItemsModel() { return []; }\n",
        )
        .unwrap();
        fs::write(
            tmp.path().join(workspace_tasks_test),
            "import { buildItemsModel } from \"../logic/itemsModel\";\n\
             test('workspace tasks', () => { expect(buildItemsModel()).toEqual([]); });\n",
        )
        .unwrap();

        let diff = mock_diff(vec![
            mock_file_change(cal_src, FileStatus::Modified, 5, 1),
            mock_file_change(e2e_spec, FileStatus::Modified, 10, 1),
            mock_file_change(foreign_tasks, FileStatus::Modified, 5, 1),
            mock_file_change(workspace_tasks_test, FileStatus::Modified, 8, 1),
        ]);
        let signal = compute_coverage_signal(&[diff], Some(tmp.path()), None);

        assert_eq!(
            signal.covered_files,
            vec![(
                cal_src.to_string(),
                e2e_spec.to_string(),
                CoverageMatchTier::Low,
            )],
            "E2E Playwright spec with zero local imports must be preserved as Low (WEAK_TEST_MATCH)"
        );
        assert_eq!(
            signal.uncovered_files,
            vec![foreign_tasks],
            "cross-module Strategy 1 stem match must still be vetoed to MODIFIED_NO_TEST_CHANGE"
        );

        let out_dir = TempDir::new().unwrap();
        generate_coverage_delta(out_dir.path(), &signal).unwrap();
        let text = fs::read_to_string(out_dir.path().join("coverage-delta.txt")).unwrap();
        assert!(
            text.contains("WEAK_TEST_MATCH")
                && text.contains(&format!("  {cal_src}  <->  {e2e_spec}\n")),
            "expected E2E spec in WEAK_TEST_MATCH:\n{text}"
        );
        assert!(
            text.contains("MODIFIED_NO_TEST_CHANGE")
                && text.contains(&format!("  {foreign_tasks}\n")),
            "expected foreign_tasks in MODIFIED_NO_TEST_CHANGE:\n{text}"
        );
    }

    // ---------------------------------------------------------------------
    // JS/TS pairing regressions: an import specifier that cannot be resolved
    // is not evidence that the import is absent.
    // ---------------------------------------------------------------------

    fn js_ts_pairing_signal(files: &[(&str, &str)], changed: &[&str]) -> CoverageSignal {
        let tmp = TempDir::new().unwrap();
        for (path, content) in files {
            let full = tmp.path().join(path);
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(full, content).unwrap();
        }
        let diff = mock_diff(
            changed
                .iter()
                .map(|path| mock_file_change(path, FileStatus::Modified, 3, 1))
                .collect(),
        );
        compute_coverage_signal(&[diff], Some(tmp.path()), None)
    }

    fn js_ts_pair(
        src: &str,
        test: &str,
        tier: CoverageMatchTier,
    ) -> (String, String, CoverageMatchTier) {
        (src.to_string(), test.to_string(), tier)
    }

    #[test]
    fn ts_pairing_regression_unresolved_aliases_keep_or_establish_pairs() {
        let src_body = "export function formatTime(x: number) { return String(x); }\n";

        // Cross-module stem pairs whose test imports the source through a path
        // alias (`@utils/*`, SvelteKit `$lib/*`, Node `#lib/*` subpath imports).
        for (src, test, spec) in [
            (
                "src/utils/time.ts",
                "tests/unit/utils/time.test.ts",
                "@utils/time",
            ),
            (
                "src/lib/time.ts",
                "tests/unit/lib/time.test.ts",
                "$lib/time",
            ),
            (
                "src/lib/time.ts",
                "tests/unit/lib/time.test.ts",
                "#lib/time",
            ),
        ] {
            let test_body = format!(
                "import {{ formatTime }} from \"{spec}\";\ntest('t', () => {{ expect(formatTime(2)).toBe('2'); }});\n"
            );
            let signal = js_ts_pairing_signal(&[(src, src_body), (test, &test_body)], &[src, test]);
            assert_eq!(
                signal.covered_files,
                vec![js_ts_pair(src, test, CoverageMatchTier::Medium)],
                "alias {spec} must not veto the stem pair"
            );
        }

        // No filename pair: the alias import is the only evidence.
        for (src, test, spec) in [
            ("src/utils/time.ts", "tests/clock.test.ts", "@utils/time"),
            ("app/engine.ts", "tests/run.test.ts", "@/engine"),
            ("src/app/engine.ts", "tests/run.test.ts", "@app/engine"),
            ("src/core/engine.ts", "tests/run.test.ts", "@/core/engine"),
        ] {
            let test_body = format!(
                "import {{ formatTime }} from \"{spec}\";\ntest('t', () => {{ expect(formatTime(2)).toBe('2'); }});\n"
            );
            let signal = js_ts_pairing_signal(&[(src, src_body), (test, &test_body)], &[src, test]);
            assert_eq!(
                signal.covered_files,
                vec![js_ts_pair(src, test, CoverageMatchTier::Medium)],
                "alias {spec} from {test} should pair with {src}"
            );
        }

        // Negative control: an alias naming another module neither upgrades nor
        // vetoes the weak stem pair.
        let signal = js_ts_pairing_signal(
            &[
                ("src/utils/time.ts", src_body),
                (
                    "tests/unit/utils/time.test.ts",
                    "import { now } from \"@utils/clock\";\ntest('t', () => { expect(now()).toBe(1); });\n",
                ),
            ],
            &["src/utils/time.ts", "tests/unit/utils/time.test.ts"],
        );
        assert_eq!(
            signal.covered_files,
            vec![js_ts_pair(
                "src/utils/time.ts",
                "tests/unit/utils/time.test.ts",
                CoverageMatchTier::Low
            )]
        );

        // Alias roots are not guessed from directory names: any root inside the
        // test's package works (`client/`, `web/shared/`, `src/modules/...`).
        for (src, test, spec) in [
            ("client/time.ts", "client/__tests__/clock.test.ts", "@/time"),
            (
                "web/shared/time.ts",
                "web/tests/clock.test.ts",
                "@helpers/time",
            ),
            (
                "client/components/forms/Input.ts",
                "client/tests/form.test.ts",
                "@ui/forms/Input",
            ),
            (
                "src/modules/users/time.ts",
                "src/modules/orders/orders.spec.ts",
                "@/modules/users/time",
            ),
        ] {
            let test_body = format!(
                "import {{ formatTime }} from \"{spec}\";\ntest('t', () => {{ expect(formatTime(2)).toBe('2'); }});\n"
            );
            let signal = js_ts_pairing_signal(&[(src, src_body), (test, &test_body)], &[src, test]);
            assert_eq!(
                signal.covered_files,
                vec![js_ts_pair(src, test, CoverageMatchTier::Medium)],
                "alias {spec} from {test} should pair with {src}"
            );
        }

        // An alias is confirmed only inside the test's own package: the source
        // belongs to another named `package.json`, so the alias is blocked.
        // Without tsconfig paths it cannot be disproved, so it stays weak.
        let signal = js_ts_pairing_signal(
            &[
                ("tools/package.json", "{ \"name\": \"tools\" }\n"),
                ("tools/utils/time.ts", src_body),
                (
                    "tests/clock.test.ts",
                    "import { formatTime } from \"@utils/time\";\ntest('t', () => { expect(formatTime(2)).toBe('2'); });\n",
                ),
            ],
            &["tools/utils/time.ts", "tests/clock.test.ts"],
        );
        assert_eq!(
            signal.covered_files,
            vec![js_ts_pair(
                "tools/utils/time.ts",
                "tests/clock.test.ts",
                CoverageMatchTier::Low
            )]
        );

        // Documented heuristic, as before #121: a single-segment `@/time` from
        // `tests/` reaches a nested `src/features/clock/time.ts` because the
        // alias root is not read from tsconfig paths.
        let signal = js_ts_pairing_signal(
            &[
                ("src/features/clock/time.ts", src_body),
                (
                    "tests/clock.test.ts",
                    "import { formatTime } from \"@/time\";\ntest('t', () => { expect(formatTime(2)).toBe('2'); });\n",
                ),
            ],
            &["src/features/clock/time.ts", "tests/clock.test.ts"],
        );
        assert_eq!(
            signal.covered_files,
            vec![js_ts_pair(
                "src/features/clock/time.ts",
                "tests/clock.test.ts",
                CoverageMatchTier::Medium
            )]
        );
    }

    #[test]
    fn ts_pairing_regression_e2e_spec_with_same_stem_stays_weak() {
        let src = "src/auth/login.ts";
        let spec = "e2e/login.spec.ts";
        let src_body = "export function loginFn(x: number) { return x + 2; }\n";
        let signal = js_ts_pairing_signal(
            &[
                (src, src_body),
                (
                    spec,
                    "import { test, expect } from '@playwright/test';\n\
                     test('t', async ({ page }) => { await page.goto('/login'); await expect(page).toHaveURL(/login/); });\n",
                ),
            ],
            &[src, spec],
        );
        assert_eq!(
            signal.covered_files,
            vec![js_ts_pair(src, spec, CoverageMatchTier::Low)]
        );

        // Keyword-overlap E2E spec stays weak as well.
        let kw_src = "src/checkout/payment-form.tsx";
        let kw_spec = "e2e/checkout-payment-form-flow.spec.ts";
        let signal = js_ts_pairing_signal(
            &[
                (kw_src, "export const PaymentForm = () => null;\n"),
                (
                    kw_spec,
                    "import { test } from '@playwright/test';\ntest('t', async ({ page }) => { await page.goto('/checkout'); });\n",
                ),
            ],
            &[kw_src, kw_spec],
        );
        assert_eq!(
            signal.covered_files,
            vec![js_ts_pair(kw_src, kw_spec, CoverageMatchTier::Low)]
        );

        // Negative control: the spec imports another local module with the same stem.
        let signal = js_ts_pairing_signal(
            &[
                (src, src_body),
                ("src/session/login.ts", "export const sessionLogin = 1;\n"),
                (
                    spec,
                    "import { sessionLogin } from '../src/session/login';\ntest('t', () => { expect(sessionLogin).toBe(1); });\n",
                ),
            ],
            &[src, spec],
        );
        assert!(
            signal.covered_files.is_empty(),
            "{:?}",
            signal.covered_files
        );
        assert_eq!(signal.uncovered_files, vec![src]);
    }

    #[test]
    fn ts_pairing_regression_partial_mocks_load_the_original_module() {
        let src = "src/feature/logic/time.ts";
        let test = "src/feature/__tests__/time.test.ts";
        let src_body = "export const now = () => 2;\nexport function formatTime(x: number) { return String(x + 2); }\n";
        let import_line = "import { vi, test, expect } from \"vitest\";\nimport { formatTime } from \"../logic/time\";\n";
        let call_line = "test('t', () => { expect(formatTime(2)).toBeDefined(); });\n";

        for mock in [
            "vi.mock(\"../logic/time\", async (importOriginal) => ({ ...(await importOriginal()), now: vi.fn() }));\n",
            "vi.mock(\"../logic/time\", async (orig) => { const mod = await orig<typeof import(\"../logic/time\")>(); return { ...mod, now: vi.fn() }; });\n",
            "vi.mock(\"../logic/time\", async function (loadOriginal) { return { ...(await loadOriginal()), now: vi.fn() }; });\n",
            "vi.mock(import(\"../logic/time\"), async (importOriginal) => ({ ...(await importOriginal()), now: vi.fn() }));\n",
            "vi.mock(\"../logic/time\", async () => ({ ...(await vi.importActual(\"../logic/time\")), now: vi.fn() }));\n",
        ] {
            let body = format!("{import_line}{mock}{call_line}");
            let signal = js_ts_pairing_signal(&[(src, src_body), (test, &body)], &[src, test]);
            assert_eq!(
                signal.covered_files,
                vec![js_ts_pair(src, test, CoverageMatchTier::Medium)],
                "partial mock must count as a real import: {mock}"
            );
        }

        // `{ spy: true }` keeps the original implementation.
        for mock in [
            "vi.mock(\"../logic/time\", { spy: true });\n",
            "vi.mock(import(\"../logic/time\"), { spy: true });\n",
        ] {
            let body = format!("{import_line}{mock}{call_line}");
            let signal = js_ts_pairing_signal(&[(src, src_body), (test, &body)], &[src, test]);
            assert_eq!(
                signal.covered_files,
                vec![js_ts_pair(src, test, CoverageMatchTier::Medium)],
                "spy mock must count as a real import: {mock}"
            );
        }
        let spy_test = "src/feature/__tests__/clock.test.ts";
        let spy_body = format!(
            "{import_line}vi.mock(import(\"../logic/time\"), {{ spy: true }});\n{call_line}"
        );
        let signal =
            js_ts_pairing_signal(&[(src, src_body), (spy_test, &spy_body)], &[src, spy_test]);
        assert_eq!(
            signal.covered_files,
            vec![js_ts_pair(src, spy_test, CoverageMatchTier::Medium)]
        );

        // Factories that never call the original replace the module, including a
        // parameter that is only shadowed or merely touched.
        for mock in [
            "vi.mock(\"../logic/time\", (importOriginal) => ({ formatTime: (importOriginal: number) => String(importOriginal), now: vi.fn() }));\n",
            "vi.mock(\"../logic/time\", (importOriginal) => { expect(importOriginal).toBeTypeOf(\"function\"); return { formatTime: vi.fn(), now: vi.fn() }; });\n",
            "vi.mock(\"../logic/time\", async (importOriginal) => ({ now: vi.fn() }));\n",
            "vi.mock(\"../logic/time\", () => ({ formatTime: vi.fn() }));\n",
            "vi.mock(\"../logic/time\");\n",
        ] {
            let body = format!("{import_line}{mock}{call_line}");
            let signal = js_ts_pairing_signal(&[(src, src_body), (test, &body)], &[src, test]);
            assert!(
                signal.covered_files.is_empty(),
                "full mock must not count: {mock} -> {:?}",
                signal.covered_files
            );
            assert_eq!(signal.uncovered_files, vec![src]);
        }

        // Mocking a barrel does not mock a module the test imports by its own path.
        let body = format!(
            "{import_line}vi.mock(\"../logic\", () => ({{ unrelated: vi.fn() }}));\n{call_line}"
        );
        let signal = js_ts_pairing_signal(
            &[
                (src, src_body),
                ("src/feature/logic/index.ts", "export * from \"./time\";\n"),
                (test, &body),
            ],
            &[src, test],
        );
        assert_eq!(
            signal.covered_files,
            vec![js_ts_pair(src, test, CoverageMatchTier::Medium)]
        );

        let (refs, _) = super::super::coverage_js_ts::extract_js_ts_module_refs_and_exports(
            "sample.test.ts",
            "vi.mock(\"./a\", async (original) => original());\n\
             vi.mock(\"./b\", async (original) => ({ x: 1 }));\n\
             jest.mock(\"./c\", () => ({ ...jest.requireActual(\"./c\") }));\n",
        );
        assert_eq!(refs.mocked_modules, vec!["./a", "./b", "./c"]);
        assert_eq!(refs.actual_imports, vec!["./a", "./c"]);
    }

    #[test]
    fn ts_pairing_regression_mocks_and_fixtures_are_not_import_evidence() {
        // A changed `__mocks__/` file that `requireActual`s the source keeps the
        // weak filename pair and is never upgraded.
        let signal = js_ts_pairing_signal(
            &[
                ("src/time.ts", "export const now = () => 2;\n"),
                (
                    "src/__mocks__/time.ts",
                    "const actual = jest.requireActual(\"../time\");\nmodule.exports = { ...actual, now: () => 2 };\n",
                ),
            ],
            &["src/time.ts", "src/__mocks__/time.ts"],
        );
        assert_eq!(
            signal.covered_files,
            vec![js_ts_pair(
                "src/time.ts",
                "src/__mocks__/time.ts",
                CoverageMatchTier::Low
            )]
        );

        // A fixture importing the source does not cover it.
        let signal = js_ts_pairing_signal(
            &[
                ("src/clock.ts", "export const clockValue = 2;\n"),
                (
                    "src/__fixtures__/clockData.ts",
                    "import { clockValue } from \"../clock\";\nexport const clockFixture = { clockValue };\n",
                ),
            ],
            &["src/clock.ts", "src/__fixtures__/clockData.ts"],
        );
        assert!(
            signal.covered_files.is_empty(),
            "{:?}",
            signal.covered_files
        );
        assert_eq!(signal.uncovered_files, vec!["src/clock.ts"]);

        // Positive control: a real test importing the same source still pairs.
        let signal = js_ts_pairing_signal(
            &[
                ("src/clock.ts", "export const clockValue = 2;\n"),
                (
                    "tests/clockUsage.test.ts",
                    "import { clockValue } from \"../src/clock\";\ntest('t', () => { expect(clockValue).toBe(2); });\n",
                ),
            ],
            &["src/clock.ts", "tests/clockUsage.test.ts"],
        );
        assert_eq!(
            signal.covered_files,
            vec![js_ts_pair(
                "src/clock.ts",
                "tests/clockUsage.test.ts",
                CoverageMatchTier::Medium
            )]
        );
    }

    #[test]
    fn ts_pairing_regression_alias_from_another_app_does_not_upgrade() {
        let admin_src = "apps/admin/src/components/Button.tsx";
        let web_src = "apps/web/src/components/Button.tsx";
        let web_test = "apps/web/src/components/__tests__/Button.test.tsx";
        let test_body = "import { Button } from \"@/components/Button\";\ntest('t', () => { expect(Button).toBeDefined(); });\n";

        let signal = js_ts_pairing_signal(
            &[
                (
                    admin_src,
                    "export const Button = () => <button>2</button>;\n",
                ),
                (web_src, "export const Button = () => <button>1</button>;\n"),
                (web_test, test_body),
            ],
            &[admin_src, web_test],
        );
        assert_eq!(
            signal.covered_files,
            vec![js_ts_pair(admin_src, web_test, CoverageMatchTier::Low)],
            "a test in apps/web must not cover apps/admin through its own `@/` alias"
        );

        // Same application, test not named after the source: the alias pairs.
        let flow_test = "apps/web/src/components/__tests__/buttonFlow.test.tsx";
        let signal = js_ts_pairing_signal(
            &[
                (web_src, "export const Button = () => <button>1</button>;\n"),
                (flow_test, test_body),
            ],
            &[web_src, flow_test],
        );
        assert_eq!(
            signal.covered_files,
            vec![js_ts_pair(web_src, flow_test, CoverageMatchTier::Medium)]
        );
    }

    #[test]
    fn ts_pairing_regression_package_mock_does_not_mock_same_named_local_module() {
        let src = "src/services/api/core.ts";
        let test = "src/services/__tests__/core.test.ts";
        let src_body = "export async function invoke(c: string) { return c + '2'; }\n";

        // The test imports the local module and mocks the package of the same tail.
        let signal = js_ts_pairing_signal(
            &[
                (src, src_body),
                (
                    test,
                    "import { vi } from \"vitest\";\nimport { invoke } from \"../api/core\";\n\
                     vi.mock(\"@tauri-apps/api/core\");\ntest('t', async () => { expect(await invoke('a')).toBe('a2'); });\n",
                ),
            ],
            &[src, test],
        );
        assert_eq!(
            signal.covered_files,
            vec![js_ts_pair(src, test, CoverageMatchTier::Medium)]
        );

        // Only the package is imported and mocked: the weak pair is kept.
        let signal = js_ts_pairing_signal(
            &[
                (src, src_body),
                (
                    test,
                    "import { vi } from \"vitest\";\nimport { invoke } from \"@tauri-apps/api/core\";\n\
                     vi.mock(\"@tauri-apps/api/core\", () => ({ invoke: vi.fn() }));\ntest('t', () => { expect(invoke).toBeDefined(); });\n",
                ),
            ],
            &[src, test],
        );
        assert_eq!(
            signal.covered_files,
            vec![js_ts_pair(src, test, CoverageMatchTier::Low)]
        );

        // Negative control: a relative mock of the local module does replace it.
        let signal = js_ts_pairing_signal(
            &[
                (src, src_body),
                (
                    test,
                    "import { vi } from \"vitest\";\nimport { invoke } from \"../api/core\";\n\
                     vi.mock(\"../api/core\");\ntest('t', () => { expect(invoke).toBeDefined(); });\n",
                ),
            ],
            &[src, test],
        );
        assert!(
            signal.covered_files.is_empty(),
            "{:?}",
            signal.covered_files
        );
        assert_eq!(signal.uncovered_files, vec![src]);

        // Without package evidence, `@tauri-apps/api/core` is indistinguishable
        // from an `@name/*` path alias ending in `api/core` (heuristic, as
        // before #121). Once the package.json declares `@tauri-apps/api` as a
        // dependency, it is a real package: no link and no hint.
        let bridge_test = "tests/bridge.test.ts";
        let bridge_body = "import { invoke } from \"@tauri-apps/api/core\";\ntest('t', () => { expect(typeof invoke).toBe('function'); });\n";
        let signal = js_ts_pairing_signal(
            &[(src, src_body), (bridge_test, bridge_body)],
            &[src, bridge_test],
        );
        assert_eq!(
            signal.covered_files,
            vec![js_ts_pair(src, bridge_test, CoverageMatchTier::Medium)]
        );
        let signal = js_ts_pairing_signal(
            &[
                (
                    "package.json",
                    "{ \"name\": \"desktop-app\", \"dependencies\": { \"@tauri-apps/api\": \"2.0.0\" } }\n",
                ),
                (src, src_body),
                (bridge_test, bridge_body),
            ],
            &[src, bridge_test],
        );
        assert!(
            signal.covered_files.is_empty(),
            "{:?}",
            signal.covered_files
        );
        assert_eq!(signal.uncovered_files, vec![src]);
    }

    #[test]
    fn ts_pairing_regression_reads_test_and_barrel_content_from_reviewed_commit() {
        let (tmp, repo, base_id, target_id) = make_test_repo(&[
            (
                "src/utils/time.ts",
                "export function formatTime(x: number) { return String(x); }\n",
                "export function formatTime(x: number) { return String(x + 1); }\n",
            ),
            (
                "tests/clock.test.ts",
                "test('t', () => {});\n",
                "import { formatTime } from \"@utils/time\";\ntest('t', () => { expect(formatTime(1)).toBe('2'); });\n",
            ),
            (
                "src/lib/calc.ts",
                "export const calc = 1;\n",
                "export const calc = 2;\n",
            ),
            (
                "src/lib/index.ts",
                "export * from \"./calc\";\n",
                "export * from \"./calc\";\n",
            ),
            (
                "tests/barrel-user.test.ts",
                "test('t', () => {});\n",
                "import { calc } from \"../src/lib\";\ntest('t', () => { expect(calc).toBe(2); });\n",
            ),
            (
                "src/beta/util.ts",
                "export const util = 1;\n",
                "export const util = 2;\n",
            ),
            (
                "src/alpha/util.ts",
                "export const util = 1;\n",
                "export const util = 1;\n",
            ),
            (
                "src/alpha/__tests__/util.test.ts",
                "test('t', () => {});\n",
                "import { util } from \"../util\";\ntest('t', () => { expect(util).toBe(1); });\n",
            ),
        ]);
        // The working tree diverges from the reviewed commit; pairing must
        // follow the commit, not these files.
        fs::write(
            tmp.path().join("tests/clock.test.ts"),
            "test('t', () => {});\n",
        )
        .unwrap();
        fs::write(
            tmp.path().join("src/lib/index.ts"),
            "export const other = 1;\n",
        )
        .unwrap();
        fs::write(
            tmp.path().join("src/alpha/__tests__/util.test.ts"),
            "import { util } from \"../../beta/util\";\n",
        )
        .unwrap();

        let diff = make_diff_with_ids(
            base_id,
            target_id,
            [
                "src/utils/time.ts",
                "tests/clock.test.ts",
                "src/lib/calc.ts",
                "tests/barrel-user.test.ts",
                "src/beta/util.ts",
                "src/alpha/__tests__/util.test.ts",
            ]
            .iter()
            .map(|path| mock_file_change(path, FileStatus::Modified, 1, 1))
            .collect(),
        );
        let signal = compute_coverage_signal(&[diff], None, Some(&repo));

        assert!(
            signal.covered_files.contains(&js_ts_pair(
                "src/utils/time.ts",
                "tests/clock.test.ts",
                CoverageMatchTier::Medium
            )),
            "{:?}",
            signal.covered_files
        );
        assert!(
            signal.covered_files.contains(&js_ts_pair(
                "src/lib/calc.ts",
                "tests/barrel-user.test.ts",
                CoverageMatchTier::Medium
            )),
            "{:?}",
            signal.covered_files
        );
        assert_eq!(signal.uncovered_files, vec!["src/beta/util.ts"]);
        assert_eq!(signal.covered_count, 2);
    }

    #[test]
    fn ts_pairing_regression_package_imports_resolve_by_real_package_name() {
        let src_body = "export function formatTime(x: number) { return String(x); }\n";
        let pkg = |name: &str| format!("{{ \"name\": \"{name}\", \"version\": \"0.0.0\" }}\n");

        // The package name, not the directory name, identifies the package.
        for (package_dir, package_name, src, spec) in [
            (
                "frontend/ui",
                "@acme/ui",
                "frontend/ui/button.ts",
                "@acme/ui/button",
            ),
            (
                "services/x",
                "@acme/x",
                "services/x/src/handler.ts",
                "@acme/x/handler",
            ),
            (
                "packages/common",
                "@acme/utils",
                "packages/common/src/time.ts",
                "@acme/utils/time",
            ),
            (
                "libs/dates",
                "dates-kit",
                "libs/dates/src/time.ts",
                "dates-kit/time",
            ),
        ] {
            let test = "apps/web/tests/usage.test.ts";
            let package_json_path = format!("{package_dir}/package.json");
            let package_json = pkg(package_name);
            let test_body = format!(
                "import {{ formatTime }} from \"{spec}\";\ntest('t', () => {{ expect(formatTime(2)).toBe('2'); }});\n"
            );
            let signal = js_ts_pairing_signal(
                &[
                    (package_json_path.as_str(), package_json.as_str()),
                    (src, src_body),
                    (test, &test_body),
                ],
                &[src, test],
            );
            assert_eq!(
                signal.covered_files,
                vec![js_ts_pair(src, test, CoverageMatchTier::Medium)],
                "{spec} should resolve through package.json name {package_name}"
            );
        }

        // A bare package import pairs with the package entry and, through the
        // entry barrel, with the module it re-exports.
        let signal = js_ts_pairing_signal(
            &[
                (
                    "packages/calendar/package.json",
                    pkg("@repo/calendar").as_str(),
                ),
                (
                    "packages/calendar/src/index.ts",
                    "export * from \"./calendar\";\n",
                ),
                ("packages/calendar/src/calendar.ts", src_body),
                (
                    "apps/web/src/__tests__/schedule.test.ts",
                    "import { formatTime } from \"@repo/calendar\";\ntest('t', () => { expect(formatTime(2)).toBe('2'); });\n",
                ),
            ],
            &[
                "packages/calendar/src/calendar.ts",
                "apps/web/src/__tests__/schedule.test.ts",
            ],
        );
        assert_eq!(
            signal.covered_files,
            vec![js_ts_pair(
                "packages/calendar/src/calendar.ts",
                "apps/web/src/__tests__/schedule.test.ts",
                CoverageMatchTier::Medium
            )]
        );

        // Negative controls: a package.json naming another package blocks the
        // sound link but cannot disprove an alias reading, so the result is
        // weak; without any package.json the import is a weak hint as well.
        let test = "tests/widget.test.ts";
        let test_body = "import { formatTime } from \"@acme/ui/button\";\ntest('t', () => { expect(formatTime(2)).toBe('2'); });\n";
        let signal = js_ts_pairing_signal(
            &[
                ("frontend/ui/package.json", pkg("@acme/other").as_str()),
                ("frontend/ui/button.ts", src_body),
                (test, test_body),
            ],
            &["frontend/ui/button.ts", test],
        );
        assert_eq!(
            signal.covered_files,
            vec![js_ts_pair(
                "frontend/ui/button.ts",
                test,
                CoverageMatchTier::Low
            )]
        );

        let handler = "services/x/src/handler.ts";
        let signal = js_ts_pairing_signal(
            &[
                (handler, src_body),
                (
                    test,
                    "import { formatTime } from \"@acme/x/handler\";\ntest('t', () => { expect(formatTime(2)).toBe('2'); });\n",
                ),
            ],
            &[handler, test],
        );
        assert_eq!(
            signal.covered_files,
            vec![js_ts_pair(handler, test, CoverageMatchTier::Low)]
        );
    }

    #[test]
    fn ts_pairing_regression_only_twins_and_relative_full_mocks_veto_weak_pairs() {
        let button = "src/components/Button.tsx";
        let button_test = "test/Button.test.tsx";
        let button_body = "export function Button() { return <div>1</div>; }\n";

        // Assets, helpers, page objects, fixtures and packages never veto.
        for (extra, test_body) in [
            (
                vec![
                    ("test/fixtures/button.json", "{}\n"),
                    ("test/setup.css", "body{}\n"),
                ],
                "import { Button } from \"@acme/ui\";\nimport data from \"./fixtures/button.json\";\nimport \"./setup.css\";\ntest('t', () => { expect(data).toBeDefined(); });\n",
            ),
            (
                vec![("test/utils/render.ts", "export const render = () => 1;\n")],
                "import { Button } from \"@acme/ui\";\nimport { render } from \"./utils/render\";\ntest('t', () => { expect(render()).toBe(1); });\n",
            ),
            (
                vec![("test/Button.module.css", ".a{}\n")],
                "import styles from \"./Button.module.css\";\ntest('t', () => { expect(styles).toBeDefined(); });\n",
            ),
        ] {
            let mut files = vec![(button, button_body), (button_test, test_body)];
            files.extend(extra);
            let signal = js_ts_pairing_signal(&files, &[button, button_test]);
            assert_eq!(
                signal.covered_files,
                vec![js_ts_pair(button, button_test, CoverageMatchTier::Low)],
                "{test_body}"
            );
        }

        // A Playwright page object is not a twin of the page component.
        let signal = js_ts_pairing_signal(
            &[
                (
                    "src/pages/login.tsx",
                    "export function Login() { return <div/>; }\n",
                ),
                (
                    "e2e/pages/login.page.ts",
                    "export class LoginPage { constructor(public page: unknown) {} }\n",
                ),
                (
                    "e2e/login.spec.ts",
                    "import { test } from \"@playwright/test\";\nimport { LoginPage } from \"./pages/login.page\";\ntest('t', async ({ page }) => { new LoginPage(page); });\n",
                ),
            ],
            &["src/pages/login.tsx", "e2e/login.spec.ts"],
        );
        assert_eq!(
            signal.covered_files,
            vec![js_ts_pair(
                "src/pages/login.tsx",
                "e2e/login.spec.ts",
                CoverageMatchTier::Low
            )]
        );

        // A non-JS relative import is not a module of the source's name.
        let signal = js_ts_pairing_signal(
            &[
                ("src/widgets/counter.ts", "export const counter = 1;\n"),
                ("src/widgets/counter.vue", "<template><div/></template>\n"),
                (
                    "tests/counter.test.ts",
                    "import CounterView from \"../src/widgets/counter.vue\";\ntest('t', () => { expect(CounterView).toBeDefined(); });\n",
                ),
            ],
            &["src/widgets/counter.ts", "tests/counter.test.ts"],
        );
        assert_eq!(
            signal.covered_files,
            vec![js_ts_pair(
                "src/widgets/counter.ts",
                "tests/counter.test.ts",
                CoverageMatchTier::Low
            )]
        );

        // Positive controls: a same-named twin, directly or through a barrel, vetoes.
        for (extra, import_line) in [
            (
                vec![(
                    "src/legacy/Button.tsx",
                    "export function Button() { return null; }\n",
                )],
                "import { Button } from \"../src/legacy/Button\";\n",
            ),
            (
                vec![
                    (
                        "src/legacy/Button.tsx",
                        "export function Button() { return null; }\n",
                    ),
                    ("src/legacy/index.ts", "export * from \"./Button\";\n"),
                ],
                "import { Button } from \"../src/legacy\";\n",
            ),
        ] {
            let test_body =
                format!("{import_line}test('t', () => {{ expect(Button).toBeDefined(); }});\n");
            let mut files = vec![(button, button_body), (button_test, test_body.as_str())];
            files.extend(extra);
            let signal = js_ts_pairing_signal(&files, &[button, button_test]);
            assert!(
                signal.covered_files.is_empty(),
                "{import_line} -> {:?}",
                signal.covered_files
            );
            assert_eq!(signal.uncovered_files, vec![button]);
        }
    }

    #[test]
    fn ts_pairing_regression_aliases_stay_inside_their_own_package() {
        let time_body = "export function formatTime(x: number) { return String(x); }\n";
        let admin = "apps/admin/src/lib/time.ts";
        let web = "apps/web/src/lib/time.ts";
        let test = "apps/web/src/__tests__/clock.test.ts";
        let test_body = "import { formatTime } from \"@/lib/time\";\ntest('t', () => { expect(formatTime(2)).toBe('2'); });\n";

        for with_package_json in [true, false] {
            let mut files = vec![(admin, time_body), (web, time_body), (test, test_body)];
            if with_package_json {
                files.push(("apps/admin/package.json", "{ \"name\": \"admin\" }\n"));
                files.push(("apps/web/package.json", "{ \"name\": \"web\" }\n"));
            }
            let signal = js_ts_pairing_signal(&files, &[admin, web, test]);
            assert!(
                signal
                    .covered_files
                    .contains(&js_ts_pair(web, test, CoverageMatchTier::Medium)),
                "package.json present: {with_package_json}: {:?}",
                signal.covered_files
            );
            // The other app's file is blocked (package boundary or the
            // same-path file in the test's own app), never disproved.
            assert!(
                signal
                    .covered_files
                    .contains(&js_ts_pair(admin, test, CoverageMatchTier::Low)),
                "package.json present: {with_package_json}: {:?}",
                signal.covered_files
            );
            assert!(signal.uncovered_files.is_empty());
        }

        // Separate packages without a same-named file in the test's app: the
        // package boundary blocks the alias, leaving a weak match.
        let shared = "packages/shared/src/lib/time.ts";
        let signal = js_ts_pairing_signal(
            &[
                (
                    "packages/shared/package.json",
                    "{ \"name\": \"@acme/shared\" }\n",
                ),
                ("apps/web/package.json", "{ \"name\": \"web\" }\n"),
                (shared, time_body),
                (test, test_body),
            ],
            &[shared, test],
        );
        assert_eq!(
            signal.covered_files,
            vec![js_ts_pair(shared, test, CoverageMatchTier::Low)]
        );
    }

    #[test]
    fn ts_pairing_regression_reads_package_json_from_reviewed_commit() {
        let (tmp, repo, base_id, target_id) = make_test_repo(&[
            (
                "packages/common/package.json",
                "{ \"name\": \"@acme/utils\" }\n",
                "{ \"name\": \"@acme/utils\" }\n",
            ),
            (
                "packages/common/src/time.ts",
                "export function formatTime(x: number) { return String(x); }\n",
                "export function formatTime(x: number) { return String(x + 1); }\n",
            ),
            (
                "apps/web/tests/clock.test.ts",
                "test('t', () => {});\n",
                "import { formatTime } from \"@acme/utils/time\";\ntest('t', () => { expect(formatTime(1)).toBe('2'); });\n",
            ),
        ]);
        // The working tree renames the package; the reviewed commit decides.
        fs::write(
            tmp.path().join("packages/common/package.json"),
            "{ \"name\": \"@acme/renamed\" }\n",
        )
        .unwrap();
        let diff = make_diff_with_ids(
            base_id,
            target_id,
            [
                "packages/common/src/time.ts",
                "apps/web/tests/clock.test.ts",
            ]
            .iter()
            .map(|path| mock_file_change(path, FileStatus::Modified, 1, 1))
            .collect(),
        );
        let signal = compute_coverage_signal(&[diff], None, Some(&repo));
        assert_eq!(
            signal.covered_files,
            vec![js_ts_pair(
                "packages/common/src/time.ts",
                "apps/web/tests/clock.test.ts",
                CoverageMatchTier::Medium
            )]
        );
    }

    #[test]
    fn ts_pairing_regression_only_named_manifests_are_package_boundaries() {
        let src = "src/utils/time.ts";
        let test = "tests/clock.test.ts";
        let src_body = "export function formatTime(x: number) { return String(x); }\n";
        let test_body = "import { formatTime } from \"@/utils/time\";\ntest('t', () => { expect(formatTime(2)).toBe('2'); });\n";
        let root = ("package.json", "{ \"name\": \"app\" }\n");

        // Nameless or malformed nested manifests are not boundaries.
        for nested in [
            ("src/package.json", "{ \"type\": \"module\" }\n"),
            ("tests/package.json", "{ \"type\": \"commonjs\" }\n"),
            ("src/package.json", "{ not json\n"),
            ("src/package.json", "{ \"name\": \"\" }\n"),
        ] {
            let signal = js_ts_pairing_signal(
                &[root, nested, (src, src_body), (test, test_body)],
                &[src, test],
            );
            assert_eq!(
                signal.covered_files,
                vec![js_ts_pair(src, test, CoverageMatchTier::Medium)],
                "{nested:?}"
            );
        }

        // Negative control: a named manifest for the tests is a boundary; the
        // alias is blocked, not disproved, so the pair is weak.
        let signal = js_ts_pairing_signal(
            &[
                root,
                ("tests/package.json", "{ \"name\": \"app-tests\" }\n"),
                (src, src_body),
                (test, test_body),
            ],
            &[src, test],
        );
        assert_eq!(
            signal.covered_files,
            vec![js_ts_pair(src, test, CoverageMatchTier::Low)]
        );

        // Dependencies of a nameless manifest still prove a package external.
        let router = "src/router.ts";
        let nav = "tests/nav.test.ts";
        let nav_body = "import { useRouter } from \"next/router\";\ntest('t', () => { expect(useRouter).toBeDefined(); });\n";
        let signal = js_ts_pairing_signal(
            &[
                (
                    "package.json",
                    "{ \"private\": true, \"dependencies\": { \"next\": \"14.0.0\" } }\n",
                ),
                (router, src_body),
                (nav, nav_body),
            ],
            &[router, nav],
        );
        assert!(
            signal.covered_files.is_empty(),
            "{:?}",
            signal.covered_files
        );
        assert_eq!(signal.uncovered_files, vec![router]);
        // Negative control: undeclared, the same import is only a weak hint.
        let signal = js_ts_pairing_signal(
            &[
                ("package.json", "{ \"private\": true }\n"),
                (router, src_body),
                (nav, nav_body),
            ],
            &[router, nav],
        );
        assert_eq!(
            signal.covered_files,
            vec![js_ts_pair(router, nav, CoverageMatchTier::Low)]
        );
    }

    #[test]
    fn ts_pairing_regression_local_dependency_protocols_are_not_external() {
        // An `exports` subpath map is not read (documented heuristic), so the
        // import is unresolved; a `file:` dependency points into the
        // repository, so it is not proven external and stays a weak hint.
        let src = "packages/ui/src/components/button.ts";
        let test = "apps/web/src/__tests__/widget.test.ts";
        let src_body = "export function formatTime(x: number) { return String(x); }\n";
        let test_body = "import { formatTime } from \"@acme/ui/button\";\ntest('t', () => { expect(formatTime(2)).toBe('2'); });\n";
        for (version, expected) in [
            (
                "file:../../packages/ui",
                vec![js_ts_pair(src, test, CoverageMatchTier::Low)],
            ),
            (
                "workspace:*",
                vec![js_ts_pair(src, test, CoverageMatchTier::Low)],
            ),
            // Negative control: a registry version is a real external package.
            ("^1.0.0", vec![]),
        ] {
            let web_manifest = format!(
                "{{ \"name\": \"web\", \"dependencies\": {{ \"@acme/ui\": \"{version}\" }} }}\n"
            );
            let signal = js_ts_pairing_signal(
                &[
                    ("apps/web/package.json", web_manifest.as_str()),
                    (
                        "packages/ui/package.json",
                        "{ \"name\": \"@acme/other-ui\", \"exports\": { \"./button\": \"./src/components/button.ts\" } }\n",
                    ),
                    (src, src_body),
                    (test, test_body),
                ],
                &[src, test],
            );
            assert_eq!(signal.covered_files, expected, "{version}");
        }
    }

    #[test]
    fn ts_pairing_regression_competing_alias_target_blocks_but_does_not_disprove() {
        let src = "src/utils/time.ts";
        let test = "tests/clock.test.ts";
        let src_body = "export function formatTime(x: number) { return String(x); }\n";
        let helper = "export const helper = () => 1;\n";
        let alias_line = "import { formatTime } from \"@/utils/time\";\n";
        let call = "test('t', () => { expect(formatTime(2)).toBe('2'); });\n";

        // A same-subpath module in the test's tree blocks H; the result is weak.
        for competitor in [
            "tests/utils/time.ts",
            "tests/utils/time/index.ts",
            "utils/time.js",
        ] {
            let body = format!("{alias_line}{call}");
            let signal = js_ts_pairing_signal(
                &[
                    ("package.json", "{ \"name\": \"app\" }\n"),
                    (competitor, helper),
                    (src, src_body),
                    (test, &body),
                ],
                &[src, test],
            );
            assert_eq!(
                signal.covered_files,
                vec![js_ts_pair(src, test, CoverageMatchTier::Low)],
                "{competitor}"
            );
        }

        // The test also imports the competitor relatively: it is a different
        // import, so the alias names the source.
        let body = format!("{alias_line}import {{ helper }} from \"./utils/time\";\n{call}");
        let signal = js_ts_pairing_signal(
            &[
                ("package.json", "{ \"name\": \"app\" }\n"),
                ("tests/utils/time.ts", helper),
                (src, src_body),
                (test, &body),
            ],
            &[src, test],
        );
        assert_eq!(
            signal.covered_files,
            vec![js_ts_pair(src, test, CoverageMatchTier::Medium)]
        );
    }

    #[test]
    fn ts_pairing_regression_alias_verdicts_never_weaken_a_weak_filename_pair() {
        // `tests/time.test.ts` imports a same-named helper twin and an alias
        // naming the source that is blocked by the tests' own package: the
        // unresolved alias blocks the twin veto, so the weak pair stays.
        let src = "src/feature/time.ts";
        let test = "tests/time.test.ts";
        let src_body = "export function formatTime(x: number) { return String(x); }\n";
        let files_with = |test_body: &'static str| {
            vec![
                ("package.json", "{ \"name\": \"app\" }\n"),
                ("tests/package.json", "{ \"name\": \"app-tests\" }\n"),
                ("tests/time.ts", "export const helper = () => 1;\n"),
                (src, src_body),
                (test, test_body),
            ]
        };
        let signal = js_ts_pairing_signal(
            &files_with(
                "import { helper } from \"./time\";\nimport { formatTime } from \"@/feature/time\";\ntest('t', () => { expect(helper()).toBe(1); });\n",
            ),
            &[src, test],
        );
        assert_eq!(
            signal.covered_files,
            vec![js_ts_pair(src, test, CoverageMatchTier::Low)]
        );

        // Negative control: without the alias the twin vetoes the pair.
        let signal = js_ts_pairing_signal(
            &files_with(
                "import { helper } from \"./time\";\ntest('t', () => { expect(helper()).toBe(1); });\n",
            ),
            &[src, test],
        );
        assert!(
            signal.covered_files.is_empty(),
            "{:?}",
            signal.covered_files
        );
        assert_eq!(signal.uncovered_files, vec![src]);
    }

    #[test]
    fn ts_pairing_regression_node_builtins_are_external() {
        let src_body = "export function formatTime(x: number) { return String(x); }\n";
        for (src, test, import_line, manifest) in [
            (
                "src/fs.ts",
                "tests/files.test.ts",
                "import { readFileSync } from \"fs\";",
                None,
            ),
            (
                "src/lib/os.ts",
                "tests/platform.test.ts",
                "import os from \"os\";",
                Some("{ \"private\": true }\n"),
            ),
            (
                "src/path.ts",
                "tests/files.test.ts",
                "import { join } from \"path\";",
                None,
            ),
            (
                "src/fs/promises.ts",
                "tests/files.test.ts",
                "import { readFile } from \"fs/promises\";",
                None,
            ),
            (
                "src/path.ts",
                "tests/files.test.ts",
                "import { join } from \"node:path\";",
                None,
            ),
        ] {
            let body = format!("{import_line}\ntest('t', () => {{ expect(1).toBe(1); }});\n");
            let mut files = vec![(src, src_body), (test, body.as_str())];
            if let Some(manifest) = manifest {
                files.push(("package.json", manifest));
            }
            let signal = js_ts_pairing_signal(&files, &[src, test]);
            assert!(
                signal.covered_files.is_empty(),
                "{import_line}: {:?}",
                signal.covered_files
            );
            assert_eq!(signal.uncovered_files, vec![src], "{import_line}");
        }

        // A sound link still wins: the test also imports the local module.
        let signal = js_ts_pairing_signal(
            &[
                ("src/fs.ts", src_body),
                (
                    "tests/files.test.ts",
                    "import { readFileSync } from \"fs\";\nimport { formatTime } from \"../src/fs\";\ntest('t', () => { expect(formatTime(1)).toBe('1'); });\n",
                ),
            ],
            &["src/fs.ts", "tests/files.test.ts"],
        );
        assert_eq!(
            signal.covered_files,
            vec![js_ts_pair(
                "src/fs.ts",
                "tests/files.test.ts",
                CoverageMatchTier::Medium
            )]
        );
    }

    #[test]
    fn ts_pairing_regression_e2e_specs_are_not_vetoed_by_test_tree_twins() {
        let src_body = "export function loginFn(x: number) { return x + 2; }\n";
        for (helper_path, spec, spec_body) in [
            (
                "e2e/login.ts",
                "e2e/login.spec.ts",
                "import { test } from \"@playwright/test\";\nimport { login } from \"./login\";\ntest('t', async ({ page }) => { await login(page); });\n",
            ),
            (
                "cypress/e2e/login.ts",
                "cypress/e2e/login.spec.ts",
                "import { login } from \"./login\";\ndescribe('login', () => { it('works', () => { login(globalThis); }); });\n",
            ),
        ] {
            let signal = js_ts_pairing_signal(
                &[
                    (
                        helper_path,
                        "export async function login(page: unknown) { return page; }\n",
                    ),
                    ("src/auth/login.ts", src_body),
                    (spec, spec_body),
                ],
                &["src/auth/login.ts", spec],
            );
            assert_eq!(
                signal.covered_files,
                vec![js_ts_pair(
                    "src/auth/login.ts",
                    spec,
                    CoverageMatchTier::Low
                )],
                "{spec}"
            );
        }

        // Negative control: a unit test keeps the twin rule.
        let signal = js_ts_pairing_signal(
            &[
                ("tests/session.ts", "export const helper = () => 1;\n"),
                ("src/auth/session.ts", src_body),
                (
                    "tests/session.test.ts",
                    "import { helper } from \"./session\";\ntest('t', () => { expect(helper()).toBe(1); });\n",
                ),
            ],
            &["src/auth/session.ts", "tests/session.test.ts"],
        );
        assert!(
            signal.covered_files.is_empty(),
            "{:?}",
            signal.covered_files
        );
        assert_eq!(signal.uncovered_files, vec!["src/auth/session.ts"]);
    }

    #[test]
    fn ts_pairing_regression_parameter_passed_to_a_helper_is_a_partial_mock() {
        let src = "src/feature/logic/time.ts";
        let test = "src/feature/__tests__/time.test.ts";
        let src_body = "export const now = () => 2;\nexport function formatTime(x: number) { return String(x + 2); }\n";
        let head = "import { vi, test, expect } from \"vitest\";\nimport { formatTime } from \"../logic/time\";\nconst loadActual = async (f: () => Promise<unknown>) => f();\n";
        let call = "test('t', () => { expect(formatTime(2)).toBeDefined(); });\n";

        let body = format!(
            "{head}vi.mock(\"../logic/time\", async (importOriginal) => ({{ ...(await loadActual(importOriginal)), now: vi.fn() }}));\n{call}"
        );
        let signal = js_ts_pairing_signal(&[(src, src_body), (test, &body)], &[src, test]);
        assert_eq!(
            signal.covered_files,
            vec![js_ts_pair(src, test, CoverageMatchTier::Medium)]
        );

        // Negative controls: storing the parameter, or a rest parameter, does
        // not load the original module.
        for mock in [
            "vi.mock(\"../logic/time\", (importOriginal) => ({ keep: { importOriginal }, now: vi.fn() }));\n",
            "vi.mock(\"../logic/time\", async (...args: unknown[]) => ({ now: vi.fn(), first: args[0] }));\n",
        ] {
            let body = format!("{head}{mock}{call}");
            let signal = js_ts_pairing_signal(&[(src, src_body), (test, &body)], &[src, test]);
            assert!(
                signal.covered_files.is_empty(),
                "{mock}: {:?}",
                signal.covered_files
            );
            assert_eq!(signal.uncovered_files, vec![src]);
        }
    }

    #[test]
    fn ts_pairing_regression_vetoed_filename_candidate_falls_through_to_the_next() {
        let src = "apps/desktop/src/event_calendar/time.ts";
        let unit = "apps/desktop/src/workspace/__tests__/time.test.ts";
        let spec = "e2e/event_calendar/time.spec.ts";
        let src_body = "export function formatCalendarTime(iso: string) { return iso; }\n";
        let files = [
            (
                "apps/desktop/src/workspace/logic/time.ts",
                "export const workspaceTime = 1;\n",
            ),
            (src, src_body),
            (
                unit,
                "import { workspaceTime } from \"../logic/time\";\ntest('t', () => { expect(workspaceTime).toBe(1); });\n",
            ),
            (
                spec,
                "import { test } from \"@playwright/test\";\ntest('t', async ({ page }) => { await page.goto('/calendar'); });\n",
            ),
        ];
        // The unit test imports a twin and is vetoed; the E2E spec with the same
        // stem survives, whatever the order of the changed tests.
        for changed in [[src, unit, spec], [src, spec, unit]] {
            let signal = js_ts_pairing_signal(&files, &changed);
            assert_eq!(
                signal.covered_files,
                vec![js_ts_pair(src, spec, CoverageMatchTier::Low)],
                "{changed:?}"
            );
        }

        // Negative control: with only the vetoed candidate the source is uncovered.
        let signal = js_ts_pairing_signal(&files, &[src, unit]);
        assert!(
            signal.covered_files.is_empty(),
            "{:?}",
            signal.covered_files
        );
        assert_eq!(signal.uncovered_files, vec![src]);
    }

    #[test]
    fn ts_pairing_regression_incompatible_explicit_extensions_stay_distinct() {
        // A `.cjs` mock does not mock the `.mjs` import of the `.mts` source.
        let src = "src/time.mts";
        let test = "tests/consumer.test.mts";
        let src_body = "export function formatTime(x: number) { return String(x); }\n";
        let signal = js_ts_pairing_signal(
            &[
                (src, src_body),
                ("src/time.cjs", "module.exports = {};\n"),
                (
                    test,
                    "import { vi } from \"vitest\";\nimport { formatTime } from \"../src/time.mjs\";\nvi.mock(\"../src/time.cjs\");\ntest('t', () => { expect(formatTime(1)).toBe('1'); });\n",
                ),
            ],
            &[src, test],
        );
        assert_eq!(
            signal.covered_files,
            vec![js_ts_pair(src, test, CoverageMatchTier::Medium)]
        );
        // Negative control: mocking the same module (`.mjs` for `.mts`) replaces it.
        let signal = js_ts_pairing_signal(
            &[
                (src, src_body),
                (
                    test,
                    "import { vi } from \"vitest\";\nimport { formatTime } from \"../src/time.mjs\";\nvi.mock(\"../src/time.mjs\");\ntest('t', () => { expect(formatTime(1)).toBe('1'); });\n",
                ),
            ],
            &[src, test],
        );
        assert!(
            signal.covered_files.is_empty(),
            "{:?}",
            signal.covered_files
        );

        // Package subpaths: an explicit `.cjs` does not name the `.mjs` module (not
        // even as a weak last-segment hint), and an explicit extension never names
        // a directory index.
        let clock_src = "packages/clock/time.mjs";
        let clock_test = "apps/web/tests/clock.test.cjs";
        for (spec, expected) in [
            ("@acme/clock/time.cjs", None),
            ("@acme/clock/time.mjs", Some(CoverageMatchTier::Medium)),
            ("@acme/clock/time", Some(CoverageMatchTier::Medium)),
        ] {
            let body = format!(
                "const {{ formatTime }} = require(\"{spec}\");\ntest('t', () => {{ expect(formatTime(1)).toBe('1'); }});\n"
            );
            let signal = js_ts_pairing_signal(
                &[
                    (
                        "packages/clock/package.json",
                        "{ \"name\": \"@acme/clock\" }\n",
                    ),
                    ("packages/clock/time.cjs", "module.exports = {};\n"),
                    (clock_src, src_body),
                    (clock_test, body.as_str()),
                ],
                &[clock_src, clock_test],
            );
            let expected: Vec<_> = expected
                .map(|tier| js_ts_pair(clock_src, clock_test, tier))
                .into_iter()
                .collect();
            assert_eq!(signal.covered_files, expected, "{spec}");
        }
        let index_src = "packages/clock/time/index.cjs";
        let signal = js_ts_pairing_signal(
            &[
                (
                    "packages/clock/package.json",
                    "{ \"name\": \"@acme/clock\" }\n",
                ),
                (index_src, src_body),
                (
                    clock_test,
                    "const { formatTime } = require(\"@acme/clock/time.cjs\");\ntest('t', () => { expect(formatTime(1)).toBe('1'); });\n",
                ),
            ],
            &[index_src, clock_test],
        );
        assert!(
            !signal
                .covered_files
                .iter()
                .any(|(_, _, tier)| *tier == CoverageMatchTier::Medium),
            "{:?}",
            signal.covered_files
        );
    }

    #[test]
    fn ts_pairing_regression_existing_file_takes_precedence_over_directory_index() {
        let index_src = "src/widget/index.cjs";
        let test = "tests/consumer.test.cjs";
        let src_body = "module.exports = { widget: () => 1 };\n";
        let require_body = "const { widget } = require(\"../src/widget\");\ntest('t', () => { expect(widget()).toBe(1); });\n";

        // `src/widget.js` exists: `require("../src/widget")` loads it, not the index.
        let signal = js_ts_pairing_signal(
            &[
                ("src/widget.js", "module.exports = { widget: () => 2 };\n"),
                (index_src, src_body),
                (test, require_body),
            ],
            &[index_src, test],
        );
        assert!(
            signal.covered_files.is_empty(),
            "{:?}",
            signal.covered_files
        );
        assert_eq!(signal.uncovered_files, vec![index_src]);

        // Negative control: without the sibling file the directory index loads.
        let signal = js_ts_pairing_signal(
            &[(index_src, src_body), (test, require_body)],
            &[index_src, test],
        );
        assert_eq!(
            signal.covered_files,
            vec![js_ts_pair(index_src, test, CoverageMatchTier::Medium)]
        );

        // The same rule for mocks: `vi.mock("../src/widget")` mocks `widget.js`,
        // so the explicit import of the index stays a real import.
        let signal = js_ts_pairing_signal(
            &[
                ("src/widget.js", "module.exports = { widget: () => 2 };\n"),
                (index_src, src_body),
                (
                    test,
                    "const { vi } = require(\"vitest\");\nvi.mock(\"../src/widget\");\nconst { widget } = require(\"../src/widget/index.cjs\");\ntest('t', () => { expect(widget()).toBe(1); });\n",
                ),
            ],
            &[index_src, test],
        );
        assert_eq!(
            signal.covered_files,
            vec![js_ts_pair(index_src, test, CoverageMatchTier::Medium)]
        );
    }

    #[test]
    fn ts_pairing_regression_barrel_that_mocks_its_reexport_is_not_a_link() {
        let src = "src/time.ts";
        let test = "tests/consumer.test.ts";
        let src_body = "export function formatTime(x: number) { return String(x); }\n";
        let test_body = "import * as helpers from \"./helpers\";\ntest('t', () => { expect(helpers).toBeDefined(); });\n";
        let signal = js_ts_pairing_signal(
            &[
                (src, src_body),
                (
                    "tests/helpers/index.ts",
                    "import { vi } from \"vitest\";\nvi.mock(\"../../src/time\");\nexport * from \"../../src/time\";\n",
                ),
                (test, test_body),
            ],
            &[src, test],
        );
        assert!(
            signal.covered_files.is_empty(),
            "{:?}",
            signal.covered_files
        );
        assert_eq!(signal.uncovered_files, vec![src]);

        // Negative controls: a barrel without the mock, or with `importActual`,
        // passes the real module through.
        for barrel in [
            "export * from \"../../src/time\";\n",
            "import { vi } from \"vitest\";\nvi.mock(\"../../src/time\", async () => ({ ...(await vi.importActual(\"../../src/time\")) }));\nexport * from \"../../src/time\";\n",
        ] {
            let signal = js_ts_pairing_signal(
                &[
                    (src, src_body),
                    ("tests/helpers/index.ts", barrel),
                    (test, test_body),
                ],
                &[src, test],
            );
            assert_eq!(
                signal.covered_files,
                vec![js_ts_pair(src, test, CoverageMatchTier::Medium)],
                "{barrel}"
            );
        }
    }

    #[test]
    fn ts_pairing_regression_partial_mock_ignores_shadowing_bindings() {
        let src = "src/feature/logic/time.ts";
        let test = "src/feature/__tests__/time.test.ts";
        let src_body = "export const now = () => 2;\nexport function formatTime(x: number) { return String(x + 2); }\n";
        let head = "import { vi, test, expect } from \"vitest\";\nimport { formatTime } from \"../logic/time\";\n";
        let call = "test('t', () => { expect(formatTime(2)).toBeDefined(); });\n";

        // Every call goes to a local binding that shadows the parameter.
        for mock in [
            "vi.mock(\"../logic/time\", (orig) => { { const orig = () => ({}); orig(); } return { formatTime: () => \"stub\" }; });\n",
            "vi.mock(\"../logic/time\", (orig) => { { function orig() { return {}; } orig(); } return { formatTime: () => \"stub\" }; });\n",
            "vi.mock(\"../logic/time\", (orig) => { try { throw 1; } catch (orig) { orig(); } return { formatTime: () => \"stub\" }; });\n",
            "vi.mock(\"../logic/time\", (orig) => { for (const orig of [() => 1]) { orig(); } return { formatTime: () => \"stub\" }; });\n",
            "vi.mock(\"../logic/time\", (orig) => { switch (1) { case 1: { break; } default: const orig = () => 1; orig(); } return { formatTime: () => \"stub\" }; });\n",
        ] {
            let body = format!("{head}{mock}{call}");
            let signal = js_ts_pairing_signal(&[(src, src_body), (test, &body)], &[src, test]);
            assert!(
                signal.covered_files.is_empty(),
                "{mock}: {:?}",
                signal.covered_files
            );
            assert_eq!(signal.uncovered_files, vec![src], "{mock}");
        }

        // Negative control: a shadowing block elsewhere does not hide a real call.
        let body = format!(
            "{head}vi.mock(\"../logic/time\", async (orig) => {{ {{ const orig = 1; void orig; }} return {{ ...(await orig()), now: vi.fn() }}; }});\n{call}"
        );
        let signal = js_ts_pairing_signal(&[(src, src_body), (test, &body)], &[src, test]);
        assert_eq!(
            signal.covered_files,
            vec![js_ts_pair(src, test, CoverageMatchTier::Medium)]
        );
    }

    #[test]
    fn ts_pairing_regression_package_entries_keep_their_explicit_extension() {
        let pkg =
            "{ \"name\": \"@acme/clock\", \"version\": \"1.0.0\", \"main\": \"./entry.cjs\" }\n";
        let test = "apps/web/tests/usage.test.ts";
        let test_body = "const { now } = require(\"@acme/clock\");\ntest('t', () => { expect(now()).toBe(1); });\n";
        let files = [
            ("packages/clock/package.json", pkg),
            ("packages/clock/entry.cjs", "exports.now = () => 1;\n"),
            ("packages/clock/entry.mjs", "export const now = () => 1;\n"),
            (test, test_body),
        ];

        // `main: ./entry.cjs` loads `entry.cjs`, never `entry.mjs`.
        let signal = js_ts_pairing_signal(&files, &["packages/clock/entry.mjs", test]);
        assert!(
            signal.covered_files.is_empty(),
            "{:?}",
            signal.covered_files
        );
        assert_eq!(signal.uncovered_files, vec!["packages/clock/entry.mjs"]);

        // Negative control: the entry it names.
        let signal = js_ts_pairing_signal(&files, &["packages/clock/entry.cjs", test]);
        assert_eq!(
            signal.covered_files,
            vec![js_ts_pair(
                "packages/clock/entry.cjs",
                test,
                CoverageMatchTier::Medium
            )]
        );

        // NodeNext mapping is kept: `main: ./lib/main.js` names `lib/main.ts`.
        let signal = js_ts_pairing_signal(
            &[
                (
                    "packages/clock/package.json",
                    "{ \"name\": \"@acme/clock\", \"main\": \"./lib/main.js\" }\n",
                ),
                (
                    "packages/clock/lib/main.ts",
                    "export const now = () => 1;\n",
                ),
                (test, test_body),
            ],
            &["packages/clock/lib/main.ts", test],
        );
        assert_eq!(
            signal.covered_files,
            vec![js_ts_pair(
                "packages/clock/lib/main.ts",
                test,
                CoverageMatchTier::Medium
            )]
        );
    }

    #[test]
    fn ts_pairing_regression_barrel_mocks_are_checked_against_the_source() {
        let src = "packages/clock/src/time.ts";
        let src_body = "export function formatTime(x: number) { return String(x); }\n";
        let pkg = (
            "packages/clock/package.json",
            "{ \"name\": \"clock-kit\" }\n",
        );
        let test = "apps/web/tests/consumer.test.ts";
        let by_name = "import { formatTime } from \"clock-kit\";\ntest('t', () => { expect(formatTime(2)).toBe('2'); });\n";

        // A package entry barrel that mocks what it re-exports.
        let mocking =
            "import { vi } from \"vitest\";\nvi.mock(\"./time\");\nexport * from \"./time\";\n";
        let signal = js_ts_pairing_signal(
            &[
                pkg,
                ("packages/clock/src/index.ts", mocking),
                (src, src_body),
                (test, by_name),
            ],
            &[src, test],
        );
        assert!(
            signal.covered_files.is_empty(),
            "{:?}",
            signal.covered_files
        );
        assert_eq!(signal.uncovered_files, vec![src]);

        // Negative controls: a partial mock, and a separate direct import.
        let partial = "import { vi } from \"vitest\";\nvi.mock(\"./time\", async (orig) => ({ ...(await orig()) }));\nexport * from \"./time\";\n";
        let direct = "import { formatTime } from \"clock-kit\";\nimport { formatTime as leaf } from \"../../../packages/clock/src/time\";\ntest('t', () => { expect(leaf(2)).toBe(formatTime(2)); });\n";
        for (barrel, test_body) in [(partial, by_name), (mocking, direct)] {
            let signal = js_ts_pairing_signal(
                &[
                    pkg,
                    ("packages/clock/src/index.ts", barrel),
                    (src, src_body),
                    (test, test_body),
                ],
                &[src, test],
            );
            assert_eq!(
                signal.covered_files,
                vec![js_ts_pair(src, test, CoverageMatchTier::Medium)],
                "{barrel} / {test_body}"
            );
        }

        // A relative barrel whose mock and re-export name the source through
        // different specifiers.
        let src = "src/time.ts";
        let test = "tests/consumer.test.ts";
        let test_body = "import * as helpers from \"./helpers\";\ntest('t', () => { expect(helpers).toBeDefined(); });\n";
        let mixed = "import { vi } from \"vitest\";\nvi.mock(\"../../src/time\");\nexport * from \"@/time\";\n";
        let signal = js_ts_pairing_signal(
            &[
                (src, src_body),
                ("tests/helpers/index.ts", mixed),
                (test, test_body),
            ],
            &[src, test],
        );
        assert!(
            signal.covered_files.is_empty(),
            "{:?}",
            signal.covered_files
        );
        assert_eq!(signal.uncovered_files, vec![src]);

        // Negative control: the same barrel without the mock.
        let signal = js_ts_pairing_signal(
            &[
                (src, src_body),
                ("tests/helpers/index.ts", "export * from \"@/time\";\n"),
                (test, test_body),
            ],
            &[src, test],
        );
        assert_eq!(
            signal.covered_files,
            vec![js_ts_pair(src, test, CoverageMatchTier::Medium)]
        );
    }

    #[test]
    fn ts_pairing_regression_package_links_apply_the_dependency_check() {
        let src = "packages/clock/src/time.ts";
        let src_body = "export function formatTime(x: number) { return String(x); }\n";
        let test = "apps/web/tests/usage.test.ts";
        let local = |version: &str| match version {
            "" => "{ \"name\": \"@acme/clock\" }\n".to_string(),
            version => {
                format!("{{ \"name\": \"@acme/clock\", \"version\": \"{version}\" }}\n")
            }
        };
        let root = |workspaces: bool| match workspaces {
            true => {
                "{ \"name\": \"repo\", \"private\": true, \"workspaces\": [\"apps/*\", \"packages/*\"] }\n"
            }
            false => "{ \"private\": true }\n",
        };
        let consumer = |range: Option<&str>| match range {
            Some(range) => format!(
                "{{ \"name\": \"web\", \"dependencies\": {{ \"@acme/clock\": \"{range}\" }} }}\n"
            ),
            None => "{ \"name\": \"web\" }\n".to_string(),
        };
        for spec in ["@acme/clock", "@acme/clock/time"] {
            let test_body = format!(
                "import {{ formatTime }} from \"{spec}\";\ntest('t', () => {{ expect(formatTime(2)).toBe('2'); }});\n"
            );
            for (workspaces, version, range, expected) in [
                // Not declared, or declared as a workspace dependency: local.
                (false, "1.0.0", None, Some(CoverageMatchTier::Medium)),
                (
                    false,
                    "1.0.0",
                    Some("workspace:*"),
                    Some(CoverageMatchTier::Medium),
                ),
                // A registry range the local version satisfies: without an
                // npm/Yarn `workspaces` glob covering the package it may be the
                // registry copy (pnpm). Weak, not Medium.
                (false, "1.4.0", Some("^1.2.0"), Some(CoverageMatchTier::Low)),
                (false, "1.4.0", Some("latest"), Some(CoverageMatchTier::Low)),
                // Inside declared workspaces npm and Yarn link a satisfied range;
                // `*` admits a package without a `version`.
                (
                    true,
                    "1.4.0",
                    Some("^1.2.0"),
                    Some(CoverageMatchTier::Medium),
                ),
                (true, "", Some("*"), Some(CoverageMatchTier::Medium)),
                (true, "1.4.0", Some("latest"), Some(CoverageMatchTier::Low)),
                // A range the local version cannot satisfy, or a git source:
                // the registry copy is loaded, workspaces or not.
                (false, "2.0.0", Some("^1.2.0"), None),
                (true, "2.0.0", Some("^1.2.0"), None),
                (false, "1.4.0", Some("github:acme/clock"), None),
            ] {
                let local_json = local(version);
                let consumer_json = consumer(range);
                let signal = js_ts_pairing_signal(
                    &[
                        ("package.json", root(workspaces)),
                        ("packages/clock/package.json", local_json.as_str()),
                        ("packages/clock/src/index.ts", "export * from \"./time\";\n"),
                        ("apps/web/package.json", consumer_json.as_str()),
                        (src, src_body),
                        (test, test_body.as_str()),
                    ],
                    &[src, test],
                );
                let context =
                    format!("{spec} workspaces {workspaces} local {version:?} declared {range:?}");
                match expected {
                    Some(tier) => assert_eq!(
                        signal.covered_files,
                        vec![js_ts_pair(src, test, tier)],
                        "{context}"
                    ),
                    None => {
                        assert!(signal.covered_files.is_empty(), "{context}");
                        assert_eq!(signal.uncovered_files, vec![src], "{context}");
                    }
                }
            }
        }
    }

    #[test]
    fn ts_pairing_regression_indirect_links_exclude_external_modules() {
        let src = "src/fs/promises.ts";
        let test = "tests/consumer.test.ts";
        let src_body = "export async function readFile(p: string) { return p; }\n";
        let test_body = "import { readFile } from \"../src/harness\";\ntest('t', async () => { expect(await readFile('a')).toBe('a'); });\n";
        for (harness, expected) in [
            // The harness re-exports Node's `fs/promises`, not the local file.
            (
                "import { readFile } from \"fs/promises\";\nexport { readFile };\n",
                None,
            ),
            (
                "import { readFile } from \"node:fs/promises\";\nexport { readFile };\n",
                None,
            ),
            // Negative control: a relative import of the local source.
            (
                "import { readFile } from \"./fs/promises\";\nexport { readFile };\n",
                Some(CoverageMatchTier::Low),
            ),
        ] {
            let signal = js_ts_pairing_signal(
                &[
                    (src, src_body),
                    ("src/harness.ts", harness),
                    (test, test_body),
                ],
                &[src, test],
            );
            match expected {
                Some(tier) => assert_eq!(
                    signal.covered_files,
                    vec![js_ts_pair(src, test, tier)],
                    "{harness}"
                ),
                None => {
                    assert!(signal.covered_files.is_empty(), "{harness}");
                    assert_eq!(signal.uncovered_files, vec![src], "{harness}");
                }
            }
        }
    }

    #[test]
    fn ts_pairing_regression_unresolved_hint_applies_mock_and_extension_checks() {
        let src = "src/components/button.cts";
        let test = "tests/widget.test.ts";
        let src_body = "export const button = () => 1;\n";
        for (test_body, expected) in [
            (
                "import { button } from \"@acme/ui/button\";\ntest('t', () => { expect(button()).toBe(1); });\n",
                Some(CoverageMatchTier::Low),
            ),
            // The test fully mocks the source by relative path.
            (
                "import { vi } from \"vitest\";\nimport { button } from \"@acme/ui/button\";\nvi.mock(\"../src/components/button.cjs\");\ntest('t', () => { expect(button()).toBe(1); });\n",
                None,
            ),
            // An explicit extension the source cannot satisfy.
            (
                "import { button } from \"@acme/ui/button.mjs\";\ntest('t', () => { expect(button()).toBe(1); });\n",
                None,
            ),
            // Negative control: a compatible explicit extension.
            (
                "import { button } from \"@acme/ui/button.cjs\";\ntest('t', () => { expect(button()).toBe(1); });\n",
                Some(CoverageMatchTier::Low),
            ),
        ] {
            let signal = js_ts_pairing_signal(&[(src, src_body), (test, test_body)], &[src, test]);
            match expected {
                Some(tier) => assert_eq!(
                    signal.covered_files,
                    vec![js_ts_pair(src, test, tier)],
                    "{test_body}"
                ),
                None => {
                    assert!(signal.covered_files.is_empty(), "{test_body}");
                    assert_eq!(signal.uncovered_files, vec![src], "{test_body}");
                }
            }
        }
    }

    #[test]
    fn ts_pairing_regression_workspace_link_needs_a_shared_workspace_root() {
        let src = "a/packages/clock/src/time.ts";
        let src_body = "export function formatTime(x: number) { return String(x); }\n";
        let test_body = "import { formatTime } from \"clock-kit/time\";\ntest('t', () => { expect(formatTime(2)).toBe('2'); });\n";
        let web = "{ \"name\": \"web\", \"dependencies\": { \"clock-kit\": \"^1.0.0\" } }\n";
        let common = [
            (
                "a/package.json",
                "{ \"name\": \"a\", \"private\": true, \"workspaces\": [\"packages/*\", \"apps/*\"] }\n",
            ),
            (
                "a/packages/clock/package.json",
                "{ \"name\": \"clock-kit\", \"version\": \"1.0.0\" }\n",
            ),
            (src, src_body),
            (
                "b/package.json",
                "{ \"name\": \"b\", \"private\": true, \"workspaces\": [\"apps/*\"] }\n",
            ),
        ];
        for (consumer_dir, expected) in [
            // Same workspace root: npm and Yarn link the satisfied range.
            ("a/apps/web", Some(CoverageMatchTier::Medium)),
            // Another workspace root resolves the dependency on its own.
            ("b/apps/web", Some(CoverageMatchTier::Low)),
            // No workspace root at all.
            ("c/web", Some(CoverageMatchTier::Low)),
        ] {
            let manifest = format!("{consumer_dir}/package.json");
            let test = format!("{consumer_dir}/tests/usage.test.ts");
            let mut files: Vec<(&str, &str)> = common.to_vec();
            files.push((manifest.as_str(), web));
            files.push((test.as_str(), test_body));
            let signal = js_ts_pairing_signal(&files, &[src, test.as_str()]);
            let expected: Vec<_> = expected
                .map(|tier| js_ts_pair(src, &test, tier))
                .into_iter()
                .collect();
            assert_eq!(signal.covered_files, expected, "{consumer_dir}");
        }
    }

    #[test]
    fn ts_pairing_regression_mocks_compare_resolved_files_on_every_route() {
        let src = "packages/clock/src/time.ts";
        let test = "packages/clock/tests/consumer.test.ts";
        let src_body = "export function formatTime(x: number) { return String(x); }\n";
        let files = [
            (
                "package.json",
                "{ \"name\": \"repo\", \"private\": true, \"workspaces\": [\"packages/*\"] }\n",
            ),
            (
                "packages/clock/package.json",
                "{ \"name\": \"clock-kit\", \"version\": \"1.0.0\" }\n",
            ),
            ("packages/clock/src/index.ts", "export * from \"./time\";\n"),
            (src, src_body),
        ];
        // Import spelling, and the files its route passes through.
        let imports: [(&str, &[&str]); 5] = [
            ("../src/time", &["time"]),
            ("clock-kit/time", &["time"]),
            ("@/time", &["time"]),
            ("clock-kit", &["index", "time"]),
            ("../src", &["index", "time"]),
        ];
        // Mock statement, and the file it replaces (`None`: no file, or the
        // original is kept). An alias mock names no file: it only replaces
        // the identical import specifier.
        let mocks: [(&str, Option<&str>); 9] = [
            ("", None),
            ("vi.mock(\"../src/time\");\n", Some("time")),
            ("vi.mock(\"clock-kit/time\");\n", Some("time")),
            ("vi.mock(\"@/time\");\n", None),
            ("vi.mock(\"../src/index\");\n", Some("index")),
            ("vi.mock(\"clock-kit\");\n", Some("index")),
            (
                "vi.mock(\"../src/time\", async (orig) => ({ ...(await orig()) }));\n",
                None,
            ),
            (
                "vi.mock(\"../src/time\");\nawait vi.importActual(\"clock-kit/time\");\n",
                None,
            ),
            (
                "vi.mock(\"clock-kit/time\");\nawait vi.importActual(\"../src/time\");\n",
                None,
            ),
        ];
        for (import, chain) in imports {
            for (mock, mocked_file) in mocks {
                let identical_alias = import == "@/time" && mock.contains("\"@/time\"");
                let mocked =
                    identical_alias || mocked_file.is_some_and(|file| chain.contains(&file));
                let body = format!(
                    "import {{ vi, test, expect }} from \"vitest\";\nimport {{ formatTime }} from \"{import}\";\n{mock}test('t', () => {{ expect(formatTime(2)).toBe('2'); }});\n"
                );
                let mut all: Vec<(&str, &str)> = files.to_vec();
                all.push((test, body.as_str()));
                let signal = js_ts_pairing_signal(&all, &[src, test]);
                let expected = if mocked {
                    Vec::new()
                } else {
                    vec![js_ts_pair(src, test, CoverageMatchTier::Medium)]
                };
                assert_eq!(signal.covered_files, expected, "import {import} / {mock}");
            }
        }
    }

    #[test]
    fn ts_pairing_regression_package_mock_names_every_entry_an_import_reaches() {
        // `main` names `src/clock.ts` while a default `src/index.ts` also
        // exists: a mock of the bare name replaces whatever the bare import
        // may load, so it covers `src/clock.ts` too.
        let src = "packages/clock/src/clock.ts";
        let test = "packages/clock/tests/consumer.test.ts";
        let src_body = "export function formatTime(x: number) { return String(x); }\n";
        let files = [
            (
                "package.json",
                "{ \"name\": \"repo\", \"private\": true, \"workspaces\": [\"packages/*\"] }\n",
            ),
            (
                "packages/clock/package.json",
                "{ \"name\": \"clock-kit\", \"version\": \"1.0.0\", \"main\": \"./src/clock.ts\" }\n",
            ),
            ("packages/clock/src/index.ts", "export const marker = 1;\n"),
            (src, src_body),
        ];
        for (mock, expected) in [
            ("vi.mock(\"clock-kit\");\n", None),
            ("", Some(CoverageMatchTier::Medium)),
            (
                "vi.mock(\"clock-kit\");\nawait vi.importActual(\"../src/clock\");\n",
                Some(CoverageMatchTier::Medium),
            ),
        ] {
            let body = format!(
                "import {{ vi, test, expect }} from \"vitest\";\nimport {{ formatTime }} from \"../src/clock\";\n{mock}test('t', () => {{ expect(formatTime(2)).toBe('2'); }});\n"
            );
            let mut all: Vec<(&str, &str)> = files.to_vec();
            all.push((test, body.as_str()));
            let signal = js_ts_pairing_signal(&all, &[src, test]);
            let expected: Vec<_> = expected
                .map(|tier| js_ts_pair(src, test, tier))
                .into_iter()
                .collect();
            assert_eq!(signal.covered_files, expected, "{mock}");
        }
    }

    #[test]
    fn ts_pairing_regression_unreadable_workspace_globs_leave_membership_unknown() {
        let src = "packages/clock/src/time.ts";
        let test = "apps/web/tests/usage.test.ts";
        let src_body = "export function formatTime(x: number) { return String(x); }\n";
        let test_body = "import { formatTime } from \"clock-kit/time\";\ntest('t', () => { expect(formatTime(2)).toBe('2'); });\n";
        let fillers = |count: usize| -> Vec<String> {
            (0..count).map(|i| format!("\"tools/t{i:03}\"")).collect()
        };
        let long_exclusion = format!("\"!packages/c{}lock\"", "*".repeat(600));
        let cases: Vec<(String, Option<CoverageMatchTier>)> = vec![
            // Control: every glob read, 256 in all, no exclusion: a member.
            (
                [
                    vec!["\"packages/*\"".to_string(), "\"apps/*\"".to_string()],
                    fillers(254),
                ]
                .concat()
                .join(", "),
                Some(CoverageMatchTier::Medium),
            ),
            // Control: the exclusion read in full keeps `clock` out: weak.
            (
                "\"packages/*\", \"apps/*\", \"!packages/clock\"".to_string(),
                Some(CoverageMatchTier::Low),
            ),
            // The 257th glob is the exclusion: over the count limit.
            (
                [
                    vec!["\"packages/*\"".to_string(), "\"apps/*\"".to_string()],
                    fillers(254),
                    vec!["\"!packages/clock\"".to_string()],
                ]
                .concat()
                .join(", "),
                Some(CoverageMatchTier::Low),
            ),
            // The exclusion is longer than the length limit.
            (
                format!("\"packages/*\", \"apps/*\", {long_exclusion}"),
                Some(CoverageMatchTier::Low),
            ),
            // A non-string entry cannot be read.
            (
                "\"packages/*\", \"apps/*\", 42".to_string(),
                Some(CoverageMatchTier::Low),
            ),
        ];
        for (globs, expected) in cases {
            let root =
                format!("{{ \"name\": \"repo\", \"private\": true, \"workspaces\": [{globs}] }}\n");
            let signal = js_ts_pairing_signal(
                &[
                    ("package.json", root.as_str()),
                    (
                        "packages/clock/package.json",
                        "{ \"name\": \"clock-kit\", \"version\": \"1.0.0\" }\n",
                    ),
                    (
                        "apps/web/package.json",
                        "{ \"name\": \"web\", \"dependencies\": { \"clock-kit\": \"^1.0.0\" } }\n",
                    ),
                    (src, src_body),
                    (test, test_body),
                ],
                &[src, test],
            );
            let expected: Vec<_> = expected
                .map(|tier| js_ts_pair(src, test, tier))
                .into_iter()
                .collect();
            assert_eq!(
                signal.covered_files,
                expected,
                "{}",
                &globs[..globs.len().min(120)]
            );
        }
    }

    #[test]
    fn ts_pairing_regression_external_import_actual_never_unmocks_a_local_file() {
        let test = "tests/fs.test.ts";
        let src_body = "export async function readFile(p: string) { return p; }\n";
        for (src, import, manifest, actual, expected) in [
            (
                "src/fs/promises.ts",
                "../src/fs/promises",
                None,
                "fs/promises",
                None,
            ),
            (
                "src/fs/promises.ts",
                "../src/fs/promises",
                None,
                "node:fs/promises",
                None,
            ),
            (
                "src/lodash/debounce.ts",
                "../src/lodash/debounce",
                Some("{ \"name\": \"app\", \"dependencies\": { \"lodash\": \"^4.17.0\" } }\n"),
                "lodash/debounce",
                None,
            ),
            // Controls: a path alias, and the relative path itself, keep it.
            (
                "src/fs/promises.ts",
                "../src/fs/promises",
                None,
                "@/fs/promises",
                Some(CoverageMatchTier::Medium),
            ),
            (
                "src/fs/promises.ts",
                "../src/fs/promises",
                None,
                "../src/fs/promises",
                Some(CoverageMatchTier::Medium),
            ),
        ] {
            let body = format!(
                "import {{ vi, test, expect }} from \"vitest\";\nimport {{ readFile }} from \"{import}\";\nvi.mock(\"{import}\");\nawait vi.importActual(\"{actual}\");\ntest('t', async () => {{ expect(await readFile('a')).toBe('a'); }});\n"
            );
            let mut files = vec![(src, src_body), (test, body.as_str())];
            if let Some(manifest) = manifest {
                files.push(("package.json", manifest));
            }
            let signal = js_ts_pairing_signal(&files, &[src, test]);
            let expected: Vec<_> = expected
                .map(|tier| js_ts_pair(src, test, tier))
                .into_iter()
                .collect();
            assert_eq!(signal.covered_files, expected, "importActual {actual}");
        }
    }
}
