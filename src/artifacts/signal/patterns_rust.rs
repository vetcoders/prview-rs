//! Lexical Rust scanning for `type-cast` hits (`as *const` / `as *mut`).
//!
//! Rust source files routinely contain English prose like `well as any` inside
//! doc comments or string literals, as well as safe casts (`x as usize`) and
//! import aliases (`use foo as bar;`). Using `proc_macro2` with
//! `span-locations` inspects only real Rust code tokens while automatically
//! skipping line comments, doc comments, nested block comments, and all
//! string/raw/byte/c-string literals.

use proc_macro2::{TokenStream, TokenTree};
use std::collections::HashSet;

/// Return 1-indexed line numbers in a Rust source file that contain a raw
/// pointer cast (`as *const` or `as *mut`) in code tokens.
///
/// Comments (`//`, `///`, `//!`, nested `/* ... */`), doc attributes, and
/// string/char/raw/byte/c-string literals are never matched. If the file is
/// lexically malformed (for example truncated or with unmatched delimiters),
/// falls back to a single-pass, UTF-8-safe stateful scanner that preserves
/// multiline comment and string state across lines and only matches
/// `as *const` / `as *mut` (with optional whitespace after `*`).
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FallbackState {
    Normal,
    LineComment,
    BlockComment { depth: usize },
    String { escaped: bool },
    RawString { hashes: usize },
}

#[derive(Debug, PartialEq, Eq)]
enum FallbackToken<'a> {
    Ident(&'a str),
    Star,
    Other,
}

fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Single-pass, UTF-8-safe stateful fallback when `proc_macro2` cannot lex a
/// broken/incomplete `.rs` file. Tracks nested `/* ... */` block comments,
/// line comments (`//`), multiline strings (`"..."`, `b"..."`, `c"..."`),
/// multiline raw strings (`r#*"..."#*`, `br#*"..."#*`, `cr#*"..."#*`), and
/// char/byte-char literals (`'"'`, `'\''`, `b'"'`) without confusing lifetimes.
fn fallback_rust_type_cast_lines(content: &str) -> HashSet<usize> {
    let mut lines = HashSet::new();
    let bytes = content.as_bytes();
    let mut state = FallbackState::Normal;
    let mut line_no: usize = 1;
    let mut line_code = String::new();
    let mut i: usize = 0;

    let flush_line = |line_no: usize, line_code: &mut String, out: &mut HashSet<usize>| {
        if has_fallback_raw_ptr_cast(line_code) {
            out.insert(line_no);
        }
        line_code.clear();
    };

    while i < bytes.len() {
        match state {
            FallbackState::LineComment => {
                if bytes[i] == b'\n' {
                    flush_line(line_no, &mut line_code, &mut lines);
                    line_no += 1;
                    state = FallbackState::Normal;
                }
                i += 1;
            }
            FallbackState::BlockComment { depth } => {
                if bytes[i] == b'\n' {
                    flush_line(line_no, &mut line_code, &mut lines);
                    line_no += 1;
                    i += 1;
                } else if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    state = FallbackState::BlockComment { depth: depth + 1 };
                    i += 2;
                } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    i += 2;
                    if depth == 1 {
                        state = FallbackState::Normal;
                        line_code.push(' ');
                    } else {
                        state = FallbackState::BlockComment { depth: depth - 1 };
                    }
                } else {
                    i += 1;
                }
            }
            FallbackState::String { escaped } => {
                if bytes[i] == b'\n' {
                    flush_line(line_no, &mut line_code, &mut lines);
                    line_no += 1;
                    state = FallbackState::String { escaped: false };
                    i += 1;
                } else if escaped {
                    state = FallbackState::String { escaped: false };
                    i += 1;
                } else if bytes[i] == b'\\' {
                    state = FallbackState::String { escaped: true };
                    i += 1;
                } else if bytes[i] == b'"' {
                    state = FallbackState::Normal;
                    line_code.push(' ');
                    i += 1;
                } else {
                    i += 1;
                }
            }
            FallbackState::RawString { hashes } => {
                if bytes[i] == b'\n' {
                    flush_line(line_no, &mut line_code, &mut lines);
                    line_no += 1;
                    i += 1;
                } else if matches_raw_string_end(bytes, i, hashes) {
                    state = FallbackState::Normal;
                    line_code.push(' ');
                    i += 1 + hashes;
                } else {
                    i += 1;
                }
            }
            FallbackState::Normal => {
                let b = bytes[i];
                if b == b'\n' {
                    flush_line(line_no, &mut line_code, &mut lines);
                    line_no += 1;
                    i += 1;
                    continue;
                }
                if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
                    state = FallbackState::LineComment;
                    i += 2;
                    continue;
                }
                if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    state = FallbackState::BlockComment { depth: 1 };
                    i += 2;
                    continue;
                }

                let prev_is_ident = line_code.chars().next_back().is_some_and(is_ident_char);

                if !prev_is_ident && let Some((consumed, hashes)) = match_raw_string_start(bytes, i)
                {
                    state = FallbackState::RawString { hashes };
                    line_code.push(' ');
                    i += consumed;
                    continue;
                }

                if !prev_is_ident && (b == b'b' || b == b'c') && bytes.get(i + 1) == Some(&b'"') {
                    state = FallbackState::String { escaped: false };
                    line_code.push(' ');
                    i += 2;
                    continue;
                }

                if b == b'"' {
                    state = FallbackState::String { escaped: false };
                    line_code.push(' ');
                    i += 1;
                    continue;
                }

                if (b == b'\'' || (b == b'b' && bytes.get(i + 1) == Some(&b'\'')))
                    && let Some(consumed) = match_char_literal(content, i, prev_is_ident)
                {
                    line_code.push(' ');
                    i += consumed;
                    continue;
                }

                if b < 0x80 {
                    line_code.push(b as char);
                    i += 1;
                } else if let Some(ch) = content[i..].chars().next() {
                    line_code.push(ch);
                    i += ch.len_utf8();
                } else {
                    break;
                }
            }
        }
    }

    if !line_code.is_empty() {
        flush_line(line_no, &mut line_code, &mut lines);
    }

    lines
}

