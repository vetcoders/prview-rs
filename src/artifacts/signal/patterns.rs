//! Pattern scan — detect risky patterns in added lines.

use super::common::parse_patch_new_start;
use crate::git::{Diff, Repository};
use crate::owned_output::fs;
use crate::regression::tests::is_test_file;
use crate::rust_source::SourceScanner;
use anyhow::Result;
use std::collections::HashSet;
use std::path::Path;

/// A pattern match found in a diff patch.
#[derive(Debug, Clone, serde::Serialize)]
pub struct PatternHit {
    pub file: String,
    pub line: usize,
    pub pattern: &'static str,
    pub context: String,
    pub test_code: bool,
    /// `println!`/`print!`/`eprintln!` hits in CLI binary entry points are
    /// intended user-facing output, not debug leftovers. Such hits are flagged
    /// here and kept out of the alarming prod count (P2-05).
    pub cli_intended: bool,
}

/// Heuristic: is `path` a CLI binary entry point where `println!`/`print!` is
/// intended user-facing output rather than a debug leftover?
///
/// Deliberately a small, conservative allowlist of common entry/output modules
/// — not a full call-graph analysis.
fn is_cli_entry_point(path: &str) -> bool {
    let norm = path.trim_start_matches("./");
    matches!(
        norm,
        "src/main.rs" | "src/cli/mod.rs" | "src/cli.rs" | "src/output/mod.rs" | "src/output.rs"
    ) || norm.ends_with("/src/main.rs")
}

/// True if `c` can be part of an identifier in one of the scanned languages.
///
/// Deliberately the UNION across languages rather than ASCII only: `$` forms
/// identifiers in JavaScript/TypeScript (and is the metavariable sigil in Rust
/// macros), and every scanned language admits non-ASCII letters and digits.
/// Reading either as a word boundary reported `const $TODO = false` and an
/// identifier abutting a Unicode letter as TODO markers — inflating `prod_hits`
/// and the risk score with the very false positives bounded matching exists to
/// exclude.
///
/// Known and deliberate boundary: `char::is_alphanumeric` is the Unicode
/// Alphabetic + Numeric property, which excludes most combining marks (`U+0301`
/// and friends), while every scanned language admits them as identifier
/// continuations. `TODO` followed by a bare combining mark therefore still reads
/// as a standalone marker. Closing that needs an `XID_Continue` table — a new
/// dependency or a hand-rolled range set — and the case is not observable: a
/// 33.4M-line sample (crates.io, npm, site-packages) holds 181k combining marks
/// and NOT ONE of them adjacent to a `TODO`/`FIXME`/`HACK`/`XXX` occurrence.
/// The residual error also points at reporting a false marker, not at hiding a
/// real one.
fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// Match `needle` inside `haystack` respecting word boundaries.
///
/// EACH side is checked only where the needle itself has an identifier edge,
/// because that is the only side on which a longer identifier can swallow it:
///
/// - `"todo!("` ends in `(`, so it is already right-bounded and no trailing
///   check applies — but it STARTS with `t`, so `mytodo!(…)` must not match.
/// - `".unwrap()"` starts with `.`, so no leading check applies — requiring one
///   would reject `value.unwrap()`, which is every real occurrence.
/// - `"TODO"` has identifier edges on both sides, so both are checked.
///
/// Deriving the rule from the needle rather than from a "is it a plain word"
/// test is what lets a punctuated needle be bounded on its one identifier side:
/// gating the whole helper on plain words left `todo!(`, `dbg!(` and
/// `println!(` on raw substring matching, so `mytodo!(…)` was reported as a
/// TODO marker.
///
/// Prevents substring false positives like `XXX` matching inside
/// `mktemp fooXXXXXX`, or `TODO` matching inside `TODOS`/`todos_list`.
fn contains_word_bounded(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let needs_left_boundary = needle.chars().next().is_some_and(is_word_char);
    let needs_right_boundary = needle.chars().next_back().is_some_and(is_word_char);

    let mut search_from = 0;
    while let Some(rel) = haystack[search_from..].find(needle) {
        let start = search_from + rel;
        let end = start + needle.len();

        // Boundaries are read per CHARACTER, not per byte: the byte before a
        // non-ASCII letter is a UTF-8 continuation byte, which is not
        // alphanumeric and used to read as a boundary.
        let left_ok = !needs_left_boundary
            || !haystack[..start]
                .chars()
                .next_back()
                .is_some_and(is_word_char);
        let right_ok =
            !needs_right_boundary || !haystack[end..].chars().next().is_some_and(is_word_char);

        if left_ok && right_ok {
            return true;
        }
        search_from = start + 1;
    }
    false
}

/// Patterns to scan for in added lines of patches.
///
/// Every needle is matched with [`contains_word_bounded`], which bounds each
/// side only where the needle has an identifier edge. The `eprint` family is
/// listed explicitly because it used to be caught by accident: `eprintln!(`
/// CONTAINS `println!(`, so raw substring matching reported it while also
/// reporting `myprintln!(`. Bounding the needle ends both, and the family it
/// was catching for real is named here instead.
const SCAN_PATTERNS: &[(&str, &[&str])] = &[
    ("unwrap", &[".unwrap()"]),
    (
        "println",
        &["println!(", "print!(", "eprintln!(", "eprint!("],
    ),
    ("dbg", &["dbg!("]),
    ("todo", &["todo!(", "TODO", "FIXME", "HACK", "XXX"]),
    (
        "ts-ignore",
        &["@ts-ignore", "@ts-expect-error", "@ts-nocheck"],
    ),
    ("eslint-disable", &["eslint-disable", "// eslint-disable"]),
    (
        "console",
        &["console.log(", "console.error(", "console.warn("],
    ),
    ("bare-catch", &["catch {", "catch()", ".catch(() =>"]),
    ("unsafe", &["unsafe {", "unsafe fn"]),
    ("allow-lint", &["#[allow(", "#![allow("]),
    ("type-cast", &["as unknown as", "as any"]),
];

/// Find the 1-indexed line of the macro name, even if `!` or the delimiter
/// appears later. Work on the whole target so lexical state survives hunk gaps.
fn rust_panic_lines(content: &str) -> HashSet<usize> {
    let mut scanner = SourceScanner::default();
    let mut code = String::with_capacity(content.len());
    for line in content.lines() {
        code.push_str(&scanner.code_for_tokens(line));
        code.push('\n');
    }

    let mut hits = HashSet::new();
    let mut line = 1;
    let mut previous_hit = 0;
    for (start, name) in code.match_indices("panic") {
        if code[..start].chars().next_back().is_some_and(is_word_char) {
            continue;
        }
        let Some(after_bang) = code[start + name.len()..].trim_start().strip_prefix('!') else {
            continue;
        };
        if matches!(
            after_bang.trim_start().as_bytes().first(),
            Some(b'(' | b'[' | b'{')
        ) {
            line += code.as_bytes()[previous_hit..start]
                .iter()
                .filter(|&&byte| byte == b'\n')
                .count();
            hits.insert(line);
            previous_hit = start;
        }
    }
    hits
}

/// Strip leading outer attributes (`#[...]`) from `code`.
fn strip_leading_attrs(mut code: &str) -> &str {
    loop {
        code = code.trim_start();
        let Some(rest) = code.strip_prefix("#[") else {
            return code;
        };
        let mut depth = 1usize;
        let mut end = None;
        for (idx, ch) in rest.char_indices() {
            match ch {
                '[' => depth += 1,
                ']' => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(idx + ch.len_utf8());
                        break;
                    }
                }
                _ => {}
            }
        }
        let Some(end) = end else {
            return code;
        };
        code = &rest[end..];
    }
}

/// If `code` begins with `keyword` followed by whitespace, return the remaining
/// trimmed tail.
fn strip_keyword<'a>(code: &'a str, keyword: &str) -> Option<&'a str> {
    let rest = code.strip_prefix(keyword)?;
    rest.chars().next().filter(|ch| ch.is_whitespace())?;
    Some(rest.trim_start())
}

