//! Lexical Rust scanning for `type-cast` hits (`as *const` / `as *mut`).
//!
//! Rust source files routinely contain English prose like `well as any` inside
//! doc comments or string literals, as well as safe casts (`x as usize`) and
//! import aliases (`use foo as bar;`). Using `proc_macro2` with
//! `span-locations` inspects only real Rust code tokens while automatically
//! skipping line comments, doc comments, nested block comments, and all
//! string/raw/byte/c-string literals.

use super::patterns::contains_word_bounded;
use proc_macro2::{TokenStream, TokenTree};
use std::collections::HashSet;

/// Return 1-indexed line numbers in a Rust source file that contain a raw
/// pointer cast (`as *const` or `as *mut`) in code tokens.
///
/// Comments (`//`, `///`, `//!`, nested `/* ... */`), doc attributes, and
/// string/char/raw/byte/c-string literals are never matched. If the file is
/// lexically malformed (for example truncated or with unmatched delimiters),
/// falls back to a conservative line scanner that skips comment lines and
/// string bodies and only looks for `as *const` / `as *mut`.
pub(super) fn build_rust_type_cast_lines(content: &str) -> HashSet<usize> {
    match content.parse::<TokenStream>() {
        Ok(stream) => {
            let mut lines = HashSet::new();
            collect_cast_lines(stream, &mut lines);
            lines
        }
        Err(_) => fallback_rust_type_cast_lines(content),
    }
}

fn collect_cast_lines(stream: TokenStream, out: &mut HashSet<usize>) {
    let tokens: Vec<TokenTree> = stream.into_iter().collect();

    for window in tokens.windows(3) {
        if let [
            TokenTree::Ident(as_ident),
            TokenTree::Punct(star),
            TokenTree::Ident(qual),
        ] = window
            && as_ident == "as"
            && star.as_char() == '*'
            && (qual == "const" || qual == "mut")
        {
            out.insert(as_ident.span().start().line);
        }
    }

    for token in tokens {
        if let TokenTree::Group(group) = token {
            collect_cast_lines(group.stream(), out);
        }
    }
}

/// Conservative fallback when `proc_macro2` cannot lex a broken/incomplete `.rs`
/// file. Never fires on `//` / `///` / `//!` comment lines or `as any` prose.
fn fallback_rust_type_cast_lines(content: &str) -> HashSet<usize> {
    let mut lines = HashSet::new();
    for (idx, raw_line) in content.lines().enumerate() {
        let trimmed = raw_line.trim_start();
        if trimmed.starts_with("//") {
            continue;
        }
        let code_only = strip_line_strings_and_comment(raw_line);
        if has_fallback_raw_ptr_cast(&code_only) {
            lines.insert(idx + 1);
        }
    }
    lines
}

/// Replace double-quoted string bodies with spaces and drop trailing `//`
/// comments so the fallback path avoids string and comment false positives.
fn strip_line_strings_and_comment(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    let mut in_string = false;

    while let Some(ch) = chars.next() {
        if in_string {
            if ch == '\\' {
                let _ = chars.next();
            } else if ch == '"' {
                in_string = false;
            }
            out.push(' ');
            continue;
        }

        if ch == '/' && chars.peek() == Some(&'/') {
            break;
        }
        if ch == '\'' {
            // Skip char literal `'"'` so it does not toggle string state.
            let mut lookahead = chars.clone();
            if lookahead.next() == Some('"') && lookahead.next() == Some('\'') {
                let _ = chars.next();
                let _ = chars.next();
                out.push_str("   ");
                continue;
            }
        }
        if ch == '"' {
            in_string = true;
            out.push(' ');
            continue;
        }
        out.push(ch);
    }

    out
}

fn has_fallback_raw_ptr_cast(code: &str) -> bool {
    contains_word_bounded(code, "as *const") || contains_word_bounded(code, "as *mut")
}