fn match_raw_string_start(bytes: &[u8], i: usize) -> Option<(usize, usize)> {
    let prefix_len = match (bytes.get(i), bytes.get(i + 1)) {
        (Some(b'r'), _) => 1,
        (Some(b'b' | b'c'), Some(b'r')) => 2,
        _ => return None,
    };
    let mut j = i + prefix_len;
    let mut hashes = 0usize;
    while bytes.get(j) == Some(&b'#') {
        hashes += 1;
        j += 1;
    }
    if bytes.get(j) == Some(&b'"') {
        Some((j - i + 1, hashes))
    } else {
        None
    }
}

fn matches_raw_string_end(bytes: &[u8], i: usize, hashes: usize) -> bool {
    if bytes.get(i) != Some(&b'"') {
        return false;
    }
    let Some(end) = i.checked_add(1).and_then(|s| s.checked_add(hashes)) else {
        return false;
    };
    let Some(tail) = bytes.get(i + 1..end) else {
        return false;
    };
    tail.iter().all(|&b| b == b'#')
}

/// Match a Rust char (`'...'`) or byte-char (`b'...'`) literal starting at byte
/// index `start` (on a UTF-8 char boundary). Returns consumed byte length, or
/// `None` for lifetimes like `'a` or `'static`.
fn match_char_literal(content: &str, start: usize, prev_is_ident: bool) -> Option<usize> {
    let bytes = content.as_bytes();
    let prefix_len = if bytes.get(start) == Some(&b'\'') {
        1
    } else if !prev_is_ident
        && bytes.get(start) == Some(&b'b')
        && bytes.get(start + 1) == Some(&b'\'')
    {
        2
    } else {
        return None;
    };

    let rest = content.get(start + prefix_len..)?;
    let mut chars = rest.chars();
    let first = chars.next()?;

    if first == '\'' || first == '\n' {
        return None;
    }

    if first == '\\' {
        let esc = chars.next()?;
        if esc == 'x' {
            let h1 = chars.next()?;
            let h2 = chars.next()?;
            let close = chars.next()?;
            if h1.is_ascii_hexdigit() && h2.is_ascii_hexdigit() && close == '\'' {
                return Some(prefix_len + 5);
            }
            return None;
        }
        if esc == 'u' && prefix_len == 1 {
            if chars.next()? != '{' {
                return None;
            }
            let mut len = prefix_len + 3;
            let mut saw_hex = false;
            for ch in chars.by_ref() {
                len += ch.len_utf8();
                if ch == '}' {
                    return (saw_hex && chars.next() == Some('\'')).then_some(len + 1);
                }
                if ch.is_ascii_hexdigit() {
                    saw_hex = true;
                } else if ch != '_' {
                    return None;
                }
            }
            return None;
        }
        if esc.is_ascii() && chars.next() == Some('\'') {
            return Some(prefix_len + 3);
        }
        return None;
    }

    if prefix_len == 2 && !first.is_ascii() {
        return None;
    }
    if chars.next() == Some('\'') {
        Some(prefix_len + first.len_utf8() + 1)
    } else {
        None
    }
}

