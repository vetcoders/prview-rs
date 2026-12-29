//! Pattern scan — detect risky patterns in added lines.

use super::common::{is_js_ts_path, parse_patch_new_start};
use crate::git::{Diff, Repository};
use crate::owned_output::fs;
use crate::regression::tests::is_test_file;
use crate::rust_source::SourceScanner;
use anyhow::Result;
use oxc_allocator::Allocator;
use oxc_ast::ast::{
    Argument, CallExpression, CatchClause, ChainElement, Expression, Statement, TSAsExpression,
    TSType,
};
use oxc_ast_visit::{Visit, walk};
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType};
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
    /// Output macro hits in CLI binary and command modules are user-facing
    /// and kept out of the alarming prod count (P2-05).
    pub cli_intended: bool,
}

fn split_rust_crate_module(path: &str) -> Option<(&str, &str)> {
    let norm = path.trim_start_matches("./");
    norm.rsplit_once("/src/")
        .or_else(|| norm.strip_prefix("src/").map(|module| ("", module)))
}

fn crate_has_binary(repo: &Repository, commit_id: &str, package: &str) -> bool {
    let main_path = if package.is_empty() {
        "src/main.rs".to_owned()
    } else {
        format!("{package}/src/main.rs")
    };
    if repo
        .regular_file_at_commit(commit_id, &main_path)
        .unwrap_or(false)
    {
        return true;
    }
    let bin_prefix = if package.is_empty() {
        "src/bin/".to_owned()
    } else {
        format!("{package}/src/bin/")
    };
    repo.any_file_at_commit(commit_id, |path| {
        path.to_str()
            .is_some_and(|p| p.starts_with(&bin_prefix) && p.ends_with(".rs"))
    })
    .unwrap_or(false)
}