#[cfg(test)]
mod tests {
    use super::super::patterns::generate_pattern_scan;
    use super::super::test_helpers::{make_diff_with_ids, make_test_repo, mock_file_change};
    use super::*;
    use crate::artifacts::review_html::generate_review_summary;
    use crate::git::FileStatus;
    use std::fs;
    use tempfile::TempDir;

    fn run_scan_and_summary(files: &[(&str, &str, &str)]) -> (Option<serde_json::Value>, String) {
        let (_tmp, repo, base_id, target_id) = make_test_repo(files);
        let out = TempDir::new().expect("tempdir");
        let context_dir = out.path().join("30_context");
        fs::create_dir_all(&context_dir).expect("create 30_context");

        let changes = files
            .iter()
            .map(|(path, _, _)| mock_file_change(path, FileStatus::Modified, 1, 0))
            .collect();
        let diff = make_diff_with_ids(base_id, target_id, changes);

        generate_pattern_scan(&context_dir, &[diff], &repo).expect("generate pattern scan");
        generate_review_summary(out.path(), &[]).expect("generate review summary");

        let scan_path = context_dir.join("PATTERN_SCAN.json");
        let parsed = if scan_path.exists() {
            let raw = fs::read_to_string(&scan_path).expect("read PATTERN_SCAN.json");
            Some(serde_json::from_str(&raw).expect("parse PATTERN_SCAN.json"))
        } else {
            None
        };
        let summary = fs::read_to_string(out.path().join("REVIEW_SUMMARY.md"))
            .expect("read REVIEW_SUMMARY.md");

        (parsed, summary)
    }

    #[test]
    fn rust_doc_comment_as_any_reproducer_has_no_type_cast_hit() {
        let target = "\
//! Module docs covering reservoir cleanup as well as any orphaned state.\n\
\n\
/// Instantly overwrite with CSPRNG bytes and unlink the reservoir file as\n\
/// well as any orphaned `vista-delta-reservoir.*.tmp` staging files.\n\
/// Example raw cast in docs: `ptr as *const u8`.\n\
pub fn wipe_reservoir() {}\n";

        let (parsed, summary) = run_scan_and_summary(&[("src/reservoir.rs", "", target)]);

        assert!(
            parsed.is_none(),
            "doc comments containing `as any` or `as *const` must not produce PATTERN_SCAN.json: {parsed:?}"
        );
        assert!(
            !summary.contains("30_context/PATTERN_SCAN.json"),
            "REVIEW_SUMMARY.md must not reference PATTERN_SCAN.json when no hits exist:\n{summary}"
        );
    }

    #[test]
    fn rust_line_block_and_nested_comments_never_trigger_type_cast() {
        let target = "\
fn demo() {\n\
    // regular comment mentioning well as any and ptr as *const u8\n\
    /* single-line block comment: as any and ptr as *mut u8 */\n\
    /*\n\
     * multi-line block comment\n\
     * well as any orphaned\n\
     * ptr as *const u8\n\
     */\n\
    /* outer /* inner */ still comment as any and as *const u8 */\n\
}\n";

        assert!(build_rust_type_cast_lines(target).is_empty());

        let (parsed, summary) =
            run_scan_and_summary(&[("src/comments.rs", "fn demo() {}\n", target)]);
        assert!(
            parsed.is_none(),
            "comments must produce zero hits: {parsed:?}"
        );
        assert!(!summary.contains("30_context/PATTERN_SCAN.json"));
    }

    #[test]
    fn rust_string_raw_byte_cstring_and_doc_attr_literals_never_trigger_type_cast() {
        let target = r##"#[doc = "well as any orphaned"]
pub fn literals() {
    let _a = "well as any orphaned";
    let _b = "ptr as *const u8";
    let _c = "escaped \" quote as *mut u8";
    let _d = "multi-line string
ptr as *const u8
well as any";
    let _e = r"as any";
    let _f = r#"as *mut u8"#;
    let _g = b"as any";
    let _h = br#"as *const u8"#;
    let _i = c"as any";
    let _j = cr#"as *mut u8"#;
}
"##;

        assert!(
            target.parse::<TokenStream>().is_ok(),
            "test fixture must be valid Rust token stream"
        );
        assert!(build_rust_type_cast_lines(target).is_empty());

        let (parsed, summary) = run_scan_and_summary(&[("src/strings.rs", "", target)]);
        assert!(
            parsed.is_none(),
            "string literals must produce zero hits: {parsed:?}"
        );
        assert!(!summary.contains("30_context/PATTERN_SCAN.json"));
    }