fn has_fallback_raw_ptr_cast(code: &str) -> bool {
    let mut tokens = Vec::new();
    let mut chars = code.char_indices().peekable();

    while let Some((start, ch)) = chars.next() {
        if ch.is_whitespace() {
            continue;
        }
        if is_ident_char(ch) {
            let mut end = start + ch.len_utf8();
            while let Some(&(next_idx, next_ch)) = chars.peek() {
                if is_ident_char(next_ch) {
                    end = next_idx + next_ch.len_utf8();
                    chars.next();
                } else {
                    break;
                }
            }
            tokens.push(FallbackToken::Ident(&code[start..end]));
        } else if ch == '*' {
            tokens.push(FallbackToken::Star);
        } else {
            tokens.push(FallbackToken::Other);
        }
    }

    tokens.windows(3).any(|w| {
        matches!(
            w,
            [
                FallbackToken::Ident("as"),
                FallbackToken::Star,
                FallbackToken::Ident("const" | "mut"),
            ]
        )
    })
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
    fn malformed_rust_fallback_preserves_multiline_comments_and_strings() {
        // Unclosed `fn broken( {` at the bottom forces the entire file into the
        // stateful fallback scanner.
        let broken_multiline_only = r###"// Założenie: żółć i gęślą jaźń
/* single-line block comment: ptr as *const u8 */
/* outer /* inner */
 * ptr as *const u8
 */
fn multiline_literals<'a>(_s: &'a str) {
    let _s1 = "line1
ptr as *mut u8
line3";
    let _s2 = r#"
ptr as *const u8
"#;
    let _s3 = r##"
"# still inside raw string: ptr as *const u8
"##;
    let _s4 = b"byte line1
ptr as *const u8
";
    let _s5 = br#"
ptr as *mut u8
"#;
    let _s6 = c"cstr line1
ptr as *const u8
";
    let _s7 = cr#"
ptr as *mut u8
"#;
    let _q1 = '"';
    let _q2 = '\'';
    let _q3 = b'"';
    let _q4 = b'\'';
}
fn broken( {
"###;

        assert!(
            broken_multiline_only.parse::<TokenStream>().is_err(),
            "fixture must exercise fallback path"
        );
        assert!(
            build_rust_type_cast_lines(broken_multiline_only).is_empty(),
            "multiline comments and strings in malformed file must produce zero hits"
        );

        let (parsed_clean, summary_clean) =
            run_scan_and_summary(&[("src/broken_multiline.rs", "", broken_multiline_only)]);
        assert!(
            parsed_clean.is_none(),
            "malformed file with only multiline comments/strings must not emit PATTERN_SCAN.json: {parsed_clean:?}"
        );
        assert!(!summary_clean.contains("30_context/PATTERN_SCAN.json"));

        // Same malformed file structure, plus real raw pointer casts (both
        // `as *const` and spaced `as * mut`) outside comments/strings, including
        // after char quote literals and UTF-8 comments.
        let broken_with_real_casts = concat!(
            "// Założenie: żółć i gęślą jaźń\r\n",
            "/* outer /* inner */\r\n",
            " * ptr as *const u8\r\n",
            " */\r\n",
            "fn mixed<'a>(_s: &'a str, x: *mut i32) {\r\n",
            "    let _s = \"line1\r\n",
            "x as *mut u8\r\n",
            "\";\r\n",
            "    let _r = r#\"\r\n",
            "x as *const u8\r\n",
            "\"#;\r\n",
            "    let _q = '\"'; let _e = '\\''; let _bq = b'\"';\r\n",
            "    let p = x as *const u8;\r\n",
            "    let q = x as * mut u8;\r\n",
            "    let _ok = /* inline */ x as *const u8;\r\n",
            "    let _not_cast = has *const;\r\n",
            "    let _not_cast2 = x as *const_foo;\r\n",
            "    let _utf8_ident = żas *const u8;\r\n",
            "}\r\n",
            "fn broken( {\r\n",
        );

        assert!(
            broken_with_real_casts.parse::<TokenStream>().is_err(),
            "fixture must exercise fallback path"
        );
        assert_eq!(
            build_rust_type_cast_lines(broken_with_real_casts),
            HashSet::from([13, 14, 15]),
            "fallback must detect only the real raw pointer casts on lines 13, 14, and 15"
        );

        let (parsed_hits, summary_hits) =
            run_scan_and_summary(&[("src/broken_mixed.rs", "", broken_with_real_casts)]);
        let parsed_hits =
            parsed_hits.expect("real raw casts inside malformed file must still be detected");
        assert_eq!(parsed_hits["prod_hits"].as_u64(), Some(3));
        let entry = parsed_hits["by_pattern"]
            .as_array()
            .expect("by_pattern array")
            .iter()
            .find(|e| e["pattern"] == "type-cast")
            .expect("type-cast entry");
        assert_eq!(entry["prod_count"].as_u64(), Some(3));
        assert!(summary_hits.contains("- `30_context/PATTERN_SCAN.json` — pattern scan"));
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
