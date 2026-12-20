//! Coverage delta — cross-reference changed source with test files.

use super::common::{contains_token_match, is_non_code_file};
use crate::git::{Diff, FileChange, Repository};
use crate::owned_output::fs;
use crate::paths::normalize_path_display;
use crate::regression::tests::is_test_file;
use anyhow::Result;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as FmtWrite;
use std::path::Path;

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

/// Compute coverage signal from diffs — convenience wrapper for tests that do
/// not pass pre-generated patch slices (resolves per-file patches via libgit2).
#[cfg(test)]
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
    let mut cached_file_patches: HashMap<String, String> = HashMap::new();
    let mut cached_src_contents: HashMap<String, String> = HashMap::new();

    // Strategy 5 (import & Rust module/integration recovery):
    // content-backed matching for still-uncovered files.
    let mut used_import_recovery = false;
    let mut used_rust_integration_recovery = false;
    if repo_root.is_some() || repo.is_some() {
        let mut test_contents: HashMap<String, String> = HashMap::new();
        for test in &test_files {
            if let Some(c) = read_file(&test.path) {
                test_contents.insert(test.path.clone(), c);
            }
        }

        let mut cargo_crate_names: HashMap<String, Option<String>> = HashMap::new();
        let mut import_recovered: Vec<(&FileChange, &FileChange, CoverageMatchTier)> = Vec::new();
        for src in &uncovered {
            if let Some((test, tier)) = find_test_by_import(src, &test_files, &test_contents) {
                import_recovered.push((*src, test, tier));
                continue;
            }
            if src.path.ends_with(".rs") {
                if !cached_src_contents.contains_key(&src.path)
                    && let Some(content) = read_file(&src.path)
                {
                    cached_src_contents.insert(src.path.clone(), content);
                }
                let file_patch = resolve_rust_file_patch(
                    &src.path,
                    &patch_slices,
                    repo,
                    base_commit,
                    target_commit,
                    &mut cached_file_patches,
                );
                let src_content = cached_src_contents.get(&src.path).map(String::as_str);
                if let Some((test, tier, is_integration)) = find_rust_module_or_integration_test(
                    src,
                    &test_files,
                    &test_contents,
                    src_content,
                    file_patch.as_deref(),
                    &read_file,
                    &mut cargo_crate_names,
                ) {
                    if is_integration {
                        used_rust_integration_recovery = true;
                    }
                    import_recovered.push((*src, test, tier));
                }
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

    // Strategy 6 (hunk-aware inline-test recovery): a changed `.rs` source file
    // is counted as inline-tested ONLY when the diff actually adds substantive
    // code inside an inline `#[cfg(test)]` test module (containing real `#[test]`
    // functions) or a standalone `#[test]` function. Untouched pre-existing
    // `#[cfg(test)]` modules MUST NOT inflate coverage when only production code
    // changed.
    let mut inline_tested_paths: Vec<String> = Vec::new();
    let mut inline_tests_checked = false;
    let has_patch_source = !patch_slices.is_empty()
        || (repo.is_some() && base_commit.is_some() && target_commit.is_some());
    if repo_root.is_some() || repo.is_some() || !patch_slices.is_empty() {
        let mut inline_set: HashSet<&str> = HashSet::new();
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

            let recovered = if has_patch_source {
                let file_patch = resolve_rust_file_patch(
                    &src.path,
                    &patch_slices,
                    repo,
                    base_commit,
                    target_commit,
                    &mut cached_file_patches,
                );
                if let Some(patch_ref) = file_patch.as_deref() {
                    inline_tests_checked = true;
                    rust_inline_test_hunk_changed(&src.path, &[patch_ref], head_content)
                } else if src.status == crate::git::FileStatus::Added {
                    if let Some(content) = head_content {
                        inline_tests_checked = true;
                        has_inline_rust_tests(content)
                    } else {
                        false
                    }
                } else if !patch_slices.is_empty() {
                    inline_tests_checked = true;
                    rust_inline_test_hunk_changed(&src.path, &patch_slices, head_content)
                } else {
                    false
                }
            } else if src.status == crate::git::FileStatus::Added {
                if let Some(content) = head_content {
                    inline_tests_checked = true;
                    has_inline_rust_tests(content)
                } else {
                    false
                }
            } else {
                // Without patch hunks we cannot tell whether an existing inline
                // test module was touched — fail closed instead of inflating.
                false
            };

            if recovered {
                inline_set.insert(src.path.as_str());
                inline_tested_paths.push(src.path.clone());
            }
        }
        if !inline_set.is_empty() {
            uncovered.retain(|s| !inline_set.contains(s.path.as_str()));
        }
        // When there were no remaining uncovered `.rs` files to check, we still
        // checked inline tests if we had content + patch capability.
        if uncovered.iter().all(|s| !s.path.ends_with(".rs"))
            && (repo_root.is_some() || repo.is_some())
            && has_patch_source
        {
            inline_tests_checked = true;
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
    if used_rust_integration_recovery {
        limitations.push(
            "Rust integration test pairing links crate/symbol references heuristically and does not prove full execution coverage",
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
    !find_rust_inline_test_regions(content).0.is_empty()
}

/// Resolve unified diff text for a single Rust file from pre-collected patches
/// or directly via libgit2 when commit IDs are available.
fn resolve_rust_file_patch(
    file_path: &str,
    patch_slices: &[&str],
    repo: Option<&Repository>,
    base_commit: Option<&str>,
    target_commit: Option<&str>,
    cache: &mut HashMap<String, String>,
) -> Option<String> {
    if let Some(cached) = cache.get(file_path) {
        return Some(cached.clone());
    }
    if !patch_slices.is_empty() {
        let extracted = extract_file_patch(file_path, patch_slices);
        if !extracted.is_empty() {
            cache.insert(file_path.to_string(), extracted.clone());
            return Some(extracted);
        }
        return None;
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

fn extract_file_patch(file_path: &str, patch_slices: &[&str]) -> String {
    let mut out = String::new();
    for patch in patch_slices {
        let mut in_file = false;
        for line in patch.lines() {
            if line.starts_with("diff --git ") {
                in_file = false;
                continue;
            }
            if line.starts_with("+++ ") {
                in_file = patch_header_matches_path(line, file_path);
                if in_file {
                    out.push_str(line);
                    out.push('\n');
                }
                continue;
            }
            if in_file {
                out.push_str(line);
                out.push('\n');
            }
        }
    }
    out
}

/// Match a unified diff `+++ ` target header against a repo-relative `file_path`.
/// Supports standard `b/` prefixes, `diff.mnemonicPrefix = true` (`c/`, `i/`, `w/`, `o/`),
/// `diff.noprefix = true`, quoted paths, and optional tab-separated timestamps.
fn patch_header_matches_path(line: &str, file_path: &str) -> bool {
    let Some(raw) = line.strip_prefix("+++ ") else {
        return false;
    };
    let rest = raw.split('\t').next().unwrap_or(raw).trim_end_matches('\r');
    if rest == "/dev/null" {
        return false;
    }
    let unquoted = rest
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(rest);
    if unquoted == file_path {
        return true;
    }
    matches!(
        unquoted.get(..2),
        Some("b/" | "c/" | "i/" | "w/" | "o/" | "a/")
    ) && &unquoted[2..] == file_path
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

fn parse_hunk_new_start(line: &str) -> Option<usize> {
    let after_at = line.strip_prefix("@@ ")?;
    let plus_part = after_at
        .split_whitespace()
        .find(|tok| tok.starts_with('+'))?;
    let start_str = plus_part.trim_start_matches('+').split(',').next()?;
    start_str.parse::<usize>().ok()
}

/// Extract `(new_file_line_number, line_without_leading_plus)` for every added
/// line belonging to `file_path` across the supplied unified diffs.
/// Context lines (`' '`) and removed lines (`'-'`) are never returned.
fn added_lines_for_file<'a>(file_path: &str, patch_texts: &[&'a str]) -> Vec<(usize, &'a str)> {
    let mut added = Vec::new();
    for patch in patch_texts {
        let mut in_file = false;
        let mut current_new_line: Option<usize> = None;
        for line in patch.lines() {
            if line.starts_with("diff --git ") {
                in_file = false;
                current_new_line = None;
                continue;
            }
            if line.starts_with("+++ ") {
                in_file = patch_header_matches_path(line, file_path);
                current_new_line = None;
                continue;
            }
            if is_diff_metadata_header(line) {
                current_new_line = None;
                continue;
            }
            if !in_file {
                continue;
            }
            if line.starts_with("@@ ") {
                current_new_line = parse_hunk_new_start(line);
                continue;
            }
            if let Some(ln) = current_new_line {
                if let Some(content) = line.strip_prefix('+') {
                    added.push((ln, content));
                    current_new_line = Some(ln + 1);
                } else if line.starts_with('-') || line.starts_with('\\') {
                    // Deletions and "\ No newline at end of file" do not advance new-file line numbers.
                } else {
                    // Context line (`' '`, blank context `""`, or context whose leading space was trimmed).
                    current_new_line = Some(ln + 1);
                }
            }
        }
    }
    added
}

/// Check if a Rust code line (with comments/strings stripped) carries a `#[cfg(test)]`
/// or `#[cfg(all(test, ...))]` / `#[cfg(any(test, ...))]` attribute.
fn is_cfg_test_attribute(code_line: &str) -> bool {
    let compact: String = code_line.chars().filter(|c| !c.is_whitespace()).collect();
    if !compact.contains("#[cfg(") {
        return false;
    }
    if compact.contains("#[cfg(test)]") {
        return true;
    }
    if let Some(start) = compact.find("#[cfg(") {
        let rest = &compact[start + 6..];
        if let Some(end) = rest.find(")]") {
            let expr = &rest[..end];
            return contains_token_match(expr, "test");
        }
    }
    false
}

/// Check if a Rust code line carries an actual test attribute such as `#[test]`,
/// `#[tokio::test]`, `#[async_std::test]`, `#[rstest]`, `#[test_case(...)]`,
/// `#[proptest]`, or `#[wasm_bindgen_test]`. Never matches `#[cfg(test)]`.
pub(crate) fn is_rust_test_attribute(code_line: &str) -> bool {
    let mut rest = code_line;
    while let Some(idx) = rest.find("#[") {
        let after = &rest[idx + 2..];
        let trimmed = after.trim_start();
        let attr_path: String = trimmed
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == ':')
            .collect();
        let lower = attr_path.as_str();
        let is_test = lower == "test"
            || lower.ends_with("::test")
            || lower == "rstest"
            || lower.ends_with("::rstest")
            || lower == "test_case"
            || lower.ends_with("::test_case")
            || lower == "proptest"
            || lower.ends_with("::proptest")
            || lower == "wasm_bindgen_test"
            || lower.ends_with("::wasm_bindgen_test");
        if is_test {
            return true;
        }
        rest = after;
    }
    false
}

fn is_substantive_rust_code_line(raw: &str) -> bool {
    let trimmed = raw.trim();
    !trimmed.is_empty() && !trimmed.starts_with("//")
}

/// Strip Rust comments and string/char literals from one source line while
/// preserving multi-line block-comment and raw-string lexer state.
fn strip_rust_comments_and_strings(
    line: &str,
    block_comment_depth: &mut usize,
    in_string: &mut bool,
    raw_string_hashes: &mut Option<usize>,
) -> String {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;

    while i < bytes.len() {
        if *block_comment_depth > 0 {
            if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                *block_comment_depth += 1;
                i += 2;
            } else if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                *block_comment_depth -= 1;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }

        if let Some(hashes) = *raw_string_hashes {
            if bytes[i] == b'"' {
                let mut count = 0;
                while i + 1 + count < bytes.len() && count < hashes && bytes[i + 1 + count] == b'#'
                {
                    count += 1;
                }
                if count == hashes {
                    *raw_string_hashes = None;
                    i += 1 + hashes;
                    continue;
                }
            }
            i += 1;
            continue;
        }

        if *in_string {
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                i += 2;
            } else if bytes[i] == b'"' {
                *in_string = false;
                i += 1;
            } else {
                i += 1;
            }
            continue;
        }

        // Line comment
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            break;
        }
        // Block comment start
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            *block_comment_depth += 1;
            i += 2;
            continue;
        }
        // Raw string start: r"...", r#"..."#, br#"..."#, cr#"..."#
        let is_raw_prefix = (bytes[i] == b'r'
            && (i == 0
                || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_')
                || (i >= 1
                    && (bytes[i - 1] == b'b' || bytes[i - 1] == b'c')
                    && (i == 1
                        || !(bytes[i - 2].is_ascii_alphanumeric() || bytes[i - 2] == b'_')))))
            && i + 1 < bytes.len();
        if is_raw_prefix {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j] == b'#' {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'"' {
                *raw_string_hashes = Some(j - (i + 1));
                i = j + 1;
                continue;
            }
        }
        // Regular string literal
        if bytes[i] == b'"' {
            *in_string = true;
            i += 1;
            continue;
        }
        // Char literal (avoid lifetimes like `'a` or `'static`)
        if bytes[i] == b'\'' {
            if i + 2 < bytes.len() && bytes[i + 1] != b'\\' && bytes[i + 2] == b'\'' {
                i += 3;
                continue;
            }
            if i + 3 < bytes.len() && bytes[i + 1] == b'\\' && bytes[i + 3] == b'\'' {
                i += 4;
                continue;
            }
        }

        let ch = line[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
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
/// along with the set of 1-indexed lines that carry non-comment Rust tokens:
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

    let mut block_comment_depth = 0usize;
    let mut in_string = false;
    let mut raw_string_hashes: Option<usize> = None;
    let mut brace_depth = 0usize;
    let mut attr_bracket_depth = 0usize;

    for (idx, raw_line) in content.lines().enumerate() {
        let line_no = idx + 1;
        let code = strip_rust_comments_and_strings(
            raw_line,
            &mut block_comment_depth,
            &mut in_string,
            &mut raw_string_hashes,
        );
        let trimmed = code.trim();
        if !trimmed.is_empty() {
            substantive_lines.insert(line_no);
        }
        let depth_before = brace_depth;
        let in_multiline_attr = attr_bracket_depth > 0;

        let line_has_cfg_test = is_cfg_test_attribute(trimmed);
        let line_has_test_attr = is_rust_test_attribute(trimmed);

        if line_has_cfg_test && pending_cfg_test.is_none() {
            pending_cfg_test = Some(line_no);
        }

        if line_has_test_attr {
            for frame in &mut mod_frames {
                frame.has_test_attr = true;
            }
            if mod_frames.is_empty() && pending_test_fn.is_none() {
                pending_test_fn = Some(pending_cfg_test.unwrap_or(line_no));
            }
        }

        if !trimmed.is_empty() {
            if let Some(cfg_start) = pending_cfg_test {
                if line_declares_inline_mod(trimmed, false) {
                    mod_frames.push(ModFrame {
                        start_line: cfg_start,
                        open_depth: depth_before,
                        has_test_attr: line_has_test_attr,
                        awaiting_open_brace: !trimmed.contains('{'),
                    });
                    pending_cfg_test = None;
                } else if !in_multiline_attr
                    && !trimmed.starts_with("#[")
                    && !line_has_test_attr
                    && (trimmed.contains(';') || !trimmed.starts_with("pub"))
                {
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

        let mut chars = trimmed.chars().peekable();
        while let Some(ch) = chars.next() {
            match ch {
                '#' if chars.peek() == Some(&'[') => {
                    chars.next();
                    attr_bracket_depth += 1;
                }
                '[' if attr_bracket_depth > 0 => {
                    attr_bracket_depth += 1;
                }
                ']' if attr_bracket_depth > 0 => {
                    attr_bracket_depth -= 1;
                }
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
/// - When `head_content` is `None` (patch-only fallback), requires an added (`+`)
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
        return added.iter().any(|(line_no, text)| {
            is_substantive_rust_code_line(text)
                && substantive_lines.contains(line_no)
                && regions.iter().any(|range| range.contains(line_no))
        });
    }

    added
        .iter()
        .any(|(_, text)| is_substantive_rust_code_line(text) && is_rust_test_attribute(text.trim()))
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
    let mut block_comment_depth = 0usize;
    let mut in_string = false;
    let mut raw_string_hashes: Option<usize> = None;

    for raw in source.lines() {
        let code = strip_rust_comments_and_strings(
            raw,
            &mut block_comment_depth,
            &mut in_string,
            &mut raw_string_hashes,
        );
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
    let mut section = "";
    let mut package_name: Option<String> = None;
    let mut lib_name: Option<String> = None;

    for raw in cargo_toml.lines() {
        let trimmed = raw.split('#').next().unwrap_or("").trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            section = trimmed;
            continue;
        }
        if let Some((key, val)) = trimmed.split_once('=')
            && key.trim() == "name"
        {
            let cleaned = val.trim().trim_matches('"').trim_matches('\'');
            if !cleaned.is_empty() {
                let ident = cleaned.replace('-', "_");
                if section == "[lib]" {
                    lib_name = Some(ident);
                } else if section == "[package]" && package_name.is_none() {
                    package_name = Some(ident);
                }
            }
        }
    }
    lib_name.or(package_name)
}

fn rust_source_declares_tests_mod(src_content: &str) -> bool {
    let mut block_comment_depth = 0usize;
    let mut in_string = false;
    let mut raw_string_hashes: Option<usize> = None;
    for raw in src_content.lines() {
        let code = strip_rust_comments_and_strings(
            raw,
            &mut block_comment_depth,
            &mut in_string,
            &mut raw_string_hashes,
        );
        let trimmed = code.trim();
        if trimmed.contains("mod tests;")
            || trimmed.contains("mod tests ")
            || trimmed.contains("mod tests{")
        {
            return true;
        }
    }
    false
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
    test_contents: &HashMap<String, String>,
    src_content: Option<&str>,
    src_patch: Option<&str>,
    read_file: &dyn Fn(&str) -> Option<String>,
    cargo_crate_names: &mut HashMap<String, Option<String>>,
) -> Option<(&'a FileChange, CoverageMatchTier, bool)> {
    let src_path = Path::new(&source.path);
    let src_basename = src_path.file_name().and_then(|s| s.to_str()).unwrap_or("");
    let src_parent = src_path.parent().and_then(|p| p.to_str()).unwrap_or("");

    // Collect symbols touched in this file's added hunks plus declared symbols in HEAD
    // (deduplicated) so edits to internal helpers still link through the file's public items.
    let mut src_symbols = Vec::new();
    let mut seen_symbols = HashSet::new();
    if let Some(patch) = src_patch {
        let added_text: String = added_lines_for_file(&source.path, &[patch])
            .into_iter()
            .map(|(_, line)| line)
            .collect::<Vec<_>>()
            .join("\n");
        for sym in extract_rust_declared_symbols(&added_text) {
            if seen_symbols.insert(sym.clone()) {
                src_symbols.push(sym);
            }
        }
    }
    if let Some(content) = src_content {
        for sym in extract_rust_declared_symbols(content) {
            if seen_symbols.insert(sym.clone()) {
                src_symbols.push(sym);
            }
        }
    }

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
            let Some(test_body) = test_contents.get(&test.path) else {
                continue;
            };
            let imports_owning_module =
                test_body.contains("crate::") || test_body.contains("super::");
            if !imports_owning_module {
                continue;
            }
            let mentions_src_symbol = src_symbols
                .iter()
                .any(|sym| contains_token_match(test_body, sym));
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
    let extern_crate = format!("extern crate {crate_ident}");
    for test in test_files {
        if !test.path.ends_with(".rs") {
            continue;
        }
        if rust_crate_root_for_integration_test(&test.path) != Some(crate_root) {
            continue;
        }
        let Some(test_body) = test_contents.get(&test.path) else {
            continue;
        };
        if !test_body.contains(&crate_use_prefix) && !test_body.contains(&extern_crate) {
            continue;
        }
        if src_symbols
            .iter()
            .any(|sym| contains_token_match(test_body, sym))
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

/// Find a test file that corresponds to a given source file.
///
/// Matching strategies (in order):
/// 1. Exact stem match: `foo.rs` <-> `foo_test.rs` / `test_foo.rs` / `foo.test.ts`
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

/// Szybka fizyczna sondażówka dyskowa poszukująca sierocych testów dla porzuconych plików źródłowych
fn find_ghost_test_on_disk(source_path: &str, repo_root: &Path) -> Option<String> {
    let path = Path::new(source_path);
    let stem = path.file_stem()?.to_str()?;
    let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
    let parent = path.parent().and_then(|p| p.to_str()).unwrap_or("");

    let mut candidates = Vec::new();

    if ext == "rs" {
        if !parent.is_empty() {
            candidates.push(format!("{}/{}_test.rs", parent, stem));
            candidates.push(format!("{}/test_{}.rs", parent, stem));
            candidates.push(format!("{}/tests/{}.rs", parent, stem));
            let tests_dir = parent.replace("src", "tests");
            if tests_dir != parent {
                candidates.push(format!("{}/{}.rs", tests_dir, stem));
            }
        }
        candidates.push(format!("tests/{}.rs", stem));
    } else if matches!(ext, "ts" | "tsx" | "js" | "jsx" | "py") {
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

    candidates
        .into_iter()
        .find(|cand| repo_root.join(cand).exists())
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
            mock_file_change("tools/setup_hooks.sh", FileStatus::Added, 20, 0),
            mock_file_change("README.md", FileStatus::Modified, 8, 1),
        ]);

        let signal = compute_coverage_signal(&[diff], None, None);
        assert_eq!(signal.total_source_files, 1);
        assert_eq!(signal.covered_count, 1);
        assert_eq!(signal.non_code_count, 4);
        assert_eq!(signal.coverage_pct, Some(100));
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
}