    #[test]
    fn rust_lexical_traps_lifetimes_and_char_quote_literals() {
        let lifetime_target = "\
fn f<'a>(_s: &'a str) -> &'static str {\n\
    let m = \"as any\";\n\
    m\n\
}\n";
        assert!(build_rust_type_cast_lines(lifetime_target).is_empty());
        let (parsed_lt, _) = run_scan_and_summary(&[("src/lifetime.rs", "", lifetime_target)]);
        assert!(
            parsed_lt.is_none(),
            "lifetime before string must not trigger"
        );

        let char_quote_target = "\
fn g(ptr: *const i32) -> *const u8 {\n\
    let _q = '\"';\n\
    let _bq = b'\"';\n\
    ptr as *const u8\n\
}\n";
        assert_eq!(
            build_rust_type_cast_lines(char_quote_target),
            HashSet::from([4])
        );

        let (parsed_cq, summary_cq) =
            run_scan_and_summary(&[("src/char_trap.rs", "", char_quote_target)]);
        let parsed_cq = parsed_cq.expect("real cast after char literals must be detected");
        assert_eq!(parsed_cq["prod_hits"].as_u64(), Some(1));
        assert!(summary_cq.contains("- `30_context/PATTERN_SCAN.json` — pattern scan"));
    }

    #[test]
    fn rust_real_raw_pointer_casts_in_prod_utf8_crlf_and_tests() {
        let prod_crlf = concat!(
            "// Założenie: żółć i gęślą jaźń — poprawna numeracja linii\r\n",
            "pub fn cast_all(ptr: *mut i32) -> (*const u8, *mut u8, *const u8) {\r\n",
            "    let a = ptr as *const u8;\r\n",
            "    let b = ptr as *mut u8;\r\n",
            "    let c = /* ok */ ptr as *const u8;\r\n",
            "    let _d = [ptr as *mut u8];\r\n",
            "    (a, b, c)\r\n",
            "}\r\n",
        );

        assert_eq!(
            build_rust_type_cast_lines(prod_crlf),
            HashSet::from([3, 4, 5, 6]),
            "1-indexed lines must match git diff lines with UTF-8 and CRLF"
        );

        let (parsed, summary) = run_scan_and_summary(&[("src/cast_prod.rs", "", prod_crlf)]);
        let parsed = parsed.expect("real raw pointer casts must produce PATTERN_SCAN.json");
        assert_eq!(parsed["prod_hits"].as_u64(), Some(4));
        assert_eq!(parsed["test_hits"].as_u64(), Some(0));
        let entry = parsed["by_pattern"]
            .as_array()
            .expect("by_pattern array")
            .iter()
            .find(|e| e["pattern"] == "type-cast")
            .expect("type-cast entry");
        assert_eq!(entry["prod_count"].as_u64(), Some(4));
        assert_eq!(entry["test_count"].as_u64(), Some(0));
        assert!(
            summary.contains("- `30_context/PATTERN_SCAN.json` — pattern scan"),
            "REVIEW_SUMMARY.md must list PATTERN_SCAN.json:\n{summary}"
        );

        // Raw pointer casts inside tests/ and #[cfg(test)] must be classified as test_code.
        let cfg_test_file = "\
pub fn clean() {}\n\
\n\
#[cfg(test)]\n\
mod tests {\n\
    fn helper(p: *const i32) -> *const u8 {\n\
        p as *const u8\n\
    }\n\
}\n";
        let integration_test_file = "\
fn check_raw(p: *mut i32) -> *mut u8 {\n\
    p as *mut u8\n\
}\n";

        let (parsed_tests, _) = run_scan_and_summary(&[
            ("src/with_cfg_test.rs", "pub fn clean() {}\n", cfg_test_file),
            ("tests/raw_cast_test.rs", "", integration_test_file),
        ]);
        let parsed_tests = parsed_tests.expect("test raw casts should still be recorded");
        assert_eq!(parsed_tests["prod_hits"].as_u64(), Some(0));
        assert_eq!(parsed_tests["test_hits"].as_u64(), Some(2));
        let test_entry = parsed_tests["by_pattern"]
            .as_array()
            .expect("by_pattern array")
            .iter()
            .find(|e| e["pattern"] == "type-cast")
            .expect("type-cast entry");
        assert_eq!(test_entry["prod_count"].as_u64(), Some(0));
        assert_eq!(test_entry["test_count"].as_u64(), Some(2));
    }