/// Whether `code` begins a `#[cfg(test)]` item whose boundary is `;`, rather
/// than a body-opening `{`. Braces in grouped imports and const expressions
/// are syntax inside that item, not the start of a test block.
fn is_cfg_test_semicolon_item(code: &str) -> bool {
    let mut item = strip_leading_attrs(code);
    if let Some(after_pub) = item.strip_prefix("pub")
        && after_pub
            .chars()
            .next()
            .is_some_and(|ch| ch.is_whitespace() || ch == '(')
    {
        item = after_pub.trim_start();
        if let Some(after_visibility) = item.strip_prefix('(').and_then(|rest| rest.split_once(')'))
        {
            item = after_visibility.1.trim_start();
        }
    }

    strip_keyword(item, "use").is_some()
        || strip_keyword(item, "static").is_some()
        || strip_keyword(item, "type").is_some()
        || strip_keyword(item, "const").is_some_and(|rest| {
            strip_keyword(rest, "fn").is_none() && strip_keyword(rest, "unsafe").is_none()
        })
        || strip_keyword(item, "extern").is_some_and(|rest| strip_keyword(rest, "crate").is_some())
}

struct CfgTestSemicolonItem {
    base_brace_depth: i32,
    paren_depth: u32,
    bracket_depth: u32,
}

/// Build a set of 1-indexed line numbers that fall inside Rust test items.
///
/// Used by `generate_pattern_scan` to correctly classify additions inside
/// pre-existing test modules, even when the `#[cfg(test)]` annotation is
/// outside the patch hunk.
fn build_test_line_set(content: &str) -> HashSet<usize> {
    let mut scanner = SourceScanner::default();
    let mut test_lines = HashSet::new();
    let mut in_test_block = false;
    let mut in_test_fn = false;
    let mut pending_cfg_test = false;
    let mut pending_cfg_test_semicolon: Option<CfgTestSemicolonItem> = None;
    let mut pending_test_fn = false;
    let mut brace_depth: i32 = 0;
    let mut test_block_start: i32 = 0;
    let mut test_fn_start: i32 = 0;

    for (idx, line) in content.lines().enumerate() {
        let code = scanner.code_for_tokens(line);
        let trimmed = code.trim();
        let mut is_test_line = in_test_block || in_test_fn || pending_cfg_test_semicolon.is_some();

        if !is_test_line && trimmed.contains("#[cfg(test)]") {
            pending_cfg_test = true;
        }

        if !is_test_line
            && (trimmed.starts_with("#[test]")
                || trimmed.contains("::test]")
                || trimmed.starts_with("#[should_panic]")
                || trimmed.starts_with("#[should_panic(")
                || trimmed.starts_with("#[should_panic ="))
        {
            pending_test_fn = true;
        }

        if pending_cfg_test
            && pending_cfg_test_semicolon.is_none()
            && is_cfg_test_semicolon_item(trimmed)
        {
            // `#[cfg(test)] use std::{...};` and `const X: _ = {...};` can
            // contain braces before their semicolon. They are test-only items,
            // but they must not turn the next production body into a test block.
            pending_cfg_test_semicolon = Some(CfgTestSemicolonItem {
                base_brace_depth: brace_depth,
                paren_depth: 0,
                bracket_depth: 0,
            });
            pending_cfg_test = false;
            is_test_line = true;
        }

        for ch in trimmed.chars() {
            match ch {
                '{' => {
                    brace_depth += 1;
                    if pending_cfg_test_semicolon.is_none() {
                        if pending_cfg_test {
                            in_test_block = true;
                            test_block_start = brace_depth;
                            pending_cfg_test = false;
                        }
                        if pending_test_fn {
                            in_test_fn = true;
                            test_fn_start = brace_depth;
                            pending_test_fn = false;
                        }
                        is_test_line |= in_test_block || in_test_fn;
                    }
                }
                '}' => {
                    brace_depth -= 1;
                    if in_test_block && brace_depth < test_block_start {
                        in_test_block = false;
                    }
                    if in_test_fn && brace_depth < test_fn_start {
                        in_test_fn = false;
                    }
                }
                '(' => {
                    if let Some(item) = pending_cfg_test_semicolon.as_mut() {
                        item.paren_depth += 1;
                    }
                }
                ')' => {
                    if let Some(item) = pending_cfg_test_semicolon.as_mut() {
                        item.paren_depth = item.paren_depth.saturating_sub(1);
                    }
                }
                '[' => {
                    if let Some(item) = pending_cfg_test_semicolon.as_mut() {
                        item.bracket_depth += 1;
                    }
                }
                ']' => {
                    if let Some(item) = pending_cfg_test_semicolon.as_mut() {
                        item.bracket_depth = item.bracket_depth.saturating_sub(1);
                    }
                }
                ';' => {
                    if let Some(item) = &pending_cfg_test_semicolon
                        && brace_depth <= item.base_brace_depth
                        && item.paren_depth == 0
                        && item.bracket_depth == 0
                    {
                        pending_cfg_test_semicolon = None;
                    }
                }
                _ => {}
            }
        }

        // A bodyless module declaration must not mark the next item as a test.
        if pending_cfg_test && trimmed.ends_with(';') && trimmed.contains("mod ") {
            pending_cfg_test = false;
        }
        if is_test_line {
            test_lines.insert(idx + 1); // 1-indexed to match hunk header line numbers
        }
    }

    test_lines
}

