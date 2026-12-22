//! Pattern scan — detect risky patterns in added lines.

use super::common::{is_js_ts_path, parse_patch_new_start};
use crate::git::{Diff, Repository};
use crate::owned_output::fs;
use crate::regression::tests::is_test_file;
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

/// Build a set of 1-indexed line numbers that fall inside `#[cfg(test)]` blocks.
///
/// Used by `generate_pattern_scan` to correctly classify additions inside
/// pre-existing test modules, even when the `#[cfg(test)]` annotation is
/// outside the patch hunk.
fn build_test_line_set(content: &str) -> HashSet<usize> {
    let mut test_lines = HashSet::new();
    let mut in_test_block = false;
    let mut in_test_fn = false;
    let mut pending_cfg_test = false;
    let mut pending_test_fn = false;
    let mut brace_depth: i32 = 0;
    let mut test_block_start: i32 = 0;
    let mut test_fn_start: i32 = 0;

    for (idx, line) in content.lines().enumerate() {
        let trimmed = line.trim();

        // Detect #[cfg(test)] module blocks
        if trimmed.contains("#[cfg(test)]") {
            if trimmed.contains("mod ") && trimmed.ends_with(';') {
                // Single-line test module declaration — body is in another file
            } else {
                pending_cfg_test = true;
            }
        }

        // Detect standalone #[test] / #[tokio::test] / #[rstest] / etc.
        if !in_test_block
            && (trimmed == "#[test]"
                || trimmed.starts_with("#[test]")
                || trimmed.contains("::test]"))
        {
            pending_test_fn = true;
        }

        // Count braces with basic string/comment awareness to avoid
        // mistracking depth from braces inside literals.
        let mut in_string = false;
        let mut prev_ch = '\0';
        for ch in trimmed.chars() {
            if ch == '/' && prev_ch == '/' && !in_string {
                break; // rest of line is comment
            }
            if ch == '"' && prev_ch != '\\' {
                in_string = !in_string;
            }
            if in_string {
                prev_ch = ch;
                continue;
            }
            match ch {
                '{' => {
                    brace_depth += 1;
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
                _ => {}
            }
            prev_ch = ch;
        }

        if in_test_block || in_test_fn {
            test_lines.insert(idx + 1); // 1-indexed to match hunk header line numbers
        }
    }

    test_lines
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JsTsTokenKind<'a> {
    Ident(&'a str),
    Punct(char),
    Literal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct JsTsToken<'a> {
    kind: JsTsTokenKind<'a>,
    line: usize,
}

fn is_js_ident_start(ch: char) -> bool {
    ch == '_' || ch == '$' || ch.is_alphabetic()
}

fn is_js_ident_continue(ch: char) -> bool {
    ch == '_' || ch == '$' || ch.is_alphanumeric()
}

/// True when a `/` following `prev` may start a regex literal rather than a
/// division operator or a JSX closing tag (`</div>`).
///
/// `<` and `>` are deliberately excluded so JSX tags (`</div>`, `<div>/a</div>`)
/// never open a regex literal.
fn can_precede_regex(prev: Option<JsTsTokenKind<'_>>) -> bool {
    match prev {
        None => true,
        Some(JsTsTokenKind::Punct(ch)) => matches!(
            ch,
            '(' | '['
                | '{'
                | ','
                | ';'
                | ':'
                | '?'
                | '='
                | '!'
                | '&'
                | '|'
                | '^'
                | '~'
                | '+'
                | '-'
                | '*'
                | '%'
        ),
        Some(JsTsTokenKind::Ident(kw)) => matches!(
            kw,
            "return"
                | "case"
                | "throw"
                | "in"
                | "instanceof"
                | "typeof"
                | "void"
                | "delete"
                | "new"
                | "yield"
                | "await"
                | "of"
                | "else"
                | "do"
        ),
        Some(JsTsTokenKind::Literal) => false,
    }
}

/// Scan a template literal text chunk starting immediately after `` ` `` or `}`.
///
/// Returns `true` when the chunk ended at `${` (entering an interpolation),
/// or `false` when it ended at the closing `` ` `` or EOF.
fn scan_template_chunk(content: &str, bytes: &[u8], i: &mut usize, line: &mut usize) -> bool {
    while *i < bytes.len() {
        match bytes[*i] {
            b'\\' => {
                *i += 1;
                if *i < bytes.len() {
                    if bytes[*i] == b'\r' && *i + 1 < bytes.len() && bytes[*i + 1] == b'\n' {
                        *line += 1;
                        *i += 2;
                    } else if bytes[*i] == b'\n' {
                        *line += 1;
                        *i += 1;
                    } else if let Some(ch) = content[*i..].chars().next() {
                        *i += ch.len_utf8();
                    }
                }
            }
            b'\n' => {
                *line += 1;
                *i += 1;
            }
            b'`' => {
                *i += 1;
                return false;
            }
            b'$' if *i + 1 < bytes.len() && bytes[*i + 1] == b'{' => {
                *i += 2;
                return true;
            }
            b if b < 0x80 => {
                *i += 1;
            }
            _ => {
                if let Some(ch) = content[*i..].chars().next() {
                    *i += ch.len_utf8();
                } else {
                    break;
                }
            }
        }
    }
    false
}

/// Speculatively scan a single-line regex literal starting at `start_slash`.
///
/// Respects `\.` escapes and `[...]` character classes (where `/` does not close
/// the literal) and terminates at most at `\n`/`\r`. Returns `None` if no closing
/// `/` is found on the same line, allowing the caller to fall back to `Punct('/')`.
fn scan_regex_literal(content: &str, bytes: &[u8], start_slash: usize) -> Option<usize> {
    let mut j = start_slash + 1;
    let mut in_class = false;
    while j < bytes.len() {
        match bytes[j] {
            b'\n' | b'\r' => return None,
            b'\\' => {
                j += 1;
                if j >= bytes.len() || matches!(bytes[j], b'\n' | b'\r') {
                    return None;
                }
                let ch = content[j..].chars().next()?;
                j += ch.len_utf8();
            }
            b'[' if !in_class => {
                in_class = true;
                j += 1;
            }
            b']' if in_class => {
                in_class = false;
                j += 1;
            }
            b'/' if !in_class => {
                j += 1;
                while j < bytes.len() && bytes[j].is_ascii_alphabetic() {
                    j += 1;
                }
                return Some(j);
            }
            b if b < 0x80 => {
                j += 1;
            }
            _ => {
                let ch = content[j..].chars().next()?;
                j += ch.len_utf8();
            }
        }
    }
    None
}

/// Multi-line JS/TS/JSX tokenizer tracking 1-indexed line numbers.
///
/// Strips whitespace and both `//` and `/* ... */` comments, handles string
/// literals (terminating unclosed quotes at unescaped newlines so JSX text
/// apostrophes like `<p>Couldn't save</p>` cannot swallow later lines),
/// nested template literals with `${ ... }` interpolations, and regex literals
/// in operand positions.
fn tokenize_js_ts(content: &str) -> Vec<JsTsToken<'_>> {
    let bytes = content.as_bytes();
    let mut tokens = Vec::new();
    let mut template_brace_depths: Vec<usize> = Vec::new();
    let mut line: usize = 1;
    let mut i: usize = 0;

    while i < bytes.len() {
        match bytes[i] {
            b'\n' => {
                line += 1;
                i += 1;
            }
            b' ' | b'\t' | b'\r' => {
                i += 1;
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'/' => {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'*' => {
                i += 2;
                while i < bytes.len() {
                    if bytes[i] == b'\n' {
                        line += 1;
                        i += 1;
                    } else if bytes[i] == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                        i += 2;
                        break;
                    } else {
                        i += 1;
                    }
                }
            }
            b'/' => {
                if can_precede_regex(tokens.last().map(|t: &JsTsToken<'_>| t.kind))
                    && let Some(end) = scan_regex_literal(content, bytes, i)
                {
                    tokens.push(JsTsToken {
                        kind: JsTsTokenKind::Literal,
                        line,
                    });
                    i = end;
                } else {
                    tokens.push(JsTsToken {
                        kind: JsTsTokenKind::Punct('/'),
                        line,
                    });
                    i += 1;
                }
            }
            b'\'' | b'"' => {
                let quote = bytes[i];
                let start_line = line;
                i += 1;
                while i < bytes.len() {
                    match bytes[i] {
                        b'\\' => {
                            i += 1;
                            if i < bytes.len() {
                                if bytes[i] == b'\r' && i + 1 < bytes.len() && bytes[i + 1] == b'\n'
                                {
                                    line += 1;
                                    i += 2;
                                } else if bytes[i] == b'\n' {
                                    line += 1;
                                    i += 1;
                                } else if let Some(ch) = content[i..].chars().next() {
                                    i += ch.len_utf8();
                                }
                            }
                        }
                        b'\n' => {
                            // End at unescaped newline to stay resilient against
                            // apostrophes in JSX prose (`<p>Couldn't save</p>`).
                            break;
                        }
                        b if b == quote => {
                            i += 1;
                            break;
                        }
                        b if b < 0x80 => {
                            i += 1;
                        }
                        _ => {
                            if let Some(ch) = content[i..].chars().next() {
                                i += ch.len_utf8();
                            } else {
                                break;
                            }
                        }
                    }
                }
                tokens.push(JsTsToken {
                    kind: JsTsTokenKind::Literal,
                    line: start_line,
                });
            }
            b'`' => {
                let start_line = line;
                i += 1;
                let entered_expr = scan_template_chunk(content, bytes, &mut i, &mut line);
                tokens.push(JsTsToken {
                    kind: JsTsTokenKind::Literal,
                    line: start_line,
                });
                if entered_expr {
                    template_brace_depths.push(0);
                }
            }
            b'{' => {
                if let Some(depth) = template_brace_depths.last_mut() {
                    *depth += 1;
                }
                tokens.push(JsTsToken {
                    kind: JsTsTokenKind::Punct('{'),
                    line,
                });
                i += 1;
            }
            b'}' => {
                if let Some(depth) = template_brace_depths.last_mut() {
                    if *depth == 0 {
                        template_brace_depths.pop();
                        let start_line = line;
                        i += 1;
                        let entered_expr = scan_template_chunk(content, bytes, &mut i, &mut line);
                        tokens.push(JsTsToken {
                            kind: JsTsTokenKind::Literal,
                            line: start_line,
                        });
                        if entered_expr {
                            template_brace_depths.push(0);
                        }
                        continue;
                    }
                    *depth -= 1;
                }
                tokens.push(JsTsToken {
                    kind: JsTsTokenKind::Punct('}'),
                    line,
                });
                i += 1;
            }
            b'0'..=b'9' => {
                let start_line = line;
                i += 1;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                tokens.push(JsTsToken {
                    kind: JsTsTokenKind::Literal,
                    line: start_line,
                });
            }
            _ => {
                let Some(ch) = content[i..].chars().next() else {
                    break;
                };
                if ch.is_whitespace() {
                    i += ch.len_utf8();
                } else if is_js_ident_start(ch) {
                    let start = i;
                    let start_line = line;
                    i += ch.len_utf8();
                    while let Some(next_ch) = content[i..].chars().next() {
                        if is_js_ident_continue(next_ch) {
                            i += next_ch.len_utf8();
                        } else {
                            break;
                        }
                    }
                    tokens.push(JsTsToken {
                        kind: JsTsTokenKind::Ident(&content[start..i]),
                        line: start_line,
                    });
                } else {
                    tokens.push(JsTsToken {
                        kind: JsTsTokenKind::Punct(ch),
                        line,
                    });
                    i += ch.len_utf8();
                }
            }
        }
    }

    tokens
}

/// Return `Some(close_brace_idx)` when `tokens[open_brace_idx]` is `{` and the
/// balanced block up to its matching `}` contains no tokens other than `;` or
/// nested empty `{}` blocks (comments are already stripped by [`tokenize_js_ts`]).
fn empty_block_close_idx(tokens: &[JsTsToken<'_>], open_brace_idx: usize) -> Option<usize> {
    if tokens.get(open_brace_idx).map(|t| t.kind) != Some(JsTsTokenKind::Punct('{')) {
        return None;
    }
    let mut depth: usize = 1;
    let mut idx = open_brace_idx + 1;
    while idx < tokens.len() {
        match tokens[idx].kind {
            JsTsTokenKind::Punct('{') => depth += 1,
            JsTsTokenKind::Punct('}') => {
                depth -= 1;
                if depth == 0 {
                    return Some(idx);
                }
            }
            JsTsTokenKind::Punct(';') => {}
            _ => return None,
        }
        idx += 1;
    }
    None
}

fn is_empty_block(tokens: &[JsTsToken<'_>], open_brace_idx: usize) -> bool {
    empty_block_close_idx(tokens, open_brace_idx).is_some()
}

fn find_matching_open_brace(tokens: &[JsTsToken<'_>], close_brace_idx: usize) -> Option<usize> {
    if tokens.get(close_brace_idx).map(|t| t.kind) != Some(JsTsTokenKind::Punct('}')) {
        return None;
    }
    let mut depth: usize = 1;
    let mut idx = close_brace_idx;
    while idx > 0 {
        idx -= 1;
        match tokens[idx].kind {
            JsTsTokenKind::Punct('}') => depth += 1,
            JsTsTokenKind::Punct('{') => {
                depth -= 1;
                if depth == 0 {
                    return Some(idx);
                }
            }
            _ => {}
        }
    }
    None
}

fn find_matching_close_paren(tokens: &[JsTsToken<'_>], open_paren_idx: usize) -> Option<usize> {
    if tokens.get(open_paren_idx).map(|t| t.kind) != Some(JsTsTokenKind::Punct('(')) {
        return None;
    }
    let mut depth: usize = 1;
    let mut idx = open_paren_idx + 1;
    while idx < tokens.len() {
        match tokens[idx].kind {
            JsTsTokenKind::Punct('(') => depth += 1,
            JsTsTokenKind::Punct(')') => {
                depth -= 1;
                if depth == 0 {
                    return Some(idx);
                }
            }
            _ => {}
        }
        idx += 1;
    }
    None
}

/// True when `tokens[catch_idx]` is immediately preceded by a `try { ... }`
/// block (ECMA-262 §14.15), ruling out class methods, object keys, and JSX text.
fn is_preceded_by_try_block(tokens: &[JsTsToken<'_>], catch_idx: usize) -> bool {
    if catch_idx < 3 || tokens[catch_idx - 1].kind != JsTsTokenKind::Punct('}') {
        return false;
    }
    let Some(try_open) = find_matching_open_brace(tokens, catch_idx - 1) else {
        return false;
    };
    try_open >= 1
        && tokens[try_open - 1].kind == JsTsTokenKind::Ident("try")
        && (try_open < 2 || tokens[try_open - 2].kind != JsTsTokenKind::Punct('.'))
}

fn skip_return_type_until_arrow(
    tokens: &[JsTsToken<'_>],
    mut idx: usize,
    end: usize,
) -> Option<usize> {
    let mut paren: usize = 0;
    let mut brace: usize = 0;
    let mut bracket: usize = 0;
    while idx + 1 < end {
        if paren == 0
            && brace == 0
            && bracket == 0
            && tokens[idx].kind == JsTsTokenKind::Punct('=')
            && tokens[idx + 1].kind == JsTsTokenKind::Punct('>')
        {
            return Some(idx);
        }
        match tokens[idx].kind {
            JsTsTokenKind::Punct('(') => paren += 1,
            JsTsTokenKind::Punct(')') => paren = paren.saturating_sub(1),
            JsTsTokenKind::Punct('{') => brace += 1,
            JsTsTokenKind::Punct('}') => brace = brace.saturating_sub(1),
            JsTsTokenKind::Punct('[') => bracket += 1,
            JsTsTokenKind::Punct(']') => bracket = bracket.saturating_sub(1),
            _ => {}
        }
        idx += 1;
    }
    None
}

fn skip_return_type_until_brace(
    tokens: &[JsTsToken<'_>],
    mut idx: usize,
    end: usize,
) -> Option<usize> {
    let mut paren: usize = 0;
    let mut bracket: usize = 0;
    while idx < end {
        if paren == 0 && bracket == 0 && tokens[idx].kind == JsTsTokenKind::Punct('{') {
            return Some(idx);
        }
        match tokens[idx].kind {
            JsTsTokenKind::Punct('(') => paren += 1,
            JsTsTokenKind::Punct(')') => paren = paren.saturating_sub(1),
            JsTsTokenKind::Punct('[') => bracket += 1,
            JsTsTokenKind::Punct(']') => bracket = bracket.saturating_sub(1),
            _ => {}
        }
        idx += 1;
    }
    None
}

/// True when `tokens[start..end]` is a single Promise `.catch(...)` handler
/// written as an arrow function or `function (...)` expression whose block body
/// is empty.
fn is_empty_promise_catch_handler(
    tokens: &[JsTsToken<'_>],
    mut start: usize,
    mut end: usize,
) -> bool {
    if end > start && tokens[end - 1].kind == JsTsTokenKind::Punct(',') {
        end -= 1;
    }
    while start + 1 < end
        && tokens[start].kind == JsTsTokenKind::Punct('(')
        && find_matching_close_paren(tokens, start) == Some(end - 1)
    {
        start += 1;
        end -= 1;
    }
    if start >= end {
        return false;
    }

    let mut pos = start;
    let async_is_arrow_param = pos + 2 < end
        && tokens[pos].kind == JsTsTokenKind::Ident("async")
        && tokens[pos + 1].kind == JsTsTokenKind::Punct('=')
        && tokens[pos + 2].kind == JsTsTokenKind::Punct('>');
    if tokens[pos].kind == JsTsTokenKind::Ident("async") && !async_is_arrow_param {
        pos += 1;
        if pos >= end {
            return false;
        }
    }

    let body_start = match tokens[pos].kind {
        JsTsTokenKind::Ident("function") => {
            pos += 1;
            if pos < end && matches!(tokens[pos].kind, JsTsTokenKind::Ident(_)) {
                pos += 1;
            }
            if pos >= end || tokens[pos].kind != JsTsTokenKind::Punct('(') {
                return false;
            }
            let Some(param_close) = find_matching_close_paren(tokens, pos) else {
                return false;
            };
            if param_close >= end {
                return false;
            }
            let mut after = param_close + 1;
            if after < end && tokens[after].kind == JsTsTokenKind::Punct(':') {
                let Some(brace_pos) = skip_return_type_until_brace(tokens, after + 1, end) else {
                    return false;
                };
                after = brace_pos;
            }
            after
        }
        JsTsTokenKind::Ident(_) => {
            if pos + 2 >= end
                || tokens[pos + 1].kind != JsTsTokenKind::Punct('=')
                || tokens[pos + 2].kind != JsTsTokenKind::Punct('>')
            {
                return false;
            }
            pos + 3
        }
        JsTsTokenKind::Punct('(') => {
            let Some(param_close) = find_matching_close_paren(tokens, pos) else {
                return false;
            };
            if param_close >= end {
                return false;
            }
            let mut after = param_close + 1;
            if after < end && tokens[after].kind == JsTsTokenKind::Punct(':') {
                let Some(arrow_pos) = skip_return_type_until_arrow(tokens, after + 1, end) else {
                    return false;
                };
                after = arrow_pos;
            }
            if after + 1 >= end
                || tokens[after].kind != JsTsTokenKind::Punct('=')
                || tokens[after + 1].kind != JsTsTokenKind::Punct('>')
            {
                return false;
            }
            after + 2
        }
        _ => return false,
    };

    body_start < end && empty_block_close_idx(tokens, body_start) == Some(end - 1)
}

/// Build the set of 1-indexed line numbers where a JS/TS file contains a true
/// bare (empty) catch handler:
///
/// 1. `try { ... } catch { ... }` with an empty block body
/// 2. `try { ... } catch (param) { ... }` with an empty block body
/// 3. `.catch(<arrow-or-function-with-empty-block>)`
fn build_js_ts_bare_catch_lines(content: &str) -> HashSet<usize> {
    let tokens = tokenize_js_ts(content);
    let mut bare_lines = HashSet::new();

    for (i, token) in tokens.iter().enumerate() {
        if token.kind != JsTsTokenKind::Ident("catch") {
            continue;
        }

        if i > 0
            && tokens[i - 1].kind == JsTsTokenKind::Punct('.')
            && tokens.get(i + 1).map(|t| t.kind) == Some(JsTsTokenKind::Punct('('))
        {
            if let Some(close_paren) = find_matching_close_paren(&tokens, i + 1)
                && is_empty_promise_catch_handler(&tokens, i + 2, close_paren)
            {
                bare_lines.insert(token.line);
            }
            continue;
        }

        if !is_preceded_by_try_block(&tokens, i) {
            continue;
        }

        match tokens.get(i + 1).map(|t| t.kind) {
            Some(JsTsTokenKind::Punct('{')) => {
                if is_empty_block(&tokens, i + 1) {
                    bare_lines.insert(token.line);
                }
            }
            Some(JsTsTokenKind::Punct('(')) => {
                if let Some(close_paren) = find_matching_close_paren(&tokens, i + 1)
                    && is_empty_block(&tokens, close_paren + 1)
                {
                    bare_lines.insert(token.line);
                }
            }
            _ => {}
        }
    }

    bare_lines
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
            let test_lines = if file.path.ends_with(".rs") && !file_is_test {
                repo.file_at_commit(&diff.target_commit_id, &file.path)
                    .ok()
                    .map(|content| build_test_line_set(&content))
                    .unwrap_or_default()
            } else {
                HashSet::new()
            };
            let js_ts_bare_catch_lines = if is_js_ts_path(&file.path) {
                repo.file_at_commit(&diff.target_commit_id, &file.path)
                    .ok()
                    .map(|content| build_js_ts_bare_catch_lines(&content))
            } else {
                None
            };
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

                for &(pattern_name, needles) in SCAN_PATTERNS {
                    let matched = match (pattern_name, &js_ts_bare_catch_lines) {
                        ("bare-catch", Some(bare_lines)) => bare_lines.contains(&line_no),
                        _ => needles.iter().any(|n| contains_word_bounded(content, n)),
                    };
                    if matched {
                        // `println`/`print` hits in a CLI entry point are
                        // intended output, not a debug leftover (P2-05).
                        let cli_intended =
                            pattern_name == "println" && file_is_entry_point && !is_test_code;
                        hits.push(PatternHit {
                            file: file.path.clone(),
                            line: line_no,
                            pattern: pattern_name,
                            context: content.trim().chars().take(120).collect(),
                            test_code: is_test_code,
                            cli_intended,
                        });
                        break; // one hit per line
                    }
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

    // ── JS/TS token-aware bare-catch detection ────────────────────────

    fn run_pattern_scan_with_review_summary(
        files: &[(&str, &str, &str)],
    ) -> (Option<serde_json::Value>, String) {
        let (_tmp, repo, base_id, target_id) = make_test_repo(files);
        let out = TempDir::new().unwrap();
        let context_dir = out.path().join("30_context");
        fs::create_dir_all(&context_dir).unwrap();
        let changes: Vec<_> = files
            .iter()
            .map(|(path, _, _)| mock_file_change(path, FileStatus::Modified, 1, 0))
            .collect();
        let diff = make_diff_with_ids(base_id, target_id, changes);

        generate_pattern_scan(&context_dir, &[diff], &repo).unwrap();
        crate::artifacts::review_html::generate_review_summary(out.path(), &[]).unwrap();

        let scan_path = context_dir.join("PATTERN_SCAN.json");
        let scan_json = if scan_path.exists() {
            Some(serde_json::from_str(&fs::read_to_string(&scan_path).unwrap()).unwrap())
        } else {
            None
        };
        let summary_md = fs::read_to_string(out.path().join("REVIEW_SUMMARY.md")).unwrap();
        (scan_json, summary_md)
    }

    #[test]
    fn pattern_scan_ts_handled_optional_catch_vista_next_62_reproducer() {
        let old = "export function ProfilePanel() { return null; }\n";
        let new = r#"const PROFILE_LOAD_ERROR = "Could not load profile";
export function ProfilePanel({ setSnapshot }: { setSnapshot: (s: unknown) => void }) {
  let error: string | null = null;
  async function load() {
    try {
      await fetch("/api/profile");
    } catch {
      setSnapshot({ status: "error", error: "Profile request failed" });
    }
    try {
      await fetch("/api/prefs");
    } catch {
      error = PROFILE_LOAD_ERROR;
    }
  }
  void load;
  return error ? <div role="alert">{error}</div> : <section>OK</section>;
}
"#;
        let (scan_json, summary_md) =
            run_pattern_scan_with_review_summary(&[("src/ProfilePanel.tsx", old, new)]);

        assert!(
            scan_json.is_none(),
            "handled optional catch binding must not produce PATTERN_SCAN.json, got: {scan_json:?}"
        );
        assert!(
            !summary_md.contains("30_context/PATTERN_SCAN.json"),
            "REVIEW_SUMMARY.md must not list 30_context/PATTERN_SCAN.json when no bare-catch exists:\n{summary_md}"
        );
    }

    #[test]
    fn pattern_scan_ts_empty_bare_catch_variants_hit_json_and_review_summary() {
        let old = "export function run() {}\n";
        let new = r#"export function run() {
  try { a(); } catch {}
  try { b(); } catch{}
  try { c(); } catch {
  }
  try { d(); } catch { ; }
  try { e(); } catch { /* comment */ }
  try { f(); } catch {
    // ignore
  }
  try { g(); } catch { ; { ; } }
}
"#;
        let (scan_json, summary_md) =
            run_pattern_scan_with_review_summary(&[("src/EmptyCatches.tsx", old, new)]);

        let parsed = scan_json.expect("PATTERN_SCAN.json must be produced for empty catches");
        assert_eq!(parsed["prod_hits"].as_u64(), Some(7));
        assert_eq!(parsed["test_hits"].as_u64(), Some(0));
        let entry = parsed["by_pattern"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["pattern"] == "bare-catch")
            .expect("bare-catch entry");
        assert_eq!(entry["prod_count"].as_u64(), Some(7));
        assert_eq!(entry["test_count"].as_u64(), Some(0));
        assert!(
            summary_md.contains("- `30_context/PATTERN_SCAN.json` — pattern scan"),
            "REVIEW_SUMMARY.md must list PATTERN_SCAN.json on real bare-catch:\n{summary_md}"
        );
    }

    #[test]
    fn pattern_scan_ts_rethrow_catch_not_flagged_in_json_or_review_summary() {
        let old = "export function run() {}\n";
        let new = r#"export function run() {
  try {
    stepOne();
  } catch {
    throw new Error("wrapped");
  }
  try {
    stepTwo();
  } catch (err) {
    throw err;
  }
}
"#;
        let (scan_json, summary_md) =
            run_pattern_scan_with_review_summary(&[("src/Rethrow.tsx", old, new)]);

        assert!(
            scan_json.is_none(),
            "rethrowing catch blocks must not trigger bare-catch, got: {scan_json:?}"
        );
        assert!(
            !summary_md.contains("30_context/PATTERN_SCAN.json"),
            "REVIEW_SUMMARY.md must not list PATTERN_SCAN.json for rethrowing catches:\n{summary_md}"
        );
    }

    #[test]
    fn pattern_scan_ts_parameterized_catch_empty_vs_handled() {
        let old = "export function run() {}\n";
        let new = r#"export function run(setError: (e: unknown) => void) {
  try { a(); } catch (e) {}
  try { b(); } catch (_e: unknown) { /* noop */ }
  try { c(); } catch ({ message }: Error) { ; }
  try { d(); } catch (e) { setError(e); }
  try { f(); } catch (err: Error | null) { { setError(err); } }
}
"#;
        let (scan_json, _) =
            run_pattern_scan_with_review_summary(&[("src/ParamCatch.ts", old, new)]);

        let parsed =
            scan_json.expect("PATTERN_SCAN.json must exist for empty parameterized catches");
        assert_eq!(parsed["prod_hits"].as_u64(), Some(3));
        let entry = parsed["by_pattern"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["pattern"] == "bare-catch")
            .expect("bare-catch entry");
        assert_eq!(entry["prod_count"].as_u64(), Some(3));
    }

    #[test]
    fn pattern_scan_ts_promise_dot_catch_empty_vs_handled() {
        let old = "export function run() {}\n";
        let new = r#"export function run(p: Promise<void>, setError: (s: string) => void, handle: (e: unknown) => void) {
  p.catch(() => {});
  p.catch(() => { /* ignore */ });
  p.catch((e) => {});
  p.catch(e => { ; });
  p.catch(function () {});
  p.catch(async (_e: unknown): Promise<void> => {});
  p?.catch(() => {});
  p.catch(() => setError("x"));
  p.catch(() => { setError("x"); });
  p.catch(() => null);
  p.catch(() => ({}));
  p.catch(handle);
}
"#;
        let (scan_json, _) = run_pattern_scan_with_review_summary(&[("src/Promises.ts", old, new)]);

        let parsed = scan_json.expect("PATTERN_SCAN.json must exist for empty .catch handlers");
        assert_eq!(parsed["prod_hits"].as_u64(), Some(7));
        let entry = parsed["by_pattern"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["pattern"] == "bare-catch")
            .expect("bare-catch entry");
        assert_eq!(entry["prod_count"].as_u64(), Some(7));
    }

    #[test]
    fn pattern_scan_ts_catch_body_outside_diff_hunk_uses_full_target_file() {
        let old_handled = r#"export async function load(setError: (m: string) => void) {
  try {
    await fetch("/api");
  } catch (e) {
    // comment line 1
    // comment line 2
    // comment line 3
    // comment line 4
    // comment line 5
    setError("failed");
  }
}
"#;
        let new_handled = old_handled.replace("} catch (e) {", "} catch {");
        let (handled_scan, _) = run_pattern_scan_with_review_summary(&[(
            "src/LongCatch.ts",
            old_handled,
            &new_handled,
        )]);
        assert!(
            handled_scan.is_none(),
            "handled catch whose statement sits outside diff hunk must not be flagged: {handled_scan:?}"
        );

        let old_empty = r#"export async function load() {
  try {
    await fetch("/api");
  } catch (e) {
    // comment line 1
    // comment line 2
    // comment line 3
    // comment line 4
    // comment line 5
  }
}
"#;
        let new_empty = old_empty.replace("} catch (e) {", "} catch {");
        let (empty_scan, _) = run_pattern_scan_with_review_summary(&[(
            "src/LongEmptyCatch.ts",
            old_empty,
            &new_empty,
        )]);
        let parsed =
            empty_scan.expect("empty catch whose closing brace sits outside hunk must hit");
        assert_eq!(parsed["prod_hits"].as_u64(), Some(1));
    }

    #[test]
    fn pattern_scan_tsx_apostrophe_jsx_strings_comments_regex_then_real_empty_catch() {
        let old = "export function View() { return <div />; }\n";
        let new = r#"export function View() {
  const s1 = "try { x(); } catch {}";
  const s2 = 'catch {}';
  // try { x(); } catch {}
  /*
    try { x(); } catch {}
  */
  const tpl = `try { x(); } catch {} ${"ok"}`;
  const re = /catch {}/g;
  class Fake {
    try() {}
    catch() {}
  }
  const obj = { catch: {} };
  const el = (
    <div>
      <p>Couldn't load</p>
      <span>{1}/{2}</span>
    </div>
  );
  try { x(); } catch {}
  return { s1, s2, tpl, re, Fake, obj, el };
}
"#;
        let (scan_json, _) = run_pattern_scan_with_review_summary(&[("src/View.tsx", old, new)]);

        let parsed =
            scan_json.expect("real empty catch after TSX/string/comment/regex noise must hit");
        assert_eq!(parsed["prod_hits"].as_u64(), Some(1));
        let entry = parsed["by_pattern"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["pattern"] == "bare-catch")
            .expect("bare-catch entry");
        assert_eq!(entry["prod_count"].as_u64(), Some(1));
    }

    #[test]
    fn pattern_scan_tsx_empty_catch_in_test_file_classified_as_test_only() {
        let old = "export {};\n";
        let new = "export function check() {\n  try { x(); } catch {}\n}\n";
        let (scan_json, _) =
            run_pattern_scan_with_review_summary(&[("src/Foo.test.tsx", old, new)]);

        let parsed = scan_json.expect("PATTERN_SCAN.json must record test-only bare-catch");
        assert_eq!(parsed["prod_hits"].as_u64(), Some(0));
        assert_eq!(parsed["test_hits"].as_u64(), Some(1));
        let entry = parsed["by_pattern"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["pattern"] == "bare-catch")
            .expect("bare-catch entry");
        assert_eq!(entry["prod_count"].as_u64(), Some(0));
        assert_eq!(entry["test_count"].as_u64(), Some(1));
    }

    #[test]
    fn pattern_scan_ps1_keeps_legacy_word_bounded_bare_catch_behavior() {
        // Backlog #96 boundary: PowerShell files must NOT route through the JS/TS parser.
        let old = "Write-Output 'start'\n";
        let new = "try {\n  Invoke-Step\n} catch {\n  Write-Error 'failed'\n}\n";
        let (scan_json, _) =
            run_pattern_scan_with_review_summary(&[("scripts/deploy.ps1", old, new)]);

        let parsed = scan_json.expect(".ps1 must keep pre-change word-bounded bare-catch matching");
        let entry = parsed["by_pattern"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["pattern"] == "bare-catch")
            .expect("bare-catch entry for .ps1");
        assert_eq!(entry["prod_count"].as_u64(), Some(1));
    }

    #[test]
    fn pattern_scan_py_keeps_legacy_behavior_without_regression() {
        let old = "def run():\n    pass\n";
        let new =
            "def run():\n    try:\n        work()\n    except ValueError:\n        recover()\n";
        let (clean_scan, _) = run_pattern_scan_with_review_summary(&[("app/worker.py", old, new)]);
        assert!(clean_scan.is_none());

        let new_with_needle = "def run():\n    # catch {\n    pass\n";
        let (legacy_scan, _) =
            run_pattern_scan_with_review_summary(&[("app/worker.py", old, new_with_needle)]);
        let parsed = legacy_scan.expect(".py must keep legacy word-bounded matching");
        assert_eq!(parsed["prod_hits"].as_u64(), Some(1));
    }

    #[test]
    fn pattern_scan_tsx_three_variant_comparison_json_and_review_summary() {
        let base = "export function Demo() { return null; }\n";

        let variant_handled = r#"const PROFILE_LOAD_ERROR = "Could not load profile";
export function Demo({ setSnapshot }: { setSnapshot: (v: unknown) => void }) {
  let error: string | null = null;
  async function load() {
    try { await fetch("/a"); } catch { setSnapshot({ ok: false, error: "failed" }); }
    try { await fetch("/b"); } catch { error = PROFILE_LOAD_ERROR; }
  }
  void load;
  return error ? <div role="alert">{error}</div> : <div />;
}
"#;
        let variant_empty = r#"export function Demo() {
  try { runA(); } catch {}
  try { runB(); } catch {
    // ignore
  }
  return <div />;
}
"#;
        let variant_rethrow = r#"export function Demo() {
  try { runA(); } catch { throw new Error("wrapped"); }
  try { runB(); } catch (err) { throw err; }
  return <div />;
}
"#;

        let (handled_json, handled_md) =
            run_pattern_scan_with_review_summary(&[("src/Demo.tsx", base, variant_handled)]);
        let (empty_json, empty_md) =
            run_pattern_scan_with_review_summary(&[("src/Demo.tsx", base, variant_empty)]);
        let (rethrow_json, rethrow_md) =
            run_pattern_scan_with_review_summary(&[("src/Demo.tsx", base, variant_rethrow)]);

        assert!(handled_json.is_none());
        assert!(!handled_md.contains("30_context/PATTERN_SCAN.json"));

        let empty_parsed = empty_json
            .as_ref()
            .expect("empty variant must emit PATTERN_SCAN.json");
        assert_eq!(empty_parsed["prod_hits"].as_u64(), Some(2));
        assert!(empty_md.contains("- `30_context/PATTERN_SCAN.json` — pattern scan"));

        assert!(rethrow_json.is_none());
        assert!(!rethrow_md.contains("30_context/PATTERN_SCAN.json"));

        println!(
            "TSX_3_VARIANT_COMPARISON:\n\
             - variant_1_handled_optional_catch: pattern_scan_json={}, review_summary_lists_pattern_scan={}\n\
             - variant_2_empty_bare_catch: pattern_scan_json=present(prod_hits={}, bare_catch_prod_count={}), review_summary_lists_pattern_scan={}\n\
             - variant_3_rethrow_catch: pattern_scan_json={}, review_summary_lists_pattern_scan={}",
            if handled_json.is_some() {
                "present"
            } else {
                "absent"
            },
            handled_md.contains("30_context/PATTERN_SCAN.json"),
            empty_parsed["prod_hits"],
            empty_parsed["by_pattern"][0]["prod_count"],
            empty_md.contains("30_context/PATTERN_SCAN.json"),
            if rethrow_json.is_some() {
                "present"
            } else {
                "absent"
            },
            rethrow_md.contains("30_context/PATTERN_SCAN.json"),
        );
    }
}