    #[test]
    fn rust_safe_as_casts_and_use_aliases_never_trigger_type_cast() {
        let target = "\
use std::fmt as fmt_mod;\n\
use std::marker::PhantomData as any;\n\
\n\
pub fn convert(x: u32, y: i32) -> (usize, u64) {\n\
    let _ = fmt_mod::Error;\n\
    let _p: any<u8> = any;\n\
    (x as usize, y as u64)\n\
}\n";

        assert!(build_rust_type_cast_lines(target).is_empty());

        let (parsed, summary) = run_scan_and_summary(&[("src/safe_as.rs", "", target)]);
        assert!(
            parsed.is_none(),
            "safe Rust `as` must produce zero hits: {parsed:?}"
        );
        assert!(!summary.contains("30_context/PATTERN_SCAN.json"));
    }

    #[test]
    fn rust_todo_fixme_hack_in_comments_keep_working_without_type_cast() {
        let target = "\
/// TODO: well as any orphaned\n\
// FIXME: handle edge case\n\
/* HACK: temporary bridge */\n\
pub fn work() {}\n";

        let (parsed, _) = run_scan_and_summary(&[("src/markers.rs", "", target)]);
        let parsed = parsed.expect("todo/FIXME/HACK comments must still be reported");
        let patterns = parsed["by_pattern"].as_array().expect("by_pattern array");

        let todo = patterns
            .iter()
            .find(|e| e["pattern"] == "todo")
            .expect("todo pattern must be present");
        assert_eq!(todo["prod_count"].as_u64(), Some(3));

        assert!(
            patterns.iter().all(|e| e["pattern"] != "type-cast"),
            "type-cast must not appear alongside todo comments: {parsed:?}"
        );
    }

    #[test]
    fn typescript_type_cast_regression_still_detected() {
        let target = "\
export function parse(y: unknown) {\n\
  const x = y as any;\n\
  const z = y as unknown as { id: string };\n\
  return [x, z];\n\
}\n";

        let (parsed, summary) = run_scan_and_summary(&[("src/app.ts", "", target)]);
        let parsed = parsed.expect("TypeScript type-cast must still produce PATTERN_SCAN.json");
        assert_eq!(parsed["prod_hits"].as_u64(), Some(2));
        let entry = parsed["by_pattern"]
            .as_array()
            .expect("by_pattern array")
            .iter()
            .find(|e| e["pattern"] == "type-cast")
            .expect("type-cast entry");
        assert_eq!(entry["prod_count"].as_u64(), Some(2));
        assert!(summary.contains("- `30_context/PATTERN_SCAN.json` — pattern scan"));
    }