/// Scan diff patches for risky patterns in added lines.
/// Returns hits grouped by pattern type.
pub fn generate_pattern_scan(dir: &Path, diffs: &[Diff], repo: &Repository) -> Result<()> {
    let mut hits: Vec<PatternHit> = Vec::new();

    for diff in diffs {
        for file in &diff.files {
            // Skip non-code files (docs, changelogs, config) — they inflate pattern counts
            let path_lower = file.path.to_lowercase();
            if path_lower.ends_with(".md")
                || path_lower.ends_with(".txt")
                || path_lower.ends_with(".yml")
                || path_lower.ends_with(".yaml")
                || path_lower.ends_with(".json")
                || path_lower.ends_with(".toml")
                || path_lower.starts_with("docs/")
                || path_lower.starts_with(".github/")
            {
                continue;
            }

            let patch =
                match repo.file_diff(&diff.base_commit_id, &diff.target_commit_id, &file.path) {
                    Ok(p) => p,
                    Err(_) => continue,
                };

            // Skip binary files (git marks them with "Binary files differ")
            if patch.starts_with("Binary files") || patch.contains("\0") {
                continue;
            }

            // Build test-line set from the FULL file at the target commit.
            // This correctly classifies additions inside pre-existing #[cfg(test)]
            // modules, even when the #[cfg(test)] line itself is outside the hunk.
            let file_is_test = is_test_file(&file.path);
            let file_is_entry_point = is_cli_entry_point(&file.path);
            let is_rs = Path::new(&file.path)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("rs"));
            let rust_source = is_rs
                .then(|| repo.file_at_commit(&diff.target_commit_id, &file.path).ok())
                .flatten();
            let test_lines = rust_source
                .as_deref()
                .filter(|_| !file_is_test)
                .map(build_test_line_set)
                .unwrap_or_default();
            let panic_lines = rust_source
                .as_deref()
                .map(rust_panic_lines)
                .unwrap_or_default();
            let rust_type_cast_lines = rust_source
                .as_deref()
                .map(super::patterns_rust::build_rust_type_cast_lines);
            let mut target_line: Option<usize> = None;

            for line in patch.lines() {
                if let Some(start) = parse_patch_new_start(line) {
                    target_line = Some(start.saturating_sub(1));
                    continue;
                }

                let is_added = line.starts_with('+') && !line.starts_with("+++");
                let is_removed = line.starts_with('-') && !line.starts_with("---");
                let is_context = line.starts_with(' ');

                if line.starts_with("diff ")
                    || line.starts_with("index ")
                    || line.starts_with("---")
                    || line.starts_with("+++")
                    || line.starts_with('\\')
                {
                    continue;
                }
                if is_removed {
                    continue;
                }

                if is_added || is_context {
                    target_line = Some(target_line.unwrap_or(0) + 1);
                }

                if !is_added {
                    continue;
                }

                let content = &line[1..];

                let line_no = target_line.unwrap_or(0);
                let is_test_code = file_is_test || test_lines.contains(&line_no);

                let raw_pattern = SCAN_PATTERNS.iter().find_map(|&(name, needles)| {
                    let matched = match (name, &rust_type_cast_lines) {
                        ("type-cast", Some(cast_lines)) => cast_lines.contains(&line_no),
                        _ => needles
                            .iter()
                            .any(|needle| contains_word_bounded(content, needle)),
                    };
                    matched.then_some(name)
                });
                // Preserve one hit per line, with unwrap first and panic second.
                let pattern = match raw_pattern {
                    Some("unwrap") => raw_pattern,
                    _ if panic_lines.contains(&line_no) => Some("panic"),
                    _ => raw_pattern,
                };
                if let Some(pattern) = pattern {
                    // Output macros in CLI entry points are user-facing (P2-05).
                    let cli_intended = pattern == "println" && file_is_entry_point && !is_test_code;
                    hits.push(PatternHit {
                        file: file.path.clone(),
                        line: line_no,
                        pattern,
                        context: content.trim().chars().take(120).collect(),
                        test_code: is_test_code,
                        cli_intended,
                    });
                }
            }
        }
    }

    if hits.is_empty() {
        return Ok(());
    }

    // Aggregate by pattern
    let mut by_pattern: std::collections::BTreeMap<&str, Vec<&PatternHit>> =
        std::collections::BTreeMap::new();
    for hit in &hits {
        by_pattern.entry(hit.pattern).or_default().push(hit);
    }

    // `prod_hits` excludes both test code and CLI-intended output so the count
    // reflects genuine debug-leftover risk (P2-05).
    let prod_hits: usize = hits
        .iter()
        .filter(|h| !h.test_code && !h.cli_intended)
        .count();
    let test_hits: usize = hits.iter().filter(|h| h.test_code).count();
    let cli_intended_hits: usize = hits.iter().filter(|h| h.cli_intended).count();

    let pattern_entries: Vec<serde_json::Value> = by_pattern
        .iter()
        .map(|(k, v)| {
            let prod = v.iter().filter(|h| !h.test_code && !h.cli_intended).count();
            let test = v.iter().filter(|h| h.test_code).count();
            let cli_intended = v.iter().filter(|h| h.cli_intended).count();
            // All files where this pattern appears (prod + test), so `files` is
            // never empty while `count > 0` (BUG-5). `prod_count`/`test_count`
            // still carry the breakdown.
            let mut files: Vec<&String> = v.iter().map(|h| &h.file).collect();
            files.sort();
            files.dedup();
            // Prefer production samples; fall back to test hits so a test-only
            // pattern still shows examples instead of an empty list.
            let sample =
                |h: &&PatternHit| serde_json::json!({ "file": h.file, "context": h.context });
            let mut samples: Vec<serde_json::Value> = v
                .iter()
                .filter(|h| !h.test_code)
                .take(5)
                .map(sample)
                .collect();
            if samples.is_empty() {
                samples = v.iter().take(5).map(sample).collect();
            }
            serde_json::json!({
                "pattern": k,
                "count": v.len(),
                "prod_count": prod,
                "test_count": test,
                "cli_intended_count": cli_intended,
                "files": files,
                "samples": samples,
            })
        })
        .collect();

    let summary: serde_json::Value = serde_json::json!({
        "total_hits": hits.len(),
        "prod_hits": prod_hits,
        "test_hits": test_hits,
        "cli_intended_hits": cli_intended_hits,
        "by_pattern": pattern_entries,
    });

    fs::write(
        dir.join("PATTERN_SCAN.json"),
        serde_json::to_string_pretty(&summary)?,
    )?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::test_helpers::{make_diff_with_ids, make_test_repo, mock_file_change};
    use super::*;
    use crate::git::FileStatus;
    use tempfile::TempDir;

    #[test]
    fn pattern_scan_classifies_println_in_entry_point_as_cli_intended() {
        // A println! added in a CLI binary entry point is intended output, not a
        // debug leftover. It must be flagged cli_intended and kept OUT of the
        // alarming prod count.
        let (_tmp, repo, base_id, target_id) = make_test_repo(&[(
            "src/main.rs",
            "fn main() {}\n",
            "fn main() {\n    println!(\"hello\");\n}\n",
        )]);
        let out = TempDir::new().unwrap();
        let diff = make_diff_with_ids(
            base_id,
            target_id,
            vec![mock_file_change("src/main.rs", FileStatus::Modified, 1, 0)],
        );

        generate_pattern_scan(out.path(), &[diff], &repo).unwrap();

        let scan = fs::read_to_string(out.path().join("PATTERN_SCAN.json")).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&scan).unwrap();
        assert_eq!(
            parsed["prod_hits"], 0,
            "println! in CLI entry point must not inflate prod count"
        );
        assert!(
            parsed["cli_intended_hits"].as_u64().unwrap() > 0,
            "println! in entry point must be cli_intended"
        );
        let println_entry = parsed["by_pattern"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["pattern"] == "println")
            .expect("println pattern present");
        assert_eq!(println_entry["prod_count"].as_u64(), Some(0));
        assert!(println_entry["cli_intended_count"].as_u64().unwrap() > 0);
    }

    #[test]
    fn pattern_scan_println_outside_entry_point_still_prod() {
        // A println! in a normal (non-entry-point, non-test) module is still a
        // production debug-leftover hit.
        let (_tmp, repo, base_id, target_id) = make_test_repo(&[(
            "src/engine.rs",
            "fn run() {}\n",
            "fn run() {\n    println!(\"debug leftover\");\n}\n",
        )]);
        let out = TempDir::new().unwrap();
        let diff = make_diff_with_ids(
            base_id,
            target_id,
            vec![mock_file_change(
                "src/engine.rs",
                FileStatus::Modified,
                1,
                0,
            )],
        );

        generate_pattern_scan(out.path(), &[diff], &repo).unwrap();

        let scan = fs::read_to_string(out.path().join("PATTERN_SCAN.json")).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&scan).unwrap();
        assert_eq!(
            parsed["prod_hits"], 1,
            "println! outside entry point must still count as prod"
        );
        assert_eq!(parsed["cli_intended_hits"].as_u64(), Some(0));
    }

    #[test]
    fn pattern_scan_detects_unwrap() {
        let (_tmp, repo, base_id, target_id) = make_test_repo(&[(
            "src/lib.rs",
            "fn main() {}\n",
            "fn main() {\n    let x = foo.unwrap();\n}\n",
        )]);
        let out = TempDir::new().unwrap();
        let diff = make_diff_with_ids(
            base_id,
            target_id,
            vec![mock_file_change("src/lib.rs", FileStatus::Modified, 1, 0)],
        );

        generate_pattern_scan(out.path(), &[diff], &repo).unwrap();

        let scan = fs::read_to_string(out.path().join("PATTERN_SCAN.json")).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&scan).unwrap();
        assert_eq!(parsed["total_hits"], 1);
        let patterns = parsed["by_pattern"].as_array().unwrap();
        assert!(
            patterns.iter().any(|p| p["pattern"] == "unwrap"),
            "Should detect .unwrap() pattern"
        );
    }

    #[test]
    fn pattern_scan_empty_diff() {
        let (_tmp, repo, _base_id, _target_id) = make_test_repo(&[("README.md", "old\n", "new\n")]);
        let out = TempDir::new().unwrap();

        generate_pattern_scan(out.path(), &[], &repo).unwrap();

        assert!(
            !out.path().join("PATTERN_SCAN.json").exists(),
            "Should not create file for empty diffs"
        );
    }

    #[test]
    fn pattern_scan_detects_rust_panic_token_forms_and_context() {
        let old = "pub fn stable() { panic!(\"unchanged\"); }\n";
        let new = r##"pub fn stable() { panic!("unchanged"); }
pub fn canonical() { panic!("production_marker"); }
pub fn spaced() { std::panic ! ("spaced"); }
pub fn braced() { panic!{"braced"}; }
pub fn bracketed() { panic!["bracketed"]; }
pub fn across_lines() {
    panic!
        ("across");
}
pub fn across_comments() {
    panic /* separator */
        ! // separator
        ("across comments");
}

// panic!("comment_marker");
/// panic!("doc_marker");
pub const PANIC_EXAMPLE: &str = "panic!(\"string_marker\")";
pub const RAW_EXAMPLE: &str = r#"
panic !
    ["raw_marker"]
"#;

pub fn token_boundaries() {
    let _ = stringify!(pa/**/nic!());
    let _ = stringify!(panic "literal in between" !());
    let _ = stringify!(different_panic ! {});
}

#[cfg(test)]
mod tests {
    fn module_helper() { panic!("module_marker"); }
}

#[cfg(test)]
fn standalone_helper() { panic!["standalone_marker"]; }

#[test]
#[should_panic(expected = "test_marker")]
fn test_panic() { panic!{"test_marker"}; }

pub fn production_unwrap(value: Option<()>) {
    value.unwrap(); panic!("unwrap takes priority on this line");
}
"##;
        let (_tmp, repo, base_id, target_id) = make_test_repo(&[
            ("src/lib.rs", old, new),
            (
                "tests/example.rs",
                "",
                "#[test]\n#[should_panic]\nfn integration() { panic ! [\"integration\"]; }\n",
            ),
        ]);
        let out = TempDir::new().unwrap();
        let diff = make_diff_with_ids(
            base_id,
            target_id,
            vec![
                mock_file_change("src/lib.rs", FileStatus::Modified, 1, 0),
                mock_file_change("tests/example.rs", FileStatus::Added, 3, 0),
            ],
        );

        generate_pattern_scan(out.path(), &[diff], &repo).unwrap();

        let scan = fs::read_to_string(out.path().join("PATTERN_SCAN.json")).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&scan).unwrap();
        assert_eq!(parsed["prod_hits"], 7, "{parsed}");
        assert_eq!(parsed["test_hits"], 4, "{parsed}");
        assert_eq!(parsed["total_hits"], 11, "{parsed}");
        let patterns = parsed["by_pattern"].as_array().unwrap();
        let panic_entry = patterns
            .iter()
            .find(|entry| entry["pattern"] == "panic")
            .expect("panic entry");
        assert_eq!(panic_entry["count"], 10);
        assert_eq!(panic_entry["prod_count"], 6);
        assert_eq!(panic_entry["test_count"], 4);
        assert_eq!(
            panic_entry["files"],
            serde_json::json!(["src/lib.rs", "tests/example.rs"])
        );
        assert_eq!(panic_entry["samples"][4]["context"], "panic!");
        let unwrap_entry = patterns
            .iter()
            .find(|entry| entry["pattern"] == "unwrap")
            .expect("unwrap entry");
        assert_eq!(unwrap_entry["prod_count"], 1);
    }

    #[test]
    fn pattern_scan_classifies_additions_inside_preexisting_test_module() {
        // The #[cfg(test)] block exists in both base and target, but the unwrap()
        // is ADDED inside it. The hunk does NOT contain #[cfg(test)] — only the
        // added line. Full-file seeding must classify it as test code.
        let old = "\
fn prod() {}

#[cfg(test)]
mod tests {
    fn existing_test() {}
}
";
        let new = "\
fn prod() {}

#[cfg(test)]
mod tests {
    fn existing_test() {}
    fn new_test() { some.unwrap(); }
}
";
        let (_tmp, repo, base_id, target_id) = make_test_repo(&[("src/lib.rs", old, new)]);
        let out = TempDir::new().unwrap();
        let diff = make_diff_with_ids(
            base_id,
            target_id,
            vec![mock_file_change("src/lib.rs", FileStatus::Modified, 1, 0)],
        );

        generate_pattern_scan(out.path(), &[diff], &repo).unwrap();

        // File MUST exist — the unwrap() hit is test_code=true, which still
        // gets recorded (test_hits > 0). Unconditional assertion prevents
        // silent regression if the hit is dropped entirely.
        let scan = fs::read_to_string(out.path().join("PATTERN_SCAN.json"))
            .expect("PATTERN_SCAN.json must be generated for test-only hits");
        let parsed: serde_json::Value = serde_json::from_str(&scan).unwrap();
        assert_eq!(
            parsed["prod_hits"], 0,
            "unwrap() inside #[cfg(test)] must be test_code"
        );
        assert!(
            parsed["test_hits"].as_u64().unwrap() > 0,
            "test hit must be recorded"
        );
    }

    #[test]
    fn pattern_scan_lists_files_for_test_only_hits() {
        // Regression (BUG-5): a pattern whose hits are all test_code must still
        // populate `files` (previously empty while `count` was non-zero).
        let old = "fn prod() {}\n";
        let new = "fn prod() {}\n#[cfg(test)]\nmod tests {\n    fn t() { x.unwrap(); }\n}\n";
        let (_tmp, repo, base_id, target_id) = make_test_repo(&[("src/lib.rs", old, new)]);
        let out = TempDir::new().unwrap();
        let diff = make_diff_with_ids(
            base_id,
            target_id,
            vec![mock_file_change("src/lib.rs", FileStatus::Modified, 3, 0)],
        );
        generate_pattern_scan(out.path(), &[diff], &repo).unwrap();

        let scan = fs::read_to_string(out.path().join("PATTERN_SCAN.json")).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&scan).unwrap();
        let unwrap_entry = parsed["by_pattern"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["pattern"] == "unwrap")
            .expect("unwrap pattern present");
        assert_eq!(unwrap_entry["prod_count"].as_u64(), Some(0));
        assert!(unwrap_entry["test_count"].as_u64().unwrap() > 0);
        let files = unwrap_entry["files"].as_array().unwrap();
        assert!(
            !files.is_empty(),
            "files must be populated even for test-only hits"
        );
        assert!(files.iter().any(|f| f == "src/lib.rs"));
        assert!(
            !unwrap_entry["samples"].as_array().unwrap().is_empty(),
            "samples should fall back to test hits"
        );
    }

    #[test]
    fn pattern_scan_handles_cfg_test_mod_declaration() {
        // `#[cfg(test)] mod tests;` is a declaration, not a block — lines after it
        // should be classified as production code.
        let old = "fn prod() {}\n";
        let new = "\
fn prod() {}
#[cfg(test)]
mod tests;
fn after() { x.unwrap(); }
";
        let (_tmp, repo, base_id, target_id) = make_test_repo(&[("src/lib.rs", old, new)]);
        let out = TempDir::new().unwrap();
        let diff = make_diff_with_ids(
            base_id,
            target_id,
            vec![mock_file_change("src/lib.rs", FileStatus::Modified, 1, 0)],
        );

        generate_pattern_scan(out.path(), &[diff], &repo).unwrap();

        let scan = fs::read_to_string(out.path().join("PATTERN_SCAN.json")).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&scan).unwrap();
        // unwrap() after `mod tests;` is production code
        assert!(parsed["prod_hits"].as_u64().unwrap() > 0);
    }

    #[test]
    fn pattern_scan_cfg_test_semicolon_items_end_before_production_code() {
        // A guarded semicolon item can contain braces, but its boundary is the
        // semicolon. Its cfg marker must not leak into the later production fn.
        let old = "fn prod() {}\n";
        let new = r#"fn prod() {}
#[cfg(test)]
pub(crate) use std::{sync::atomic::AtomicUsize, sync::Arc};
#[cfg(test)]
const TEST_VALUE: () = { panic!("cfg_item_marker") };
#[cfg(test)]
type TestAlias = [u8; { 4 }];
#[cfg(test)]
static TEST_COUNTER: AtomicUsize = AtomicUsize::new(0);
pub fn production() { panic!("production_marker"); }
"#;
        let (_tmp, repo, base_id, target_id) = make_test_repo(&[("src/lib.rs", old, new)]);
        let out = TempDir::new().unwrap();
        let diff = make_diff_with_ids(
            base_id,
            target_id,
            vec![mock_file_change("src/lib.rs", FileStatus::Modified, 1, 0)],
        );

        generate_pattern_scan(out.path(), &[diff], &repo).unwrap();

        let scan = fs::read_to_string(out.path().join("PATTERN_SCAN.json")).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&scan).unwrap();
        let panic_entry = parsed["by_pattern"]
            .as_array()
            .and_then(|entries| entries.iter().find(|entry| entry["pattern"] == "panic"))
            .expect("panic entry");
        assert_eq!(panic_entry["prod_count"], 1);
        assert_eq!(panic_entry["test_count"], 1);
        assert_eq!(parsed["prod_hits"], 1);
        assert_eq!(parsed["test_hits"], 1);
    }

    #[test]
    fn pattern_scan_cfg_test_extern_block_and_fn_do_not_hide_production_panic() {
        // `extern "C" { ... }`, empty `extern "C" {}`, and `pub extern "C" fn`
        // are braced items, not semicolon items. They must close on their own
        // `}` without leaking `#[cfg(test)]` into subsequent production code.
        let old = "fn prod() {}\n";
        let new = r#"fn prod() {}
#[cfg(test)]
extern "C" { fn f(); }
#[cfg(test)]
extern "C" {}
#[cfg(test)]
pub extern "C" fn helper() {
    panic!("ok");
}
pub fn production() {
    panic!("prod");
}
"#;
        let (_tmp, repo, base_id, target_id) = make_test_repo(&[("src/lib.rs", old, new)]);
        let out = TempDir::new().unwrap();
        let diff = make_diff_with_ids(
            base_id,
            target_id,
            vec![mock_file_change("src/lib.rs", FileStatus::Modified, 1, 0)],
        );

        generate_pattern_scan(out.path(), &[diff], &repo).unwrap();

        let scan = fs::read_to_string(out.path().join("PATTERN_SCAN.json")).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&scan).unwrap();
        let panic_entry = parsed["by_pattern"]
            .as_array()
            .and_then(|entries| entries.iter().find(|entry| entry["pattern"] == "panic"))
            .expect("panic entry");
        assert_eq!(panic_entry["prod_count"], 1, "{parsed}");
        assert_eq!(panic_entry["test_count"], 1, "{parsed}");
        assert_eq!(parsed["prod_hits"], 1, "{parsed}");
        assert_eq!(parsed["test_hits"], 1, "{parsed}");
        assert_eq!(panic_entry["samples"][0]["context"], "panic!(\"prod\");");
    }

    #[test]
    fn pattern_scan_cfg_test_multiline_const_tracks_brace_depth_until_outer_semicolon() {
        // Inner `;` lines inside a multiline `#[cfg(test)] const` block must not
        // end the cfg-test item early or corrupt brace depth for later prod code.
        let old = "fn prod() {}\n";
        let new = r#"fn prod() {}
#[cfg(test)]
const VAL: usize = {
    let x = 1;
    panic!("in cfg test const");
    x
};
#[cfg(test)]
const ARR: [usize; 1] = [
    {
        let y = 2;
        panic!("in cfg test array const");
        y
    };
    1
];
pub fn production() {
    panic!("prod");
}
"#;
        let (_tmp, repo, base_id, target_id) = make_test_repo(&[("src/lib.rs", old, new)]);
        let out = TempDir::new().unwrap();
        let diff = make_diff_with_ids(
            base_id,
            target_id,
            vec![mock_file_change("src/lib.rs", FileStatus::Modified, 1, 0)],
        );

        generate_pattern_scan(out.path(), &[diff], &repo).unwrap();

        let scan = fs::read_to_string(out.path().join("PATTERN_SCAN.json")).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&scan).unwrap();
        let panic_entry = parsed["by_pattern"]
            .as_array()
            .and_then(|entries| entries.iter().find(|entry| entry["pattern"] == "panic"))
            .expect("panic entry");
        assert_eq!(panic_entry["prod_count"], 1, "{parsed}");
        assert_eq!(panic_entry["test_count"], 2, "{parsed}");
        assert_eq!(parsed["prod_hits"], 1, "{parsed}");
        assert_eq!(parsed["test_hits"], 2, "{parsed}");
        assert_eq!(panic_entry["samples"][0]["context"], "panic!(\"prod\");");
    }

    #[test]
    fn pattern_scan_cfg_test_extern_crate_ends_before_production_panic() {
        // `#[cfg(test)] extern crate foo;` is a semicolon item in both one-line
        // and two-line forms and must not swallow following production panics.
        let old = "fn prod() {}\n";
        let new = r#"fn prod() {}
#[cfg(test)]
extern crate foo;
#[cfg(test)] extern crate bar;
pub fn production() {
    panic!("prod");
}
"#;
        let (_tmp, repo, base_id, target_id) = make_test_repo(&[("src/lib.rs", old, new)]);
        let out = TempDir::new().unwrap();
        let diff = make_diff_with_ids(
            base_id,
            target_id,
            vec![mock_file_change("src/lib.rs", FileStatus::Modified, 1, 0)],
        );

        generate_pattern_scan(out.path(), &[diff], &repo).unwrap();

        let scan = fs::read_to_string(out.path().join("PATTERN_SCAN.json")).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&scan).unwrap();
        let panic_entry = parsed["by_pattern"]
            .as_array()
            .and_then(|entries| entries.iter().find(|entry| entry["pattern"] == "panic"))
            .expect("panic entry");
        assert_eq!(panic_entry["prod_count"], 1, "{parsed}");
        assert_eq!(panic_entry["test_count"], 0, "{parsed}");
        assert_eq!(parsed["prod_hits"], 1, "{parsed}");
        assert_eq!(parsed["test_hits"], 0, "{parsed}");
    }

    #[test]
    fn pattern_scan_detects_rust_panic_with_uppercase_rs_extension() {
        let old = "fn prod() {}\n";
        let new = "fn prod() {}\npub fn added() { panic!(\"upper_ext\"); }\n";
        let (_tmp, repo, base_id, target_id) = make_test_repo(&[("src/UPPER.RS", old, new)]);
        let out = TempDir::new().unwrap();
        let diff = make_diff_with_ids(
            base_id,
            target_id,
            vec![mock_file_change("src/UPPER.RS", FileStatus::Modified, 1, 0)],
        );

        generate_pattern_scan(out.path(), &[diff], &repo).unwrap();

        let scan = fs::read_to_string(out.path().join("PATTERN_SCAN.json")).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&scan).unwrap();
        let panic_entry = parsed["by_pattern"]
            .as_array()
            .and_then(|entries| entries.iter().find(|entry| entry["pattern"] == "panic"))
            .expect("panic entry");
        assert_eq!(panic_entry["prod_count"], 1, "{parsed}");
        assert_eq!(parsed["prod_hits"], 1, "{parsed}");
    }

    #[test]
    fn pattern_scan_mixed_prod_and_test_patch() {
        // A single file diff that adds unwrap() in both prod and test sections.
        let old = "fn prod() {}\n\n#[cfg(test)]\nmod tests {\n}\n";
        let new = "\
fn prod() { danger.unwrap(); }

#[cfg(test)]
mod tests {
    fn t() { safe.unwrap(); }
}
";
        let (_tmp, repo, base_id, target_id) = make_test_repo(&[("src/lib.rs", old, new)]);
        let out = TempDir::new().unwrap();
        let diff = make_diff_with_ids(
            base_id,
            target_id,
            vec![mock_file_change("src/lib.rs", FileStatus::Modified, 1, 0)],
        );

        generate_pattern_scan(out.path(), &[diff], &repo).unwrap();

        let scan = fs::read_to_string(out.path().join("PATTERN_SCAN.json")).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&scan).unwrap();
        assert_eq!(
            parsed["prod_hits"], 1,
            "Only the prod unwrap should be a prod hit"
        );
        assert_eq!(
            parsed["test_hits"], 1,
            "The test unwrap should be a test hit"
        );
    }

    #[test]
    fn pattern_scan_standalone_test_fn_classified_as_test() {
        // A standalone #[test] fn (not inside #[cfg(test)] mod) should be test code.
        let old = "fn prod() {}\n";
        let new = "\
fn prod() {}

#[test]
fn my_test() {
    danger.unwrap();
}
";
        let (_tmp, repo, base_id, target_id) = make_test_repo(&[("src/lib.rs", old, new)]);
        let out = TempDir::new().unwrap();
        let diff = make_diff_with_ids(
            base_id,
            target_id,
            vec![mock_file_change("src/lib.rs", FileStatus::Modified, 5, 0)],
        );

        generate_pattern_scan(out.path(), &[diff], &repo).unwrap();

        if out.path().join("PATTERN_SCAN.json").exists() {
            let scan = fs::read_to_string(out.path().join("PATTERN_SCAN.json")).unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&scan).unwrap();
            assert_eq!(
                parsed["prod_hits"], 0,
                "unwrap() inside #[test] fn must be test_code, not prod"
            );
        }
    }

    #[test]
    fn pattern_scan_does_not_blanket_skip_array_literal_lines() {
        // A line carrying an array literal (`&["..."]`) must not be dropped from
        // the scan. The exact P0 idiom
        // `Command::new("git").args(&["rev-parse","HEAD"]).output().unwrap()` was
        // invisible to the old blanket-skip, hiding the `.unwrap()` the scan
        // exists to flag. Regression: blind != healthy.
        let old = "fn run() {}\n";
        let new = "fn run() {\n    let out = Command::new(\"git\").args(&[\"rev-parse\", \"HEAD\"]).output().unwrap();\n}\n";
        let (_tmp, repo, base_id, target_id) = make_test_repo(&[("src/lib.rs", old, new)]);
        let out = TempDir::new().unwrap();
        let diff = make_diff_with_ids(
            base_id,
            target_id,
            vec![mock_file_change("src/lib.rs", FileStatus::Modified, 2, 0)],
        );

        generate_pattern_scan(out.path(), &[diff], &repo).unwrap();

        let path = out.path().join("PATTERN_SCAN.json");
        assert!(
            path.exists(),
            "an added .unwrap() on an array-literal line must be scanned, not skipped"
        );
        let parsed: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert!(
            parsed["prod_hits"].as_u64().unwrap() >= 1,
            "unwrap on a `&[...]` line must count as a hit, got {}",
            parsed["prod_hits"]
        );
    }

    #[test]
    fn pattern_scan_skips_binary_file() {
        let old_content = "binary\x00old";
        let new_content = "binary\x00new with .unwrap()";
        let (_tmp, repo, base_id, target_id) =
            make_test_repo(&[("data.bin", old_content, new_content)]);
        let out = TempDir::new().unwrap();
        let diff = make_diff_with_ids(
            base_id,
            target_id,
            vec![mock_file_change("data.bin", FileStatus::Modified, 1, 1)],
        );

        generate_pattern_scan(out.path(), &[diff], &repo).unwrap();

        assert!(
            !out.path().join("PATTERN_SCAN.json").exists(),
            "Should not create file for binary-only diffs"
        );
    }

    #[test]
    fn pattern_scan_ignores_context_lines() {
        // unwrap() exists in both old and new, so it appears as context (no '+' prefix)
        // Only the added line (no pattern) changes
        let old = "fn main() {\n    let x = foo.unwrap();\n}\n";
        let new = "fn main() {\n    let x = foo.unwrap();\n    let y = 1;\n}\n";
        let (_tmp, repo, base_id, target_id) = make_test_repo(&[("src/lib.rs", old, new)]);
        let out = TempDir::new().unwrap();
        let diff = make_diff_with_ids(
            base_id,
            target_id,
            vec![mock_file_change("src/lib.rs", FileStatus::Modified, 1, 0)],
        );

        generate_pattern_scan(out.path(), &[diff], &repo).unwrap();

        assert!(
            !out.path().join("PATTERN_SCAN.json").exists(),
            "Should not detect patterns in context-only lines"
        );
    }

    #[test]
    fn pattern_scan_marks_added_lines_inside_existing_cfg_test_module_as_test_code() {
        let old = "pub fn answer() -> i32 {\n    42\n}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn keeps_working() {\n        assert_eq!(answer(), 42);\n    }\n}\n";
        let new = "pub fn answer() -> i32 {\n    42\n}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn keeps_working() {\n        let value = Some(answer()).unwrap();\n        assert_eq!(value, 42);\n    }\n}\n";
        let (_tmp, repo, base_id, target_id) = make_test_repo(&[("src/lib.rs", old, new)]);
        let out = TempDir::new().unwrap();
        let diff = make_diff_with_ids(
            base_id,
            target_id,
            vec![mock_file_change("src/lib.rs", FileStatus::Modified, 1, 0)],
        );

        generate_pattern_scan(out.path(), &[diff], &repo).unwrap();

        let scan = fs::read_to_string(out.path().join("PATTERN_SCAN.json")).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&scan).unwrap();
        assert_eq!(parsed["prod_hits"].as_u64(), Some(0));
        assert_eq!(parsed["test_hits"].as_u64(), Some(1));

        let unwrap_entry = parsed["by_pattern"]
            .as_array()
            .and_then(|items| items.iter().find(|item| item["pattern"] == "unwrap"))
            .expect("unwrap entry");
        assert_eq!(unwrap_entry["prod_count"].as_u64(), Some(0));
        assert_eq!(unwrap_entry["test_count"].as_u64(), Some(1));
    }

    // ── build_test_line_set tests ──────────────────────────────────────

    #[test]
    fn build_test_line_set_basic() {
        let content = "\
fn prod() {}
#[cfg(test)]
mod tests {
    fn t1() {}
    fn t2() {}
}
fn after() {}
";
        let set = build_test_line_set(content);
        // Lines 4, 5 are inside #[cfg(test)] mod tests { ... }
        // Line 3 is `mod tests {` — the opening brace line itself
        assert!(!set.contains(&1), "prod fn should not be test");
        assert!(
            !set.contains(&2),
            "#[cfg(test)] line itself is not inside the block yet"
        );
        assert!(set.contains(&4), "fn t1 inside test block");
        assert!(set.contains(&5), "fn t2 inside test block");
        assert!(!set.contains(&7), "fn after is outside test block");
    }

    #[test]
    fn build_test_line_set_mod_declaration() {
        let content = "\
fn prod() {}
#[cfg(test)]
mod tests;
fn still_prod() {}
";
        let set = build_test_line_set(content);
        // `mod tests;` is a declaration — no block, nothing should be marked as test
        assert!(
            set.is_empty(),
            "mod declaration should not mark any lines as test"
        );
    }

    #[test]
    fn build_test_line_set_standalone_test_fn() {
        let content = "\
fn prod() {}

#[test]
fn my_test() {
    assert!(true);
}

fn still_prod() {}
";
        let set = build_test_line_set(content);
        assert!(!set.contains(&1), "prod fn should not be test");
        assert!(!set.contains(&3), "#[test] annotation not inside body yet");
        assert!(set.contains(&5), "assert! inside #[test] fn body");
        assert!(!set.contains(&8), "fn after test fn should be prod");
    }

    #[test]
    fn build_test_line_set_should_panic_fn() {
        let content = "\
#[should_panic]
fn expected_panic() {
    panic!(\"test_marker\");
}
fn after() {}
";
        let set = build_test_line_set(content);
        assert!(
            set.contains(&3),
            "panic body under #[should_panic] is test code"
        );
        assert!(!set.contains(&5), "fn after is production code");
    }

    #[test]
    fn build_test_line_set_tokio_test() {
        let content = "\
fn prod() {}

#[tokio::test]
async fn my_async_test() {
    let x = foo.unwrap();
}

fn also_prod() {}
";
        let set = build_test_line_set(content);
        assert!(!set.contains(&1), "prod fn");
        assert!(set.contains(&5), "unwrap inside #[tokio::test] fn");
        assert!(!set.contains(&8), "fn after async test should be prod");
    }

    #[test]
    fn build_test_line_set_test_fn_inside_cfg_test_not_double_counted() {
        // #[test] inside #[cfg(test)] should work — both flags active, no conflict
        let content = "\
#[cfg(test)]
mod tests {
    #[test]
    fn t() { x.unwrap(); }
}
";
        let set = build_test_line_set(content);
        assert!(
            set.contains(&4),
            "line inside both #[cfg(test)] and #[test] fn"
        );
        assert!(!set.contains(&6), "after closing brace");
    }

    #[test]
    fn build_test_line_set_braces_in_strings_ignored() {
        // Braces inside string literals must not affect depth tracking
        let content = "\
fn prod() {
    let s = \"closing brace here }\";
}

#[cfg(test)]
mod tests {
    fn t() { x.unwrap(); }
}
";
        let set = build_test_line_set(content);
        assert!(!set.contains(&1), "prod fn");
        assert!(!set.contains(&2), "string with brace — still prod");
        assert!(!set.contains(&3), "closing brace of prod fn");
        assert!(set.contains(&7), "unwrap inside test module");
    }

    // ── word-boundary pattern matching (PRV-TODO-XXX / PRV-PATTERN-SUBSTRING) ──

    fn scan_todo_pattern(new_content: &str) -> Option<serde_json::Value> {
        let (_tmp, repo, base_id, target_id) =
            make_test_repo(&[("src/lib.rs", "fn prod() {}\n", new_content)]);
        let out = TempDir::new().unwrap();
        let diff = make_diff_with_ids(
            base_id,
            target_id,
            vec![mock_file_change("src/lib.rs", FileStatus::Modified, 1, 0)],
        );

        generate_pattern_scan(out.path(), &[diff], &repo).unwrap();

        let path = out.path().join("PATTERN_SCAN.json");
        if !path.exists() {
            return None;
        }
        let parsed: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        Some(parsed)
    }

    fn pattern_present(scan: &Option<serde_json::Value>, pattern: &str) -> bool {
        scan.as_ref()
            .and_then(|v| v["by_pattern"].as_array())
            .map(|arr| arr.iter().any(|e| e["pattern"] == pattern))
            .unwrap_or(false)
    }

    fn todo_pattern_present(scan: &Option<serde_json::Value>) -> bool {
        pattern_present(scan, "todo")
    }

    #[test]
    fn pattern_scan_mktemp_template_is_not_todo() {
        // XXX inside a mktemp-style template (fooXXXXXX) is a template
        // placeholder, not a TODO marker — substring match falsely caught it.
        let new = "fn run() {\n    let path = \"/tmp/fooXXXXXX\";\n}\n";
        let scan = scan_todo_pattern(new);
        assert!(
            !todo_pattern_present(&scan),
            "mktemp template XXXXXX must not be classified as todo pattern"
        );
    }

    #[test]
    fn pattern_scan_standalone_xxx_is_todo() {
        // A standalone XXX (word-bounded on both sides) is a genuine TODO marker.
        let new = "fn run() {\n    // XXX this needs a real fix\n}\n";
        let scan = scan_todo_pattern(new);
        assert!(
            todo_pattern_present(&scan),
            "standalone XXX marker must be classified as todo pattern"
        );
    }

    #[test]
    fn pattern_scan_todos_identifier_is_not_todo() {
        // TODOS / todos_list are identifiers containing TODO as a substring,
        // not the TODO marker itself.
        let new = "fn run() {\n    let TODOS = 1;\n    let todos_list = vec![];\n}\n";
        let scan = scan_todo_pattern(new);
        assert!(
            !todo_pattern_present(&scan),
            "TODOS/todos_list identifiers must not be classified as todo pattern"
        );
    }

    #[test]
    fn pattern_scan_todo_colon_is_todo() {
        // `TODO:` is the classic marker form and must still be caught.
        let new = "fn run() {\n    // TODO: fix this\n}\n";
        let scan = scan_todo_pattern(new);
        assert!(
            todo_pattern_present(&scan),
            "TODO: marker must be classified as todo pattern"
        );
    }

    #[test]
    fn pattern_scan_todo_macro_is_todo() {
        // `todo!(` is the Rust macro invocation and must still be caught.
        let new = "fn run() {\n    todo!(\"not implemented\");\n}\n";
        let scan = scan_todo_pattern(new);
        assert!(
            todo_pattern_present(&scan),
            "todo!( macro must be classified as todo pattern"
        );
    }

    #[test]
    fn pattern_scan_prefixed_todo_macro_is_not_todo() {
        // The scanner reached `contains_word_bounded` only for needles made
        // entirely of identifier characters, so `todo!(` kept plain substring
        // matching and `mytodo!(…)` was reported as a TODO marker — the very
        // substring false positive bounded matching exists to exclude.
        let new = "fn run() {\n    mytodo!(\"custom macro\");\n}\n";
        let scan = scan_todo_pattern(new);
        assert!(
            !todo_pattern_present(&scan),
            "a macro whose name merely ends in todo! must not be a TODO marker"
        );
    }

    #[test]
    fn pattern_scan_prefixed_debug_macros_are_not_hits() {
        // Same class, same needles list: `dbg!(` and `println!(` start with an
        // identifier character, so a longer macro name ending in one of them
        // used to be reported as a debug leftover.
        let new = "fn run() {\n    mydbg!(1);\n    myprintln!(\"x\");\n}\n";
        let scan = scan_todo_pattern(new);
        assert!(
            !pattern_present(&scan, "dbg"),
            "mydbg! must not be reported as a dbg leftover"
        );
        assert!(
            !pattern_present(&scan, "println"),
            "myprintln! must not be reported as a println leftover"
        );
    }

    #[test]
    fn pattern_scan_still_flags_the_eprint_family() {
        // Guard the coverage that used to ride on substring matching:
        // `eprintln!(` contains `println!(`, so it was reported only by
        // accident. Word-bounding the needle ends that accident, and the
        // family is listed explicitly instead.
        let new = "fn run() {\n    eprintln!(\"x\");\n}\n";
        assert!(
            pattern_present(&scan_todo_pattern(new), "println"),
            "eprintln! must still be reported as debug output"
        );

        let new = "fn run() {\n    eprint!(\"x\");\n}\n";
        assert!(
            pattern_present(&scan_todo_pattern(new), "println"),
            "eprint! must still be reported as debug output"
        );
    }

    #[test]
    fn word_boundaries_are_derived_from_each_needle_edge() {
        // A needle is bounded on the side where it has an identifier edge, and
        // only there — that is the only side a longer identifier can swallow it
        // from. Asking for a boundary on the other side rejects every real
        // occurrence instead.
        assert!(contains_word_bounded("value.unwrap()", ".unwrap()"));
        assert!(contains_word_bounded("a.b().unwrap();", ".unwrap()"));
        assert!(!contains_word_bounded("mytodo!(\"x\")", "todo!("));
        assert!(contains_word_bounded("crate::todo!(\"x\")", "todo!("));
        assert!(!contains_word_bounded("", "TODO"));
        assert!(!contains_word_bounded("TODO", ""));
    }

    #[test]
    fn every_scan_needle_keeps_its_real_occurrences() {
        // The whole needle table, not just the reported three: bounding must
        // not cost a single genuine hit. `eslint-disable-next-line` is the
        // interesting one — `-` is not an identifier character, so the longer
        // directive still matches the shorter needle.
        for (haystack, needle) in [
            ("value.unwrap()", ".unwrap()"),
            ("    println!(\"x\");", "println!("),
            ("    eprintln!(\"x\");", "eprintln!("),
            ("    dbg!(x);", "dbg!("),
            ("    todo!(\"x\");", "todo!("),
            ("// TODO: fix", "TODO"),
            ("// @ts-ignore", "@ts-ignore"),
            ("// eslint-disable-next-line no-console", "eslint-disable"),
            ("window.console.log(x)", "console.log("),
            ("} catch {", "catch {"),
            ("promise.catch(() => {})", ".catch(() =>"),
            ("pub unsafe fn raw() {}", "unsafe fn"),
            ("    unsafe { ptr.read() }", "unsafe {"),
            ("#[allow(dead_code)]", "#[allow("),
            ("#![allow(dead_code)]", "#![allow("),
            ("const x = y as unknown as Z;", "as unknown as"),
            ("const x = y as any;", "as any"),
        ] {
            assert!(
                contains_word_bounded(haystack, needle),
                "needle {needle:?} must still match {haystack:?}"
            );
        }
    }

    #[test]
    fn every_identifier_edged_needle_rejects_a_longer_identifier() {
        // The other direction, for every needle that starts or ends inside an
        // identifier: a longer name containing it is not a hit.
        for (haystack, needle) in [
            ("myprintln!(\"x\")", "println!("),
            ("myprint!(\"x\")", "print!("),
            ("mydbg!(1)", "dbg!("),
            ("mytodo!(\"x\")", "todo!("),
            ("let TODOS = 1;", "TODO"),
            ("let myconsole.log(x)", "console.log("),
            ("fn trycatch {", "catch {"),
            ("myunsafe { }", "unsafe {"),
            ("const x = y as anything;", "as any"),
        ] {
            assert!(
                !contains_word_bounded(haystack, needle),
                "needle {needle:?} must not match {haystack:?}"
            );
        }
    }

    #[test]
    fn contains_word_bounded_requires_boundaries_on_alnum_needle() {
        assert!(!contains_word_bounded("fooXXXXXX", "XXX"));
        assert!(contains_word_bounded("// XXX fixme", "XXX"));
        assert!(!contains_word_bounded("TODOS", "TODO"));
        assert!(contains_word_bounded("TODO: fix", "TODO"));
    }

    #[test]
    fn contains_word_bounded_respects_dollar_and_unicode_identifiers() {
        // `$` is an identifier character in JavaScript/TypeScript and a macro
        // metavariable sigil in Rust; a non-ASCII letter is an identifier
        // character in every language scanned here. Treating either as a word
        // boundary reported a plain identifier as a TODO marker and inflated
        // `prod_hits` — the opposite of what bounded matching is for.
        assert!(!contains_word_bounded("const $TODO = false", "TODO"));
        assert!(!contains_word_bounded("const TODO$ = false", "TODO"));
        assert!(!contains_word_bounded("let żTODO = 1;", "TODO"));
        assert!(!contains_word_bounded("let TODOż = 1;", "TODO"));
        // A real marker next to non-identifier punctuation still matches.
        assert!(contains_word_bounded("// TODO: fix ż", "TODO"));
        assert!(contains_word_bounded("${TODO}", "TODO"));
    }

    #[test]
    fn contains_word_bounded_needle_ending_in_punctuation_skips_right_check() {
        // "todo!(" already ends in punctuation, so no trailing-boundary
        // check is required — only the left side must be word-bounded.
        assert!(contains_word_bounded("todo!(\"x\")", "todo!("));
        assert!(!contains_word_bounded("mytodo!(\"x\")", "todo!("));
    }

    #[test]
    fn pattern_scan_classifies_console_log_in_selftest_files_as_test_only() {
        let (_tmp, repo, base_id, target_id) = make_test_repo(&[
            (
                "hooks/check-selftest.py",
                "def test_empty():\n    pass\n",
                "def test_empty():\n    sample = \"console.log('fixture')\"\n",
            ),
            (
                "hooks/lint_selftest.py",
                "def test_ok():\n    pass\n",
                "def test_ok():\n    sample = \"console.log('check')\"\n",
            ),
            (
                "scripts/installer-selftest.sh",
                "#!/usr/bin/env sh\n",
                "#!/usr/bin/env sh\necho \"console.log('smoke')\"\n",
            ),
        ]);
        let out = TempDir::new().unwrap();
        let diffs = vec![make_diff_with_ids(
            base_id,
            target_id,
            vec![
                mock_file_change("hooks/check-selftest.py", FileStatus::Modified, 1, 0),
                mock_file_change("hooks/lint_selftest.py", FileStatus::Modified, 1, 0),
                mock_file_change("scripts/installer-selftest.sh", FileStatus::Modified, 1, 0),
            ],
        )];

        generate_pattern_scan(out.path(), &diffs, &repo).unwrap();

        let scan = fs::read_to_string(out.path().join("PATTERN_SCAN.json")).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&scan).unwrap();
        assert_eq!(
            parsed["prod_hits"].as_u64(),
            Some(0),
            "console.log in selftest files must not inflate prod_hits"
        );
        assert_eq!(parsed["test_hits"].as_u64(), Some(3));
        let console_entry = parsed["by_pattern"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["pattern"] == "console")
            .expect("console pattern entry");
        assert_eq!(console_entry["prod_count"].as_u64(), Some(0));
        assert_eq!(console_entry["test_count"].as_u64(), Some(3));
    }

    #[test]
    fn pattern_scan_control_detects_production_console_log() {
        let (_tmp, repo, base_id, target_id) = make_test_repo(&[(
            "src/app.js",
            "export function run() {}\n",
            "export function run() {\n  console.log('prod debug');\n}\n",
        )]);
        let out = TempDir::new().unwrap();
        let diffs = vec![make_diff_with_ids(
            base_id,
            target_id,
            vec![mock_file_change("src/app.js", FileStatus::Modified, 1, 0)],
        )];

        generate_pattern_scan(out.path(), &diffs, &repo).unwrap();

        let scan = fs::read_to_string(out.path().join("PATTERN_SCAN.json")).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&scan).unwrap();
        assert_eq!(parsed["prod_hits"].as_u64(), Some(1));
        assert_eq!(parsed["test_hits"].as_u64(), Some(0));
        let console_entry = parsed["by_pattern"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["pattern"] == "console")
            .expect("console pattern entry");
        assert_eq!(console_entry["prod_count"].as_u64(), Some(1));
        assert_eq!(console_entry["test_count"].as_u64(), Some(0));
    }

    #[test]
    fn pattern_scan_combined_rust_doc_comment_raw_cast_panic_and_cfg_test() {
        let old = "pub fn existing() {}\n";
        let new = r#"pub fn existing() {}

/// foo as bar, well as any, ptr as *const u8, and panic!("doc")
pub fn prod_mixed(ptr: *const i32, y: u64) -> (*const u8, u32) {
    let safe = y as u32;
    let raw = ptr as *const u8;
    if safe == 0 {
        panic!("boom");
    }
    (raw, safe)
}

#[cfg(test)]
mod tests {
    fn test_only(ptr: *mut i32) -> *mut u8 {
        if ptr.is_null() {
            panic!("test boom");
        }
        ptr as *mut u8
    }
}
"#;
        let (_tmp, repo, base_id, target_id) = make_test_repo(&[("src/combined.rs", old, new)]);
        let out = TempDir::new().unwrap();
        let diff = make_diff_with_ids(
            base_id,
            target_id,
            vec![mock_file_change(
                "src/combined.rs",
                FileStatus::Modified,
                19,
                0,
            )],
        );

        generate_pattern_scan(out.path(), &[diff], &repo).unwrap();

        let scan = fs::read_to_string(out.path().join("PATTERN_SCAN.json")).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&scan).unwrap();
        assert_eq!(parsed["prod_hits"].as_u64(), Some(2), "{parsed}");
        assert_eq!(parsed["test_hits"].as_u64(), Some(2), "{parsed}");
        assert_eq!(parsed["total_hits"].as_u64(), Some(4), "{parsed}");

        let patterns = parsed["by_pattern"].as_array().unwrap();
        let type_cast = patterns
            .iter()
            .find(|entry| entry["pattern"] == "type-cast")
            .expect("type-cast entry");
        assert_eq!(type_cast["prod_count"].as_u64(), Some(1), "{parsed}");
        assert_eq!(type_cast["test_count"].as_u64(), Some(1), "{parsed}");
        assert_eq!(
            type_cast["samples"][0]["context"],
            "let raw = ptr as *const u8;"
        );

        let panic_entry = patterns
            .iter()
            .find(|entry| entry["pattern"] == "panic")
            .expect("panic entry");
        assert_eq!(panic_entry["prod_count"].as_u64(), Some(1), "{parsed}");
        assert_eq!(panic_entry["test_count"].as_u64(), Some(1), "{parsed}");
        assert_eq!(panic_entry["samples"][0]["context"], "panic!(\"boom\");");
    }
}