/// Recognize Rust CLI modules by crate-local path components.
///
/// Binary entry points (`src/main.rs`, `src/bin/*`) are always CLI surfaces.
/// `cli.rs`, `cli/*`, `output.rs`, `output/mod.rs`, and `cli` / `*-cli` /
/// `*_cli` crate-name rules apply only when `has_binary` is true (the crate
/// contains `src/main.rs` or a `src/bin/*.rs` target). Excludes `src/lib.rs`
/// and `*/src/lib.rs` even inside CLI crates.
fn is_cli_entry_point(path: &str, has_binary: bool) -> bool {
    let Some((package, module)) = split_rust_crate_module(path) else {
        return false;
    };
    if module == "lib.rs" {
        return false;
    }
    if module == "main.rs" || module.starts_with("bin/") {
        return true;
    }
    if !has_binary {
        return false;
    }

    matches!(module, "cli.rs" | "output.rs" | "output/mod.rs")
        || module.starts_with("cli/")
        || package
            .rsplit('/')
            .next()
            .is_some_and(|name| name == "cli" || name.ends_with("-cli") || name.ends_with("_cli"))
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
///
/// One hit is kept per line, first match wins, with intended CLI output used
/// as a fallback when the line has no diagnostic hit. `expect` is the same panic site
/// as `unwrap` with a message attached, but it was added after the other
/// patterns, so it is LAST and has no priority over a `panic!` on the line:
/// a line that already reported something keeps reporting it. It is matched in
/// Rust files only: `.expect(` is how chai, supertest and pexpect spell
/// assertions in JS/TS and Python.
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
    ("expect", &[".expect("]),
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

fn strip_cfg_item_visibility(code: &str) -> &str {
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
    item
}

/// Whether `code` begins a `#[cfg(test)]` item whose boundary is `;`, rather
/// than a body-opening `{`. Braces in grouped imports and const expressions
/// are syntax inside that item, not the start of a test block.
fn is_cfg_test_semicolon_item(code: &str) -> bool {
    let item = strip_cfg_item_visibility(code);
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

/// A guarded declaration may end before it ever opens a body. Track the
/// delimiters in its own header, field type or variant so only an outer `;`,
/// a field's `,`, or the enclosing close delimiter can end it.
struct PendingCfgDeclaration {
    start_line: usize,
    comma_terminated: bool,
    module: bool,
    groups: Vec<char>,
    expression: bool,
}

enum CfgDeclarationStep {
    Continue,
    OpenBody,
    End(bool), // true when the delimiter belongs to the enclosing scope
}

impl PendingCfgDeclaration {
    fn new(code: &str, start_line: usize) -> Self {
        let item = strip_cfg_item_visibility(code);
        let first = item
            .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
            .next()
            .unwrap_or("");
        let comma_terminated = !matches!(
            first,
            "fn" | "struct"
                | "enum"
                | "union"
                | "trait"
                | "impl"
                | "mod"
                | "extern"
                | "async"
                | "unsafe"
                | "const"
                | "static"
                | "type"
                | "use"
                | "macro"
                | "macro_rules"
                | "let"
        );
        Self {
            start_line,
            comma_terminated,
            module: first == "mod",
            groups: Vec::new(),
            expression: false,
        }
    }

    fn step(&mut self, ch: char, previous: char) -> CfgDeclarationStep {
        match ch {
            '(' => self.groups.push(')'),
            '[' => self.groups.push(']'),
            '{' if self.groups.is_empty() => return CfgDeclarationStep::OpenBody,
            '{' => self.groups.push('}'),
            '<' if (!self.expression || previous == ':')
                && self.groups.last().is_none_or(|close| *close == '>') =>
            {
                self.groups.push('>');
            }
            '>' if self.groups.last() == Some(&'>') && !matches!(previous, '-' | '=') => {
                self.groups.pop();
            }
            ')' | ']' | '}' if self.groups.last() == Some(&ch) => {
                self.groups.pop();
            }
            ')' | ']' | '}' if self.groups.is_empty() => return CfgDeclarationStep::End(true),
            ';' if self.groups.is_empty() => return CfgDeclarationStep::End(false),
            ',' if self.groups.is_empty() && self.comma_terminated => {
                return CfgDeclarationStep::End(false);
            }
            '=' if self.groups.is_empty() => self.expression = true,
            _ => {}
        }
        CfgDeclarationStep::Continue
    }
}

/// Prove that a `cfg` attribute cannot hold when the Rust `test` flag is off.
/// Other flags and values remain unknown. In particular `any(test, unix)`
/// can hold in production, whereas `all(unix, test)` cannot.
fn cfg_attribute_requires_test(attribute: &str) -> bool {
    use syn::Meta;
    use syn::parse::Parser as _;
    use syn::punctuated::Punctuated;

    type Operands = Punctuated<Meta, syn::Token![,]>;

    fn evaluate(meta: &Meta, depth: usize) -> Option<bool> {
        if depth == 0 {
            return None;
        }
        let Meta::List(list) = meta else {
            return matches!(meta, Meta::Path(path) if path.is_ident("test")).then_some(false);
        };
        let operands = Operands::parse_terminated
            .parse2(list.tokens.clone())
            .ok()?;
        if list.path.is_ident("not") {
            return if operands.len() == 1 {
                evaluate(operands.first()?, depth - 1).map(|value| !value)
            } else {
                None
            };
        }
        let any = list.path.is_ident("any");
        if !any && !list.path.is_ident("all") {
            return None;
        }
        // `any` short-circuits on true, `all` on false. Otherwise an unknown
        // operand keeps the result unknown, including nested predicates.
        let mut result = Some(!any);
        for operand in &operands {
            let value = evaluate(operand, depth - 1);
            if value == Some(any) {
                return value;
            }
            if value.is_none() {
                result = None;
            }
        }
        result
    }

    // SourceScanner replaces every literal fragment with a quote marker.
    // Restore it as an opaque, syntactically valid string value so syn can
    // parse the predicate without treating literal contents as cfg operands.
    // Adjacent markers can be fragments of one multiline raw string.
    let mut parseable = String::with_capacity(attribute.len());
    let mut in_literal = false;
    for ch in attribute.chars() {
        if ch == '"' {
            if !in_literal {
                parseable.push_str("\"\"");
            }
            in_literal = true;
        } else {
            parseable.push(ch);
            if !ch.is_whitespace() {
                in_literal = false;
            }
        }
    }
    let Ok(Meta::List(cfg)) = syn::parse_str::<Meta>(&parseable) else {
        return false;
    };
    if !cfg.path.is_ident("cfg") {
        return false;
    }
    Operands::parse_terminated
        .parse2(cfg.tokens)
        .is_ok_and(|operands| {
            operands.len() == 1
                && operands
                    .first()
                    .is_some_and(|meta| evaluate(meta, 64) == Some(false))
        })
}

/// Build a set of 1-indexed line numbers that fall inside Rust test items.
///
/// Used by `generate_pattern_scan` to correctly classify additions inside
/// pre-existing test modules, even when the `#[cfg(test)]` annotation is
/// outside the patch hunk.
pub(super) fn build_test_line_set(content: &str) -> HashSet<usize> {
    fn attribute_flags(attribute: &str) -> (bool, bool) {
        let compact: String = attribute.chars().filter(|ch| !ch.is_whitespace()).collect();
        let path = compact.split(['(', '=']).next().unwrap_or("");
        let is_test = path == "should_panic"
            || (path.rsplit("::").next() == Some("test")
                && path.split("::").all(|segment| !segment.is_empty()));
        let cfg_test = attribute.trim() == "cfg(test)"
            || (path == "cfg"
                && compact.contains("test")
                && cfg_attribute_requires_test(attribute));
        (cfg_test, is_test)
    }

    let mut scanner = SourceScanner::default();
    let mut test_lines = HashSet::new();
    let mut in_test_block = false;
    let mut in_test_fn = false;
    let mut pending_cfg_test = false;
    let mut pending_cfg_declaration = None::<PendingCfgDeclaration>;
    let mut pending_cfg_test_semicolon: Option<CfgTestSemicolonItem> = None;
    let mut pending_test_fn = false;
    let mut brace_depth: i32 = 0;
    let mut test_block_start: i32 = 0;
    let mut test_fn_start: i32 = 0;
    let mut attribute_depth = 0usize;
    let mut attribute = String::new();
    let mut item_code = String::new();

    for (idx, line) in content.lines().enumerate() {
        let code = scanner.code_for_tokens(line);
        let mut is_test_line = in_test_block || in_test_fn || pending_cfg_test_semicolon.is_some();

        // Read outer attributes as a token group. The path names the attribute;
        // nested tokens are arguments, and their braces cannot open an item.
        // Carry the group across lines just as the source scanner carries raw
        // strings and block comments. Most lines contain no attribute at all.
        let trimmed = if attribute_depth == 0 && !code.contains('#') {
            code.trim()
        } else {
            item_code.clear();
            let mut chars = code.chars().peekable();
            while let Some(ch) = chars.next() {
                if attribute_depth > 0 {
                    match ch {
                        '[' => attribute_depth += 1,
                        ']' => {
                            attribute_depth -= 1;
                            if attribute_depth == 0 {
                                if !is_test_line {
                                    let (cfg_test, test_fn) = attribute_flags(&attribute);
                                    pending_cfg_test |= cfg_test;
                                    pending_test_fn |= test_fn;
                                }
                                attribute.clear();
                                continue;
                            }
                        }
                        _ => {}
                    }
                    attribute.push(ch);
                } else if ch == '#' {
                    while chars.peek().is_some_and(|next| next.is_whitespace()) {
                        chars.next();
                    }
                    if chars.peek() == Some(&'[') {
                        chars.next();
                        attribute_depth = 1;
                        item_code.push(' ');
                    } else {
                        item_code.push('#');
                    }
                } else {
                    item_code.push(ch);
                }
            }
            if attribute_depth > 0 {
                attribute.push(' ');
            }
            item_code.trim()
        };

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
            pending_cfg_declaration = None;
            is_test_line = true;
        }

        if pending_cfg_test && pending_cfg_declaration.is_none() && !trimmed.is_empty() {
            pending_cfg_declaration = Some(PendingCfgDeclaration::new(trimmed, idx + 1));
        }

        let mut previous = ' ';
        for (offset, ch) in trimmed.char_indices() {
            let step = pending_cfg_declaration
                .as_mut()
                .map_or(CfgDeclarationStep::Continue, |item| item.step(ch, previous));
            previous = ch;
            if let CfgDeclarationStep::End(enclosing) = step {
                if let Some(item) = pending_cfg_declaration.take()
                    && !item.module
                {
                    // The preceding lines belong to the declaration. Keep
                    // a mixed line with following code or an enclosing close
                    // in production unless the declaration occupies it.
                    let include_current = trimmed[offset + ch.len_utf8()..].trim().is_empty()
                        && (!enclosing || !trimmed[..offset].trim().is_empty());
                    test_lines.extend(item.start_line..=idx + usize::from(include_current));
                }
                pending_cfg_test = false;
                pending_test_fn = false;
            }
            match ch {
                '{' => {
                    brace_depth += 1;
                    if pending_cfg_test_semicolon.is_none() {
                        if pending_cfg_test && matches!(step, CfgDeclarationStep::OpenBody) {
                            in_test_block = true;
                            test_block_start = brace_depth;
                            pending_cfg_test = false;
                            pending_cfg_declaration = None;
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

        if is_test_line {
            test_lines.insert(idx + 1); // 1-indexed to match hunk header line numbers
        }
    }

    test_lines
}

/// Fast byte-offset to 1-indexed Git diff line lookup (`\n`-delimited).
struct LineIndex {
    line_starts: Vec<usize>,
}

impl LineIndex {
    fn new(source: &str) -> Self {
        let mut line_starts = vec![0];
        for (idx, byte) in source.bytes().enumerate() {
            if byte == b'\n' {
                line_starts.push(idx + 1);
            }
        }
        Self { line_starts }
    }

    fn line_of(&self, byte_offset: u32) -> usize {
        let offset = byte_offset as usize;
        self.line_starts.partition_point(|&start| start <= offset)
    }
}

fn js_ts_source_type(path: &str) -> SourceType {
    let lower = path.to_ascii_lowercase();
    match SourceType::from_path(&lower) {
        Ok(source_type) if source_type.is_javascript() => source_type.with_jsx(true),
        Ok(source_type) => source_type,
        Err(_) => SourceType::tsx(),
    }
}

fn statements_are_empty(statements: &[Statement<'_>]) -> bool {
    statements.iter().all(|stmt| match stmt {
        Statement::EmptyStatement(_) => true,
        Statement::BlockStatement(block) => statements_are_empty(&block.body),
        _ => false,
    })
}

fn callee_catch_property_start(expr: &Expression<'_>) -> Option<u32> {
    match expr.without_parentheses() {
        Expression::StaticMemberExpression(member) if member.property.name == "catch" => {
            Some(member.property.span.start)
        }
        Expression::ChainExpression(chain) => match &chain.expression {
            ChainElement::StaticMemberExpression(member) if member.property.name == "catch" => {
                Some(member.property.span.start)
            }
            ChainElement::TSNonNullExpression(non_null) => {
                callee_catch_property_start(&non_null.expression)
            }
            _ => None,
        },
        Expression::TSNonNullExpression(non_null) => {
            callee_catch_property_start(&non_null.expression)
        }
        _ => None,
    }
}

fn is_empty_promise_catch_argument(arg: &Argument<'_>) -> bool {
    let Some(expr) = arg.as_expression() else {
        return false;
    };
    match expr.without_parentheses() {
        Expression::ArrowFunctionExpression(arrow) => {
            !arrow.expression
                && arrow.body.directives.is_empty()
                && statements_are_empty(&arrow.body.statements)
        }
        Expression::FunctionExpression(func) => func.body.as_ref().is_some_and(|body| {
            body.directives.is_empty() && statements_are_empty(&body.statements)
        }),
        _ => false,
    }
}

fn unwrap_paren_ts_type<'borrow, 'ast>(mut ty: &'borrow TSType<'ast>) -> &'borrow TSType<'ast> {
    while let TSType::TSParenthesizedType(paren) = ty {
        ty = &paren.type_annotation;
    }
    ty
}

fn ts_type_is_any(ty: &TSType<'_>) -> bool {
    match unwrap_paren_ts_type(ty) {
        TSType::TSAnyKeyword(_) => true,
        TSType::TSArrayType(arr) => ts_type_is_any(&arr.element_type),
        TSType::TSUnionType(union) => union.types.iter().any(ts_type_is_any),
        _ => false,
    }
}

struct JsTsAstLines {
    bare_catch_lines: HashSet<usize>,
    type_cast_lines: HashSet<usize>,
}

struct JsTsAstVisitor {
    lines: LineIndex,
    bare_lines: HashSet<usize>,
    type_cast_lines: HashSet<usize>,
}

impl<'a> Visit<'a> for JsTsAstVisitor {
    fn visit_catch_clause(&mut self, it: &CatchClause<'a>) {
        if statements_are_empty(&it.body.body) {
            self.bare_lines.insert(self.lines.line_of(it.span.start));
        }
        walk::walk_catch_clause(self, it);
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        if it.arguments.len() == 1
            && let Some(catch_start) = callee_catch_property_start(&it.callee)
            && is_empty_promise_catch_argument(&it.arguments[0])
        {
            self.bare_lines.insert(self.lines.line_of(catch_start));
        }
        walk::walk_call_expression(self, it);
    }

    fn visit_ts_as_expression(&mut self, it: &TSAsExpression<'a>) {
        if ts_type_is_any(&it.type_annotation) {
            self.type_cast_lines
                .insert(self.lines.line_of(it.type_annotation.span().start));
        } else if let Expression::TSAsExpression(inner) = it.expression.without_parentheses()
            && matches!(
                unwrap_paren_ts_type(&inner.type_annotation),
                TSType::TSUnknownKeyword(_)
            )
        {
            self.type_cast_lines
                .insert(self.lines.line_of(inner.type_annotation.span().start));
            self.type_cast_lines
                .insert(self.lines.line_of(it.type_annotation.span().start));
        }
        walk::walk_ts_as_expression(self, it);
    }
}

/// Build 1-indexed line sets for a JS/TS file in a single `oxc_parser` pass:
///
/// - `bare_catch_lines`: empty `catch` blocks (`catch {}`, `catch (e) {}`) and
///   empty `.catch(<arrow-or-function-with-empty-block>)` handlers.
/// - `type_cast_lines`: unsafe `as any` (including `any[]`, `(any)`, and unions
///   containing `any`) and `as unknown as ...` assertions only (recording both
///   the `unknown` line and destination line when split across lines). Never
///   flags `import { Foo as Bar }`, `as const`, `as Partial<T>`, single
///   `as unknown`, indexed access types `T[K]`, type annotations, `satisfies`,
///   or angle-bracket assertions.
///
/// Returns `None` if `oxc_parser` panics so the caller falls back to
/// word-bounded needle matching.
fn build_js_ts_ast_lines(path: &str, content: &str) -> Option<JsTsAstLines> {
    let allocator = Allocator::default();
    let source_type = js_ts_source_type(path);
    let ret = Parser::new(&allocator, content, source_type).parse();
    if ret.panicked {
        return None;
    }

    let mut visitor = JsTsAstVisitor {
        lines: LineIndex::new(content),
        bare_lines: HashSet::new(),
        type_cast_lines: HashSet::new(),
    };
    visitor.visit_program(&ret.program);
    Some(JsTsAstLines {
        bare_catch_lines: visitor.bare_lines,
        type_cast_lines: visitor.type_cast_lines,
    })
}

fn type_cast_scope_metadata() -> serde_json::Value {
    serde_json::json!({
        "js_ts": "oxc_parser AST matching only `as any` (including `any[]`, `(any)`, and unions containing `any`) and `as unknown as ...` assertions (word-bounded fallback on parse panic); multiline double-casts record both the `unknown` line and destination line; excludes `as const`, `as Partial<T>`, single `as unknown`, `import { Foo as Bar }`, indexed access types `T[K]`, ordinary type annotations, `satisfies`, and angle-bracket assertions `<T>expr`",
        "rust": "proc_macro2 token scan matching only raw pointer `as *const` / `as *mut` casts (stateful lexical fallback on malformed files); excludes safe `as` casts (e.g. `x as usize`) and `use ... as ...` aliases",
        "other": "word-bounded substring match for `as unknown as` and `as any`",
    })
}

fn pattern_description(pattern: &str) -> &'static str {
    match pattern {
        "unwrap" => ".unwrap() calls",
        "println" => {
            "println!/print!/eprintln!/eprint! output macros (CLI entry points, and cli.rs/cli/*/output.rs/output/mod.rs/cli/*-cli/*_cli crates that have src/main.rs or src/bin/*.rs excluding */src/lib.rs, are counted in cli_intended_count)"
        }
        "dbg" => "dbg! macro debug leftover (never marked cli_intended)",
        "todo" => "todo!/TODO/FIXME/HACK/XXX markers",
        "ts-ignore" => "@ts-ignore/@ts-expect-error/@ts-nocheck suppressions",
        "eslint-disable" => "eslint-disable suppressions",
        "console" => "console.log/error/warn calls",
        "bare-catch" => {
            "empty catch handlers (AST-verified for JS/TS and PowerShell; word-bounded fallback otherwise)"
        }
        "unsafe" => "unsafe blocks and unsafe fn declarations",
        "allow-lint" => "#[allow(...)] and #![allow(...)] lint suppressions",
        "type-cast" => {
            "JS/TS: only `as any` (including `any[]`, `(any)`, and unions containing `any`) and `as unknown as ...` assertions (oxc_parser AST, fallback on parse panic); Rust: only raw pointer `as *const` / `as *mut` casts (excludes safe `as` casts and `use ... as ...` aliases)"
        }
        "expect" => "Rust .expect() calls (Rust files only)",
        "panic" => "Rust panic! macro invocations (code tokens only)",
        _ => "",
    }
}

fn counter_scopes_metadata() -> serde_json::Value {
    serde_json::json!({
        "type-cast": type_cast_scope_metadata(),
        "println": {
            "cli_intended_scope": "stdout/stderr macros (`println!`, `print!`, `eprintln!`, `eprint!`) in binary entry points (`src/main.rs`, `src/bin/`), and in `cli.rs`, `cli/`, `output.rs`/`output/mod.rs`, and workspace `cli` / `*-cli` / `*_cli` crates only when that crate has `src/main.rs` or `src/bin/*.rs` (excluding `src/lib.rs` and `*/src/lib.rs`), are counted under `cli_intended_hits` (never `prod_hits`); `dbg!` is never marked `cli_intended`",
        },
        "bare-catch": {
            "js_ts": "oxc_parser AST matching empty `catch` blocks and empty `.catch(...)` callbacks (word-bounded fallback on parse panic)",
            "powershell": "PowerShell AST/lexical empty catch scanner",
            "other": "word-bounded substring match for `catch {`, `catch()`, and `.catch(() =>`",
        },
        "expect": {
            "rust": "Rust files only (`.expect(`); excluded for JS/TS/Python assertions",
        },
    })
}

/// Scan diff patches for risky patterns in added lines.
/// Returns hits grouped by pattern type.
pub fn generate_pattern_scan(dir: &Path, diffs: &[Diff], repo: &Repository) -> Result<()> {
    let mut hits: Vec<PatternHit> = Vec::new();
    let mut binary_crate_cache: std::collections::HashMap<(String, String), bool> =
        std::collections::HashMap::new();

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
            let is_rs = Path::new(&file.path)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("rs"));
            let file_is_cli = is_rs && {
                if is_cli_entry_point(&file.path, false) {
                    true
                } else if is_cli_entry_point(&file.path, true) {
                    split_rust_crate_module(&file.path).is_some_and(|(package, _)| {
                        *binary_crate_cache
                            .entry((diff.target_commit_id.clone(), package.to_owned()))
                            .or_insert_with(|| {
                                crate_has_binary(repo, &diff.target_commit_id, package)
                            })
                    })
                } else {
                    false
                }
            };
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
            let js_ts_ast_lines = is_js_ts_path(&file.path)
                .then(|| {
                    repo.file_at_commit(&diff.target_commit_id, &file.path)
                        .ok()
                        .and_then(|content| build_js_ts_ast_lines(&file.path, &content))
                })
                .flatten();
            let pwsh_bare_catch_lines = super::patterns_pwsh::is_pwsh_path(&file.path)
                .then(|| {
                    repo.file_at_commit(&diff.target_commit_id, &file.path)
                        .ok()
                        .map(|content| super::patterns_pwsh::build_pwsh_bare_catch_lines(&content))
                })
                .flatten();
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
                let cli_output = file_is_cli && !is_test_code;
                let mut intended_output = None;

                let raw_pattern = SCAN_PATTERNS.iter().find_map(|&(name, needles)| {
                    let matched = match (
                        name,
                        &js_ts_ast_lines,
                        &pwsh_bare_catch_lines,
                        &rust_type_cast_lines,
                    ) {
                        ("expect", _, _, _) if !is_rs => false,
                        ("bare-catch", Some(ast), _, _) => ast.bare_catch_lines.contains(&line_no),
                        ("bare-catch", None, Some(bare_lines), _) => bare_lines.contains(&line_no),
                        ("type-cast", Some(ast), _, _) => ast.type_cast_lines.contains(&line_no),
                        ("type-cast", _, _, Some(cast_lines)) => cast_lines.contains(&line_no),
                        _ => needles
                            .iter()
                            .any(|needle| contains_word_bounded(content, needle)),
                    };
                    if matched && name == "println" && cli_output {
                        intended_output = Some(name);
                        return None;
                    }
                    matched.then_some(name)
                });
                // Preserve one hit per line, with unwrap first and panic second.
                let pattern = match raw_pattern {
                    Some("unwrap") => raw_pattern,
                    _ if panic_lines.contains(&line_no) => Some("panic"),
                    _ => raw_pattern.or(intended_output),
                };
                if let Some(pattern) = pattern {
                    let cli_intended = pattern == "println" && cli_output;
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
        .map(|(&k, v)| {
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
            let mut entry = serde_json::json!({
                "pattern": k,
                "description": pattern_description(k),
                "count": v.len(),
                "prod_count": prod,
                "test_count": test,
                "cli_intended_count": cli_intended,
                "files": files,
                "samples": samples,
            });
            if k == "type-cast"
                && let Some(obj) = entry.as_object_mut()
            {
                obj.insert("scope".to_string(), type_cast_scope_metadata());
            }
            entry
        })
        .collect();

    let summary: serde_json::Value = serde_json::json!({
        "total_hits": hits.len(),
        "prod_hits": prod_hits,
        "test_hits": test_hits,
        "cli_intended_hits": cli_intended_hits,
        "counter_scopes": counter_scopes_metadata(),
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
    fn pattern_scan_reports_rust_expect_like_unwrap_but_not_js_assertions() {
        let (_tmp, repo, base_id, target_id) = make_test_repo(&[
            (
                "src/lib.rs",
                "pub fn f() {}\n",
                "pub fn f(x: Option<u8>) -> u8 {\n    x.expect(\"x is set\")\n}\n",
            ),
            (
                "web/api.ts",
                "export {};\n",
                "export const check = () => request(app).get('/').expect(200);\n",
            ),
        ]);
        let out = TempDir::new().unwrap();
        let diff = make_diff_with_ids(
            base_id,
            target_id,
            vec![
                mock_file_change("src/lib.rs", FileStatus::Modified, 3, 1),
                mock_file_change("web/api.ts", FileStatus::Modified, 1, 1),
            ],
        );

        generate_pattern_scan(out.path(), &[diff], &repo).unwrap();

        let scan = fs::read_to_string(out.path().join("PATTERN_SCAN.json")).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&scan).unwrap();
        let expect = parsed["by_pattern"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["pattern"] == "expect")
            .expect("Rust .expect( is reported");
        assert_eq!(expect["count"], 1, "{parsed}");
        assert!(
            !scan.contains("web/api.ts"),
            "a JS assertion is not a panic site: {parsed}"
        );
    }

    #[test]
    fn expect_never_masks_a_pattern_the_line_already_reported() {
        let (_tmp, repo, base_id, target_id) = make_test_repo(&[(
            "src/lib.rs",
            "pub fn f() {}\n",
            "pub fn f(p: *const u8) -> u8 {\n    let v = unsafe { p.as_ref() }.expect(\"non-null\");\n    dbg!(v).checked_add(1).expect(\"fits\");\n    None::<u8>.expect(\"x\"); panic!(\"stop\");\n    v.checked_mul(2).expect(\"fits\")\n}\n",
        )]);
        let out = TempDir::new().unwrap();
        let diff = make_diff_with_ids(
            base_id,
            target_id,
            vec![mock_file_change("src/lib.rs", FileStatus::Modified, 6, 1)],
        );
        generate_pattern_scan(out.path(), &[diff], &repo).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(out.path().join("PATTERN_SCAN.json")).unwrap(),
        )
        .unwrap();
        let count = |name: &str| {
            parsed["by_pattern"]
                .as_array()
                .unwrap()
                .iter()
                .find(|p| p["pattern"] == name)
                .map_or(0, |p| p["count"].as_u64().unwrap())
        };
        assert_eq!(count("unsafe"), 1, "{parsed}");
        assert_eq!(count("dbg"), 1, "{parsed}");
        assert_eq!(count("panic"), 1, "{parsed}");
        assert_eq!(
            count("expect"),
            1,
            "only the line with nothing else: {parsed}"
        );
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
    fn build_test_line_set_parameterized_test_attributes() {
        for attribute in [
            "#[tokio::test]",
            "#[tokio::test(flavor = \"current_thread\")]",
            "#[tokio :: test(\n    flavor = \"multi_thread\",\n    worker_threads = 2,\n)]",
            "#[ignore] #[tokio::test(flavor = \"current_thread\")]",
            "#[custom::test(with = { let _ = 1; })]",
        ] {
            let content = format!(
                "fn before() {{}}\n{attribute}\nasync fn example() {{\n    let x = foo.unwrap();\n}}\nfn after() {{}}\n"
            );
            let body = attribute.lines().count() + 2;
            let set = build_test_line_set(&content);
            assert_eq!(
                set,
                HashSet::from([body, body + 1, body + 2]),
                "{attribute}"
            );
        }
    }

    #[test]
    fn build_test_line_set_ignores_test_attribute_lookalikes() {
        let content = r##"/*
#[tokio::test(flavor = "current_thread")]
*/
const EXAMPLE: &str = r#"
#[tokio::test(flavor = "current_thread")]
"#;
#[custom::test_helper]
fn prod() {}
#[custom::test_helper(mode = "current_thread")]
fn also_prod() {}
"##;
        assert!(build_test_line_set(content).is_empty());
    }

    #[test]
    fn build_test_line_set_requires_test_in_compound_cfg_predicates() {
        for (attribute, test_only) in [
            ("#[cfg(test)]", true),
            ("#[cfg(all(test, unix))]", true),
            ("#[cfg(all(unix, test))]", true),
            ("#[cfg(all(not(windows), test))]", true),
            ("#[cfg(all(unix, all(test, feature = \"x\")))]", true),
            ("#[cfg(any(all(test, unix), all(windows, test)))]", true),
            ("#[cfg(not(not(test)))]", true),
            (
                "#[cfg(unix)] #[cfg(all(\n    test,\n    feature = \"all(not(test), unix)\",\n))]",
                true,
            ),
            (
                "#[cfg(all(test, feature = r#\"example\n(not(test), unix)\"#))]",
                true,
            ),
            ("#[cfg(any(test, unix))]", false),
            ("#[cfg(all(unix, any(test, feature = \"bench\")))]", false),
            ("#[cfg(not(test))]", false),
            ("#[cfg(all(not(test), unix))]", false),
            ("#[cfg(not(all(test, unix)))]", false),
            ("#[cfg(feature = \"test\")]", false),
            (
                "#[cfg(all(unix, feature = r#\"all(test, windows)\"#))]",
                false,
            ),
            ("#[cfg_attr(test, cfg(unix))]", false),
        ] {
            let content = format!(
                "fn before() {{}}\n{attribute}\nfn guarded() {{\n    let x = foo.unwrap();\n}}\nfn after() {{}}\n"
            );
            let body = attribute.lines().count() + 2;
            let expected = if test_only {
                HashSet::from([body, body + 1, body + 2])
            } else {
                HashSet::new()
            };
            assert_eq!(build_test_line_set(&content), expected, "{attribute}");
        }
    }

    #[test]
    fn compound_cfg_test_semicolon_item_does_not_mark_the_following_production_body() {
        let content = "#[cfg(all(unix, test))]\nconst FIXTURE: &str = {\n    test_data()\n};\nfn live() { real_data() }\n";
        assert_eq!(build_test_line_set(content), HashSet::from([2, 3, 4]));
    }

    #[test]
    fn cfg_test_unit_and_tuple_structs_end_at_their_semicolon() {
        for attribute in ["#[cfg(test)]", "#[cfg(all(test, unix))]"] {
            for declaration in [
                "struct Fixture;",
                "pub(crate) struct Fixture(u8);",
                "struct Fixture<T, U>(T, U);",
                "struct Fixture(\n    [u8; { 1 }],\n    bool,\n);",
            ] {
                let content = format!(
                    "{attribute}\n{declaration}\nfn live() {{\n    real_data().unwrap();\n}}\n"
                );
                let expected: HashSet<_> = (2..2 + declaration.lines().count()).collect();
                assert_eq!(build_test_line_set(&content), expected, "{content}");
            }
        }
    }

    #[test]
    fn cfg_test_fields_variants_and_declarations_do_not_reach_the_next_item() {
        for attribute in ["#[cfg(test)]", "#[cfg(all(test, unix))]"] {
            for (prefix, field, suffix) in [
                (
                    "struct Config {",
                    "    fixture: bool,",
                    "    live: bool,\n}",
                ),
                (
                    "struct Config {",
                    "    pub fixture: bool,",
                    "    live: bool,\n}",
                ),
                ("struct Config {", "    fixture: bool", "}"),
                (
                    "struct Config {",
                    "    fixture: Result<\n        u8,\n        u8,\n    >,",
                    "    live: bool,\n}",
                ),
                ("struct Config(", "    bool,", "    bool,\n);"),
                ("struct Config(", "    bool", ");"),
                ("enum Config {", "    Fixture,", "    Live,\n}"),
                ("enum Config {", "    Fixture(u8, bool),", "    Live,\n}"),
                ("trait Config {", "    fn fixture();", "    fn live();\n}"),
                (
                    "fn config(",
                    "    fixture: bool,",
                    "    live: bool,\n) { real_data().unwrap(); }",
                ),
            ] {
                let content = format!(
                    "{prefix}\n    {attribute}\n{field}\n{suffix}\nfn live() {{\n    real_data().unwrap();\n}}\n"
                );
                let expected: HashSet<_> = (3..3 + field.lines().count()).collect();
                assert_eq!(build_test_line_set(&content), expected, "{content}");
            }
        }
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
    fn pattern_scan_cs_keeps_legacy_word_bounded_bare_catch_behavior() {
        // Non-JS/TS, non-PowerShell languages fall back to word-bounded bare-catch matching.
        let old = "class Deploy { void Run() {} }\n";
        let new = "class Deploy {\n    void Run() {\n        try {\n            InvokeStep();\n        } catch {\n            LogError(\"failed\");\n        }\n    }\n}\n";
        let (scan_json, _) = run_pattern_scan_with_review_summary(&[("src/Deploy.cs", old, new)]);

        let parsed = scan_json.expect(".cs must keep legacy word-bounded bare-catch matching");
        let entry = parsed["by_pattern"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["pattern"] == "bare-catch")
            .expect("bare-catch entry for .cs");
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

    #[test]
    fn pattern_scan_tsx_backtick_and_same_line_apostrophe_in_jsx_still_detect_bare_catch() {
        let old = "export function Help() { return null; }\n";
        let new = r#"export function Help() {
  const hint = <p>Press the ` key</p>;
  try { work(); } catch {}
  return hint;
}

export function View() { try { return <p>Couldn't load</p>; } catch {} }
"#;
        let (scan_json, _) = run_pattern_scan_with_review_summary(&[("src/Help.tsx", old, new)]);

        let parsed =
            scan_json.expect("bare catches after JSX backtick and same-line apostrophe must hit");
        assert_eq!(parsed["prod_hits"].as_u64(), Some(2));
        let entry = parsed["by_pattern"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["pattern"] == "bare-catch")
            .expect("bare-catch entry");
        assert_eq!(entry["prod_count"].as_u64(), Some(2));
    }

    #[test]
    fn pattern_scan_ts_regex_after_if_condition_and_of_division_keep_ast_sync() {
        let old = "export function run() {}\n";
        let new = r#"export function run(ready: boolean, value: string) {
  try { if (ready) /}/.test(value); } catch {}
  const of = 1;
  const n = of / 2;
  void n;
  try { work(); } catch {} // comment
}
"#;
        let (scan_json, _) =
            run_pattern_scan_with_review_summary(&[("src/RegexAndDiv.ts", old, new)]);

        let parsed =
            scan_json.expect("both bare catches must be detected without regex/division desync");
        assert_eq!(parsed["prod_hits"].as_u64(), Some(2));
        let entry = parsed["by_pattern"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["pattern"] == "bare-catch")
            .expect("bare-catch entry");
        assert_eq!(entry["prod_count"].as_u64(), Some(2));
    }

    #[test]
    fn pattern_scan_ts_unicode_line_separators_in_line_comment_execute_handler() {
        let old = "export function run() {}\n";
        let new = "export function run(handle: (e: unknown) => void) {\n\
  try {\n\
    first();\n\
  } catch (e) {\n\
    // ignored\u{2028}handle(e);\n\
  }\n\
  try {\n\
    second();\n\
  } catch (e) {\n\
    // ignored\u{2029}handle(e);\n\
  }\n\
}\n";
        let (scan_json, _) =
            run_pattern_scan_with_review_summary(&[("src/LineSeparators.ts", old, new)]);

        assert!(
            scan_json.is_none(),
            "U+2028/U+2029 terminate JS `//` comments so `handle(e);` executes and catch is NOT empty: {scan_json:?}"
        );
    }

    #[test]
    fn pattern_scan_ts_complex_return_types_generic_catch_and_utf8_polish_chars() {
        let old = "export function run() {}\n";
        let new = r#"export function run(p: Promise<void>) {
  // Polski komentarz z diakrytykami: ąęćłńóśźż ĄĘĆŁŃÓŚŹŻ
  const etykieta = "Błąd ładowania: ąęćłńóśźż";
  void etykieta;
  p.catch((): Promise<() => void> | void => {});
  p.catch(function (): {} | void {});
  p.catch<void>(() => {});
  try {
    zapisz("żółć");
  } catch {}
}
"#;
        let (scan_json, _) =
            run_pattern_scan_with_review_summary(&[("src/ComplexTypes.ts", old, new)]);

        let parsed =
            scan_json.expect("all 4 empty catches with complex TS types and UTF-8 must hit");
        assert_eq!(parsed["prod_hits"].as_u64(), Some(4));
        let entry = parsed["by_pattern"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["pattern"] == "bare-catch")
            .expect("bare-catch entry");
        assert_eq!(entry["prod_count"].as_u64(), Some(4));
    }

    #[test]
    fn w2_workspace_cli_output_classification_and_precedence() {
        assert!(is_cli_entry_point("src/main.rs", true));
        assert!(is_cli_entry_point("src/main.rs", false));
        assert!(is_cli_entry_point("src/cli.rs", true));
        assert!(!is_cli_entry_point("src/cli.rs", false));
        assert!(is_cli_entry_point("src/bin/tool.rs", true));
        assert!(is_cli_entry_point("src/bin/tool.rs", false));
        assert!(is_cli_entry_point("src/cli/cmd.rs", true));
        assert!(!is_cli_entry_point("src/cli/cmd.rs", false));
        assert!(is_cli_entry_point("crates/app/src/main.rs", true));
        assert!(is_cli_entry_point("crates/app/src/cli.rs", true));
        assert!(is_cli_entry_point("crates/foo-cli/src/cmd.rs", true));
        assert!(!is_cli_entry_point("crates/foo-cli/src/cmd.rs", false));
        assert!(is_cli_entry_point("crates/foo_cli/src/cmd.rs", true));
        assert!(is_cli_entry_point("crates/cli/src/cmd.rs", true));
        assert!(is_cli_entry_point("src/output.rs", true));
        assert!(!is_cli_entry_point("src/output.rs", false));
        assert!(is_cli_entry_point("crates/app/src/output.rs", true));
        assert!(!is_cli_entry_point("crates/app/src/output.rs", false));
        assert!(is_cli_entry_point("crates/app/src/output/mod.rs", true));
        assert!(!is_cli_entry_point("crates/app/src/output/mod.rs", false));
        assert!(!is_cli_entry_point("src/lib.rs", true));
        assert!(!is_cli_entry_point("crates/foo-cli/src/lib.rs", true));
        assert!(!is_cli_entry_point("crates/foo_cli/src/lib.rs", true));
        assert!(!is_cli_entry_point("crates/cli/src/lib.rs", true));
        assert!(!is_cli_entry_point("crates/core/src/lib.rs", true));

        let (parsed, _) = run_pattern_scan_with_review_summary(&[
            ("src/bin/x.rs", "", "pub fn f() { println!(\"ok\"); }\n"),
            ("src/cli/cmd.rs", "", "pub fn f() { eprintln!(\"ok\"); }\n"),
            ("crates/foo-cli/src/main.rs", "", "fn main() {}\n"),
            (
                "crates/foo-cli/src/cmd.rs",
                "",
                "pub fn f() { println!(\"ok\"); }\n",
            ),
            ("crates/app/src/main.rs", "", "fn main() {}\n"),
            (
                "crates/app/src/output.rs",
                "",
                "pub fn f() { println!(\"ok\"); }\n",
            ),
            (
                "crates/app/src/output/mod.rs",
                "",
                "pub fn f() { eprintln!(\"ok\"); }\n",
            ),
            (
                "crates/foo-cli/src/lib.rs",
                "",
                "pub fn f() { println!(\"prod\"); }\n",
            ),
            (
                "crates/core/src/lib.rs",
                "",
                "pub fn f() { println!(\"prod\"); }\n",
            ),
            (
                "crates/foo-cli/src/debug.rs",
                "",
                "pub fn f(x: Option<u8>) {\n    dbg!(x);\n    println!(\"{:?}\", dbg!(x));\n    println!(\"{}\", x.unwrap());\n}\n",
            ),
        ]);

        let parsed = parsed.expect("PATTERN_SCAN.json must be emitted");
        assert_eq!(parsed["cli_intended_hits"].as_u64(), Some(5), "{parsed}");
        assert_eq!(parsed["prod_hits"].as_u64(), Some(5), "{parsed}");
        assert_eq!(parsed["test_hits"].as_u64(), Some(0), "{parsed}");

        let patterns = parsed["by_pattern"].as_array().unwrap();
        let println_entry = patterns
            .iter()
            .find(|e| e["pattern"] == "println")
            .expect("println entry");
        assert_eq!(println_entry["cli_intended_count"].as_u64(), Some(5));
        assert_eq!(println_entry["prod_count"].as_u64(), Some(2));
        let println_files = println_entry["files"].as_array().unwrap();
        assert!(
            println_files
                .iter()
                .any(|v| v == "crates/foo-cli/src/lib.rs")
        );
        assert!(println_files.iter().any(|v| v == "crates/core/src/lib.rs"));

        let dbg_entry = patterns
            .iter()
            .find(|e| e["pattern"] == "dbg")
            .expect("dbg entry");
        assert_eq!(dbg_entry["cli_intended_count"].as_u64(), Some(0));
        assert_eq!(dbg_entry["prod_count"].as_u64(), Some(2));

        let unwrap_entry = patterns
            .iter()
            .find(|e| e["pattern"] == "unwrap")
            .expect("unwrap entry");
        assert_eq!(unwrap_entry["cli_intended_count"].as_u64(), Some(0));
        assert_eq!(unwrap_entry["prod_count"].as_u64(), Some(1));
    }

    #[test]
    fn w2_ts_oxc_type_cast_variants_and_exclusions() {
        let noisy_but_safe = r#"import { Foo as Bar } from "./foo";
type Indexed = Bar["id"];
const c = { ok: true } as const;
const p = ({} as Partial<Bar>);
const u = (c as unknown);
const s = ({ ok: true } satisfies { ok: boolean });
const text = "x as any and y as unknown as Foo";
// x as any
/* y as unknown as Foo */
export type Exposed = Indexed;
export { c, p, u, s, text };
"#;
        let (safe_scan, _) =
            run_pattern_scan_with_review_summary(&[("src/safe.ts", "", noisy_but_safe)]);
        assert!(
            safe_scan.is_none(),
            "non-unsafe TS `as`/imports/satisfies/strings/comments must not trigger: {safe_scan:?}"
        );

        let unsafe_casts = r#"export function casts(x: unknown) {
  const a = x as any;
  const b = x as any[];
  const c = x as (any);
  const d = x as string | any;
  const e = x as unknown as { id: string };
  const f = x as
    unknown as
    { name: string };
  return [a, b, c, d, e, f];
}
"#;
        let lines = build_js_ts_ast_lines("src/unsafe.ts", unsafe_casts)
            .expect("oxc_parser must succeed")
            .type_cast_lines;
        assert_eq!(lines, HashSet::from([2, 3, 4, 5, 6, 8, 9]));

        let (unsafe_scan, _) =
            run_pattern_scan_with_review_summary(&[("src/unsafe.ts", "", unsafe_casts)]);
        let parsed = unsafe_scan.expect("unsafe TS casts must emit PATTERN_SCAN.json");
        let entry = parsed["by_pattern"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["pattern"] == "type-cast")
            .expect("type-cast entry");
        assert_eq!(entry["prod_count"].as_u64(), Some(7), "{parsed}");
        assert!(entry["description"].as_str().unwrap().contains("any[]"));
        assert!(
            entry["scope"]["js_ts"]
                .as_str()
                .unwrap()
                .contains("multiline")
        );
    }

    #[test]
    fn w2_pattern_scan_emits_counter_scopes_even_without_type_cast_hits() {
        let (parsed, _) = run_pattern_scan_with_review_summary(&[(
            "src/todo_only.rs",
            "",
            "// TODO: follow up\npub fn work() {}\n",
        )]);
        let parsed = parsed.expect("todo hit emits PATTERN_SCAN.json");
        let scopes = parsed["counter_scopes"]
            .as_object()
            .expect("counter_scopes object");
        assert!(scopes.contains_key("type-cast"), "{parsed}");
        assert!(scopes.contains_key("println"), "{parsed}");
        assert!(scopes.contains_key("bare-catch"), "{parsed}");
        assert!(scopes.contains_key("expect"), "{parsed}");
        assert!(
            scopes["type-cast"]["js_ts"]
                .as_str()
                .unwrap()
                .contains("as unknown as")
        );
        assert!(
            parsed["by_pattern"]
                .as_array()
                .unwrap()
                .iter()
                .all(|e| e["pattern"] != "type-cast")
        );
        assert!(pattern_description("type-cast").contains("as any"));
    }

    // The tests below were written during a read-only review of PR #132.
    // NOT RUN: no compiler was allowed.

    /// Expected to fail at dcc2e45, passes on fee75e56. Neither crate has a
    /// binary. A repair that looks for one must also add a `main.rs` to the
    /// fixtures of `w2_workspace_cli_output_classification_and_precedence`.
    #[test]
    fn review132_library_output_is_not_intended_cli_output() {
        let leftover = "pub fn f() { println!(\"leftover\"); }\n";
        for (root, module) in [
            ("crates/report/src/lib.rs", "crates/report/src/output.rs"),
            (
                "crates/redis-cli/src/lib.rs",
                "crates/redis-cli/src/pool.rs",
            ),
        ] {
            let (parsed, _) = run_pattern_scan_with_review_summary(&[
                (root, "", "pub mod inner;\n"),
                (module, "", leftover),
            ]);
            let parsed = parsed.expect("PATTERN_SCAN.json must be emitted");
            assert_eq!(parsed["prod_hits"].as_u64(), Some(1), "{module}: {parsed}");
        }
    }

    /// Control, expected to pass: a file OXC gives up on is still counted by
    /// the text fallback, not as zero.
    #[test]
    fn review132_unparseable_typescript_is_counted_by_the_fallback() {
        let broken = "const value = (input as any;\n";
        assert!(build_js_ts_ast_lines("src/broken.ts", broken).is_none());
        let (parsed, _) = run_pattern_scan_with_review_summary(&[("src/broken.ts", "", broken)]);
        let parsed = parsed.expect("PATTERN_SCAN.json must be emitted");
        assert_eq!(parsed["prod_hits"].as_u64(), Some(1), "{parsed}");
    }
}