    #[test]
    fn malformed_rust_file_does_not_panic_and_ignores_doc_comment() {
        let broken_doc_only = "\
/// Instantly overwrite with CSPRNG bytes and unlink the reservoir file as\n\
/// well as any orphaned staging files.\n\
/// ptr as *const u8\n\
fn broken_unclosed( {\n\
    let s = \"unterminated\n";

        assert!(
            broken_doc_only.parse::<TokenStream>().is_err(),
            "fixture must exercise fallback path"
        );
        assert!(build_rust_type_cast_lines(broken_doc_only).is_empty());

        let (parsed, summary) = run_scan_and_summary(&[("src/broken.rs", "", broken_doc_only)]);
        assert!(
            parsed.is_none(),
            "malformed file doc comments must not false-positive"
        );
        assert!(!summary.contains("30_context/PATTERN_SCAN.json"));

        // Malformed file that ALSO contains a real raw-pointer cast on a code line.
        let broken_with_cast = "\
/// well as any orphaned\n\
/// ptr as *const u8\n\
fn broken_with_real_cast(ptr: *const i32) {\n\
    let raw = ptr as *const u8;\n\
    let msg = \"ptr as *mut u8\";\n\
    let _unclosed = (\n";

        assert!(broken_with_cast.parse::<TokenStream>().is_err());
        assert_eq!(
            build_rust_type_cast_lines(broken_with_cast),
            HashSet::from([4]),
            "fallback must flag only the real raw pointer cast line"
        );
    }

    #[test]
    fn three_variant_acceptance_comparison_comment_literal_and_code() {
        let (comment_json, comment_summary) = run_scan_and_summary(&[(
            "src/variant_comment.rs",
            "",
            "/// Unlink the reservoir file as well as any orphaned staging files.\n\
             pub fn variant_comment() {}\n",
        )]);
        let (literal_json, literal_summary) = run_scan_and_summary(&[(
            "src/variant_literal.rs",
            "",
            "pub fn variant_literal() -> (&'static str, &'static str) {\n\
             \x20   (\"well as any orphaned\", \"ptr as *const u8\")\n\
             }\n",
        )]);
        let (code_json, code_summary) = run_scan_and_summary(&[(
            "src/variant_code.rs",
            "",
            "pub fn variant_code(ptr: *const i32) -> *const u8 {\n\
             \x20   ptr as *const u8\n\
             }\n",
        )]);

        // 1. Doc comment variant: absent in JSON and REVIEW_SUMMARY.md.
        assert!(comment_json.is_none());
        assert!(!comment_summary.contains("30_context/PATTERN_SCAN.json"));

        // 2. String literal variant: absent in JSON and REVIEW_SUMMARY.md.
        assert!(literal_json.is_none());
        assert!(!literal_summary.contains("30_context/PATTERN_SCAN.json"));

        // 3. Real Rust code cast variant: present in JSON and REVIEW_SUMMARY.md.
        let code_json = code_json.expect("real Rust cast must emit PATTERN_SCAN.json");
        assert_eq!(code_json["total_hits"].as_u64(), Some(1));
        assert_eq!(code_json["prod_hits"].as_u64(), Some(1));
        assert_eq!(code_json["test_hits"].as_u64(), Some(0));
        let entry = code_json["by_pattern"]
            .as_array()
            .expect("by_pattern array")
            .iter()
            .find(|e| e["pattern"] == "type-cast")
            .expect("type-cast entry");
        assert_eq!(entry["count"].as_u64(), Some(1));
        assert_eq!(entry["prod_count"].as_u64(), Some(1));
        assert!(code_summary.contains("- `30_context/PATTERN_SCAN.json` — pattern scan"));

        println!("=== 3-VARIANT ACCEPTANCE COMPARISON ===");
        println!(
            "variant=comment json={comment_json:?} summary_has_pattern_scan={}",
            comment_summary.contains("30_context/PATTERN_SCAN.json")
        );
        println!(
            "variant=literal json={literal_json:?} summary_has_pattern_scan={}",
            literal_summary.contains("30_context/PATTERN_SCAN.json")
        );
        println!(
            "variant=code json={} summary_has_pattern_scan={}",
            serde_json::to_string(&code_json).expect("serialize code_json"),
            code_summary.contains("30_context/PATTERN_SCAN.json")
        );
        println!("variant=code review_summary_md:\n{code_summary}");
    }
}
