//! PowerShell lexical and structural `bare-catch` detection for `.ps1` / `.psm1`.
//!
//! In PowerShell, `catch { ... }` without an explicit exception variable is
//! idiomatic error handling (errors are available via `$_` / `$PSItem`, or
//! handled by rethrowing, exiting, or setting state). Flagging every `catch {`
//! line as a bare catch creates false positives on handled blocks.
//!
//! This module tokenizes PowerShell source in a single UTF-8-safe pass and
//! parses `try { ... } catch [Types]? { ... }` chains so only `catch` clauses
//! with zero executable tokens (whitespace, comments, and bare `;` only) are
//! reported as `bare-catch`.

use std::collections::HashSet;
use std::path::Path;

/// Returns `true` when `path` is a PowerShell script or module (`.ps1` / `.psm1`,
/// case-insensitive).
pub(super) fn is_pwsh_path(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("ps1") || ext.eq_ignore_ascii_case("psm1"))
}

/// Returns the set of 1-indexed line numbers where an empty PowerShell `catch`
/// clause begins (the line of the `catch` keyword).
///
/// A `catch` clause is empty iff its `{ ... }` body contains zero executable
/// tokens after filtering whitespace, `#` / `<# ... #>` comments, and bare `;`
/// statement separators. Handled blocks (`catch { throw }`, `catch { exit 1 }`,
/// `catch { $failed = $true }`, etc.) are never flagged.
pub(super) fn build_pwsh_bare_catch_lines(content: &str) -> HashSet<usize> {
    let src = content.strip_prefix('\u{FEFF}').unwrap_or(content);
    let tokens = PwshLexer::new(src).lex_all();
    find_empty_catch_lines(&tokens)
}

/// PowerShell §2.3.5.2 single-quote delimiter family.
fn is_single_quote(ch: char) -> bool {
    matches!(ch, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}')
}

/// PowerShell §2.3.5.2 double-quote delimiter family.
fn is_double_quote(ch: char) -> bool {
    matches!(ch, '"' | '\u{201C}' | '\u{201D}' | '\u{201E}')
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QuoteFamily {
    Single,
    Double,
}

impl QuoteFamily {
    fn matches(self, ch: char) -> bool {
        match self {
            Self::Single => is_single_quote(ch),
            Self::Double => is_double_quote(ch),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LexMode {
    Code { paren_depth: usize },
    DoubleQuoted,
    HereDoubleQuoted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenKind<'a> {
    Word(&'a str),
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    Comma,
    Semicolon,
    MemberAccess,
    Other,
}

#[derive(Debug, Clone, Copy)]
struct Token<'a> {
    kind: TokenKind<'a>,
    line: usize,
    /// True if this token starts a new statement (start of input, after a
    /// non-continued newline, or after `;`, `{`, `(`, `$(`, `|`, `&`).
    at_statement_start: bool,
    /// True if a non-continued newline occurred immediately before this token.
    preceded_by_newline: bool,
}

struct PwshLexer<'a> {
    src: &'a str,
    pos: usize,
    line: usize,
    at_line_start: bool,
    prev_allows_comment: bool,
    at_statement_start: bool,
    preceded_by_newline: bool,
    modes: Vec<LexMode>,
}

impl<'a> PwshLexer<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            pos: 0,
            line: 1,
            at_line_start: true,
            prev_allows_comment: true,
            at_statement_start: true,
            preceded_by_newline: false,
            modes: vec![LexMode::Code { paren_depth: 0 }],
        }
    }

    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn peek_second(&self) -> Option<char> {
        let mut chars = self.rest().chars();
        chars.next()?;
        chars.next()
    }

    fn advance_char(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += ch.len_utf8();
        if ch == '\n' {
            self.line += 1;
            self.at_line_start = true;
        } else {
            self.at_line_start = false;
        }
        Some(ch)
    }

    fn advance_ascii(&mut self, n: usize) {
        self.pos += n;
        self.at_line_start = false;
    }

    fn push_token(&mut self, tokens: &mut Vec<Token<'a>>, kind: TokenKind<'a>, line: usize) {
        tokens.push(Token {
            kind,
            line,
            at_statement_start: self.at_statement_start,
            preceded_by_newline: self.preceded_by_newline,
        });
        self.at_statement_start = matches!(kind, TokenKind::Semicolon | TokenKind::LBrace);
        self.preceded_by_newline = false;
    }

    fn consume_newline(&mut self) -> bool {
        if self.rest().starts_with("\r\n") {
            self.pos += 2;
            self.line += 1;
            self.at_line_start = true;
            true
        } else if self.rest().starts_with('\n') {
            self.pos += 1;
            self.line += 1;
            self.at_line_start = true;
            true
        } else {
            false
        }
    }

    /// Matches PowerShell §2.3.5.2 here-string opener `@<quote>[ \t]*\r?\n`
    /// (supporting both ASCII and Unicode smart quotes) and returns the total
    /// UTF-8 byte length to advance past the newline.
    fn here_string_open_len(&self, family: QuoteFamily) -> Option<usize> {
        let rest = self.rest();
        let after_at = rest.strip_prefix('@')?;
        let quote_ch = after_at.chars().next()?;
        if !family.matches(quote_ch) {
            return None;
        }
        let mut idx = 1 + quote_ch.len_utf8();
        let bytes = rest.as_bytes();
        while idx < bytes.len() && matches!(bytes[idx], b' ' | b'\t') {
            idx += 1;
        }
        if bytes.get(idx) == Some(&b'\r') && bytes.get(idx + 1) == Some(&b'\n') {
            Some(idx + 2)
        } else if bytes.get(idx) == Some(&b'\n') {
            Some(idx + 1)
        } else {
            None
        }
    }

    /// Matches PowerShell §2.3.5.2 column-0 here-string closer `<quote>@` for
    /// any delimiter in `family` and returns its UTF-8 byte length.
    fn here_string_close_len(&self, family: QuoteFamily) -> Option<usize> {
        let rest = self.rest();
        let quote_ch = rest.chars().next()?;
        if !family.matches(quote_ch) {
            return None;
        }
        let qlen = quote_ch.len_utf8();
        if rest[qlen..].starts_with('@') {
            Some(qlen + 1)
        } else {
            None
        }
    }

    fn lex_all(mut self) -> Vec<Token<'a>> {
        let mut tokens = Vec::new();
        while self.pos < self.src.len() {
            match self.modes.last().copied() {
                Some(LexMode::Code { .. }) => self.lex_code(&mut tokens),
                Some(LexMode::DoubleQuoted) => self.lex_double_quoted(&mut tokens),
                Some(LexMode::HereDoubleQuoted) => self.lex_here_double_quoted(&mut tokens),
                None => break,
            }
        }
        tokens
    }

    fn lex_double_quoted(&mut self, tokens: &mut Vec<Token<'a>>) {
        while let Some(ch) = self.peek() {
            if ch == '`' {
                self.advance_char();
                let _ = self.advance_char();
            } else if is_double_quote(ch) {
                self.advance_char();
                if self.peek().is_some_and(is_double_quote) {
                    self.advance_char();
                } else {
                    self.modes.pop();
                    self.prev_allows_comment = false;
                    return;
                }
            } else if ch == '$' && self.peek_second() == Some('(') {
                let line = self.line;
                self.advance_ascii(2);
                self.push_token(tokens, TokenKind::Other, line);
                self.at_statement_start = true;
                self.modes.push(LexMode::Code { paren_depth: 1 });
                self.prev_allows_comment = true;
                return;
            } else {
                self.advance_char();
            }
        }
    }

    fn lex_here_double_quoted(&mut self, tokens: &mut Vec<Token<'a>>) {
        while self.pos < self.src.len() {
            if self.at_line_start
                && let Some(close_len) = self.here_string_close_len(QuoteFamily::Double)
            {
                self.pos += close_len;
                self.at_line_start = false;
                self.modes.pop();
                self.prev_allows_comment = false;
                return;
            }
            let Some(ch) = self.peek() else {
                break;
            };
            match ch {
                '`' => {
                    self.advance_char();
                    let _ = self.advance_char();
                }
                '$' if self.peek_second() == Some('(') => {
                    let line = self.line;
                    self.advance_ascii(2);
                    self.push_token(tokens, TokenKind::Other, line);
                    self.at_statement_start = true;
                    self.modes.push(LexMode::Code { paren_depth: 1 });
                    self.prev_allows_comment = true;
                    return;
                }
                _ => {
                    self.advance_char();
                }
            }
        }
    }

    fn lex_code(&mut self, tokens: &mut Vec<Token<'a>>) {
        while let Some(ch) = self.peek() {
            if ch.is_whitespace() {
                self.advance_char();
                if ch == '\n' {
                    self.at_statement_start = true;
                    self.preceded_by_newline = true;
                }
                self.prev_allows_comment = true;
                continue;
            }

            // Block comment `<# ... #>` (non-nesting in PowerShell; only starts on a token
            // boundary, not glued inside a bareword/argument like `Write-Output foo<#`).
            if self.prev_allows_comment && self.rest().starts_with("<#") {
                self.advance_ascii(2);
                while self.pos < self.src.len() {
                    if self.rest().starts_with("#>") {
                        self.advance_ascii(2);
                        break;
                    }
                    self.advance_char();
                }
                self.prev_allows_comment = true;
                continue;
            }

            // Line comment `# ...` (only on a token boundary, not inside barewords/URLs).
            if ch == '#' && self.prev_allows_comment {
                while let Some(c) = self.peek() {
                    if c == '\n' {
                        break;
                    }
                    self.advance_char();
                }
                continue;
            }

            // Here-strings `@<sq>[ \t]*\r?\n...\n<sq>@` and `@<dq>[ \t]*\r?\n...\n<dq>@`
            // (PowerShell Language Specification §2.3.5.2, ASCII and smart quotes).
            if ch == '@' {
                if let Some(open_len) = self.here_string_open_len(QuoteFamily::Single) {
                    let line = self.line;
                    self.pos += open_len;
                    self.line += 1;
                    self.at_line_start = true;
                    self.push_token(tokens, TokenKind::Other, line);
                    while self.pos < self.src.len() {
                        if self.at_line_start
                            && let Some(close_len) = self.here_string_close_len(QuoteFamily::Single)
                        {
                            self.pos += close_len;
                            self.at_line_start = false;
                            break;
                        }
                        self.advance_char();
                    }
                    self.prev_allows_comment = false;
                    continue;
                }
                if let Some(open_len) = self.here_string_open_len(QuoteFamily::Double) {
                    let line = self.line;
                    self.pos += open_len;
                    self.line += 1;
                    self.at_line_start = true;
                    self.push_token(tokens, TokenKind::Other, line);
                    self.modes.push(LexMode::HereDoubleQuoted);
                    return;
                }
            }

            // Single-quoted string (ASCII `'` or Unicode smart single quotes; only doubled quote escapes).
            if is_single_quote(ch) {
                let line = self.line;
                self.advance_char();
                self.push_token(tokens, TokenKind::Other, line);
                while let Some(c) = self.peek() {
                    if is_single_quote(c) {
                        self.advance_char();
                        if self.peek().is_some_and(is_single_quote) {
                            self.advance_char();
                        } else {
                            break;
                        }
                    } else {
                        self.advance_char();
                    }
                }
                self.prev_allows_comment = false;
                continue;
            }

            // Double-quoted string (ASCII `"` or Unicode smart double quotes).
            if is_double_quote(ch) {
                let line = self.line;
                self.advance_char();
                self.push_token(tokens, TokenKind::Other, line);
                self.modes.push(LexMode::DoubleQuoted);
                return;
            }

            // Backtick in Code: line continuation or escaped literal.
            if ch == '`' {
                let line = self.line;
                self.advance_ascii(1);
                if self.consume_newline() {
                    self.prev_allows_comment = true;
                } else {
                    let _ = self.advance_char();
                    self.push_token(tokens, TokenKind::Other, line);
                    self.prev_allows_comment = false;
                }
                continue;
            }

            // Parentheses (balance `$(...)` subexpression frames inside strings).
            if ch == '(' {
                let line = self.line;
                self.advance_ascii(1);
                if let Some(LexMode::Code { paren_depth }) = self.modes.last_mut()
                    && *paren_depth > 0
                {
                    *paren_depth += 1;
                }
                self.push_token(tokens, TokenKind::Other, line);
                self.at_statement_start = true;
                self.prev_allows_comment = true;
                continue;
            }
            if ch == ')' {
                let line = self.line;
                self.advance_ascii(1);
                self.push_token(tokens, TokenKind::Other, line);
                self.prev_allows_comment = true;
                if let Some(LexMode::Code { paren_depth }) = self.modes.last_mut()
                    && *paren_depth > 0
                {
                    *paren_depth -= 1;
                    if *paren_depth == 0 {
                        self.modes.pop();
                        return;
                    }
                }
                continue;
            }

            // Variables `${...}` and `$ident`.
            if ch == '$' {
                let line = self.line;
                if self.rest().starts_with("${") {
                    self.advance_ascii(2);
                    while let Some(c) = self.peek() {
                        if c == '`' {
                            self.advance_char();
                            let _ = self.advance_char();
                        } else if c == '}' {
                            self.advance_ascii(1);
                            break;
                        } else {
                            self.advance_char();
                        }
                    }
                    self.push_token(tokens, TokenKind::Other, line);
                    self.prev_allows_comment = false;
                    continue;
                }
                if self
                    .peek_second()
                    .is_some_and(|c| c.is_alphanumeric() || c == '_' || c == ':')
                {
                    self.advance_ascii(1);
                    while self
                        .peek()
                        .is_some_and(|c| c.is_alphanumeric() || c == '_' || c == ':')
                    {
                        self.advance_char();
                    }
                    self.push_token(tokens, TokenKind::Other, line);
                    self.prev_allows_comment = false;
                    continue;
                }
                self.advance_ascii(1);
                self.push_token(tokens, TokenKind::Other, line);
                self.prev_allows_comment = false;
                continue;
            }

            // Stop-parsing marker `--%` on a token boundary: consumes the rest of the line
            // verbatim up to (without consuming) `\r` / `\n`, preventing unclosed quotes or
            // comment markers on that line from corrupting subsequent lines.
            if self.prev_allows_comment
                && self.rest().starts_with("--%")
                && self.rest()[3..]
                    .chars()
                    .next()
                    .is_none_or(|c| matches!(c, ' ' | '\t' | '\r' | '\n'))
            {
                let line = self.line;
                self.advance_ascii(3);
                while let Some(c) = self.peek() {
                    if matches!(c, '\r' | '\n') {
                        break;
                    }
                    self.advance_char();
                }
                self.push_token(tokens, TokenKind::Other, line);
                self.prev_allows_comment = false;
                continue;
            }

            // Parameters `-Name` (protects `Invoke-Foo -Catch {}`).
            if ch == '-'
                && self
                    .peek_second()
                    .is_some_and(|c| c.is_alphabetic() || c == '_')
            {
                let line = self.line;
                self.advance_ascii(1);
                while self
                    .peek()
                    .is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '-')
                {
                    self.advance_char();
                }
                self.push_token(tokens, TokenKind::Other, line);
                self.prev_allows_comment = false;
                continue;
            }

            // Member access `::` and `.`.
            if ch == ':' && self.peek_second() == Some(':') {
                let line = self.line;
                self.advance_ascii(2);
                self.push_token(tokens, TokenKind::MemberAccess, line);
                self.prev_allows_comment = false;
                continue;
            }
            if ch == '.' {
                let line = self.line;
                self.advance_ascii(1);
                self.push_token(tokens, TokenKind::MemberAccess, line);
                self.prev_allows_comment = false;
                continue;
            }

            let line = self.line;
            match ch {
                '{' => {
                    self.advance_ascii(1);
                    self.push_token(tokens, TokenKind::LBrace, line);
                    self.prev_allows_comment = true;
                    continue;
                }
                '}' => {
                    self.advance_ascii(1);
                    self.push_token(tokens, TokenKind::RBrace, line);
                    self.prev_allows_comment = true;
                    continue;
                }
                '[' => {
                    self.advance_ascii(1);
                    self.push_token(tokens, TokenKind::LBracket, line);
                    self.prev_allows_comment = true;
                    continue;
                }
                ']' => {
                    self.advance_ascii(1);
                    self.push_token(tokens, TokenKind::RBracket, line);
                    self.prev_allows_comment = true;
                    continue;
                }
                ',' => {
                    self.advance_ascii(1);
                    self.push_token(tokens, TokenKind::Comma, line);
                    self.prev_allows_comment = true;
                    continue;
                }
                ';' => {
                    self.advance_ascii(1);
                    self.push_token(tokens, TokenKind::Semicolon, line);
                    self.prev_allows_comment = true;
                    continue;
                }
                '|' | '&' => {
                    self.advance_ascii(1);
                    self.push_token(tokens, TokenKind::Other, line);
                    self.at_statement_start = true;
                    self.prev_allows_comment = true;
                    continue;
                }
                '=' => {
                    self.advance_ascii(1);
                    self.push_token(tokens, TokenKind::Other, line);
                    self.prev_allows_comment = true;
                    continue;
                }
                _ => {}
            }

            // Words: start with alphabetic or `_`, continue with `[alnum | '_' | '-']`.
            if ch.is_alphabetic() || ch == '_' {
                let start = self.pos;
                self.advance_char();
                while self
                    .peek()
                    .is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '-')
                {
                    self.advance_char();
                }
                self.push_token(tokens, TokenKind::Word(&self.src[start..self.pos]), line);
                self.prev_allows_comment = false;
                continue;
            }

            self.advance_char();
            self.push_token(tokens, TokenKind::Other, line);
            self.prev_allows_comment = false;
        }
    }
}

fn build_matching_closes(tokens: &[Token<'_>]) -> Vec<Option<usize>> {
    let mut matching = vec![None; tokens.len()];
    let mut brace_stack: Vec<usize> = Vec::new();
    let mut bracket_stack: Vec<usize> = Vec::new();

    for (idx, token) in tokens.iter().enumerate() {
        match token.kind {
            TokenKind::LBrace => brace_stack.push(idx),
            TokenKind::RBrace => {
                if let Some(open) = brace_stack.pop() {
                    matching[open] = Some(idx);
                }
            }
            TokenKind::LBracket => bracket_stack.push(idx),
            TokenKind::RBracket => {
                if let Some(open) = bracket_stack.pop() {
                    matching[open] = Some(idx);
                }
            }
            _ => {}
        }
    }

    matching
}

fn is_non_statement_try_prefix(prev: Option<&Token<'_>>, try_tok: &Token<'_>) -> bool {
    match prev {
        Some(Token {
            kind: TokenKind::MemberAccess,
            ..
        }) => true,
        Some(Token {
            kind: TokenKind::Word(w),
            at_statement_start: true,
            ..
        }) if !try_tok.preceded_by_newline => {
            w.eq_ignore_ascii_case("function")
                || w.eq_ignore_ascii_case("filter")
                || w.eq_ignore_ascii_case("workflow")
        }
        _ => false,
    }
}

fn parse_catch_type_list(
    tokens: &[Token<'_>],
    matching: &[Option<usize>],
    mut idx: usize,
    end: usize,
) -> Option<usize> {
    if idx < end && tokens[idx].kind == TokenKind::LBracket {
        loop {
            if idx >= end || tokens[idx].kind != TokenKind::LBracket {
                return None;
            }
            let close = matching[idx]?;
            if close >= end {
                return None;
            }
            idx = close + 1;
            if idx < end && tokens[idx].kind == TokenKind::Comma {
                idx += 1;
            } else {
                break;
            }
        }
    }
    Some(idx)
}

fn find_empty_catch_lines(tokens: &[Token<'_>]) -> HashSet<usize> {
    let mut bare_lines = HashSet::new();
    let matching = build_matching_closes(tokens);
    let mut worklist: Vec<(usize, usize)> = vec![(0, tokens.len())];

    while let Some((start, end)) = worklist.pop() {
        let mut i = start;
        while i < end {
            let is_try_word = matches!(
                tokens[i].kind,
                TokenKind::Word(w) if w.eq_ignore_ascii_case("try")
            );
            let prev_tok = if i > start {
                Some(&tokens[i - 1])
            } else {
                None
            };

            if is_try_word
                && !is_non_statement_try_prefix(prev_tok, &tokens[i])
                && i + 1 < end
                && tokens[i + 1].kind == TokenKind::LBrace
                && let Some(try_close) = matching[i + 1]
                && try_close < end
            {
                if i + 2 < try_close {
                    worklist.push((i + 2, try_close));
                }

                i = try_close + 1;
                while i < end
                    && matches!(
                        tokens[i].kind,
                        TokenKind::Word(w) if w.eq_ignore_ascii_case("catch")
                    )
                {
                    let catch_line = tokens[i].line;
                    let Some(brace_idx) = parse_catch_type_list(tokens, &matching, i + 1, end)
                    else {
                        i += 1;
                        break;
                    };
                    if brace_idx < end
                        && tokens[brace_idx].kind == TokenKind::LBrace
                        && let Some(catch_close) = matching[brace_idx]
                        && catch_close < end
                    {
                        let body_start = brace_idx + 1;
                        let is_empty = tokens[body_start..catch_close]
                            .iter()
                            .all(|t| matches!(t.kind, TokenKind::Semicolon));
                        if is_empty {
                            bare_lines.insert(catch_line);
                        } else {
                            worklist.push((body_start, catch_close));
                        }
                        i = catch_close + 1;
                    } else {
                        i += 1;
                        break;
                    }
                }
                continue;
            }

            i += 1;
        }
    }

    bare_lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::artifacts::signal::generate_pattern_scan;
    use crate::artifacts::signal::test_helpers::{
        make_diff_with_ids, make_test_repo, mock_file_change,
    };
    use crate::git::{FileChange, FileStatus};
    use crate::owned_output::fs;
    use tempfile::TempDir;

    fn lines(src: &str) -> Vec<usize> {
        let mut out: Vec<usize> = build_pwsh_bare_catch_lines(src).into_iter().collect();
        out.sort_unstable();
        out
    }

    #[test]
    fn is_pwsh_path_matches_ps1_and_psm1_case_insensitively() {
        assert!(is_pwsh_path("scripts/windows-release.ps1"));
        assert!(is_pwsh_path("scripts/WINDOWS-RELEASE.PS1"));
        assert!(is_pwsh_path("scripts/lib/helper.psm1"));
        assert!(is_pwsh_path("scripts/lib/Helper.PsM1"));
        assert!(!is_pwsh_path("scripts/manifest.psd1"));
        assert!(!is_pwsh_path("scripts/test-swift.sh"));
        assert!(!is_pwsh_path("src/main.rs"));
    }

    #[test]
    fn reproducer_test_windows_store_lane_with_bom_crlf_and_doubled_quotes() {
        let script = concat!(
            "\u{FEFF}$ErrorActionPreference = \"Stop\"\r\n",
            "try {\r\n",
            "    Invoke-StoreCheck -Arg \"Path: \"\"C:\\Program Files\\App\"\"\"\r\n",
            "} catch {\r\n",
            "    Write-Error \"Store lane failed: $($_.Exception.Message)\"\r\n",
            "    exit 1\r\n",
            "}\r\n",
        );
        assert!(lines(script).is_empty());
    }

    #[test]
    fn handled_catch_blocks_without_dollar_underscore_are_not_flagged() {
        let script = r#"
try { Do-A } catch { throw }
try { Do-B } catch { Write-Error "x"; exit 1 }
try { Do-C } catch { $failed = $true }
try { Do-D } catch { return $false }
try { Do-E } catch { "fallback" }
"#;
        assert!(lines(script).is_empty());
    }

    #[test]
    fn empty_catch_variants_are_detected_on_catch_line() {
        let script = concat!(
            "try { A } catch {}\n",                      // line 1
            "try { B } catch {   \n}\n",                 // line 2
            "try { C } catch { # swallow\n}\n",          // line 4
            "try { D } catch { <# block comment #> }\n", // line 6
            "try { E } catch { ; ; }\n",                 // line 7
            "try\n{\n    F\n}\ncatch\n{\n}\n",           // line 12
            "try { G } catch [System.IO.IOException], [System.UnauthorizedAccessException] {}\n", // line 15
            "try { H } catch [System.Collections.Generic.List[string]] { ; }\n", // line 16
            "try { I } catch [System.Exception[]] { # nope\n}\n",                // line 17
            "TRY { J } CATCH {}\n",                                              // line 19
        );
        assert_eq!(lines(script), vec![1, 2, 4, 6, 7, 12, 15, 16, 17, 19]);
    }

    #[test]
    fn multi_catch_chain_and_nested_try_catch_finally() {
        let script = concat!(
            "try {\n",                                           // 1
            "    try { InnerTry } catch {}\n",                   // 2 -> hit
            "} catch [System.IO.IOException] {\n",               // 3 -> handled
            "    try { InnerCatch } catch { # ignored\n    }\n", // 4 -> hit
            "} catch {\n",                                       // 6 -> hit
            "} finally {\n",                                     // 7
            "    try { Cleanup } catch {}\n",                    // 8 -> hit
            "}\n",                                               // 9
        );
        assert_eq!(lines(script), vec![2, 4, 6, 8]);
    }

    #[test]
    fn single_and_double_quoted_strings_and_escapes() {
        let script = concat!(
            "$a = 'C:\\path\\'\n",
            "$b = 'don''t try { x } catch {}'\n",
            "$c = \"C:\\path\\\"\n",
            "$d = \"`\"\"\n",
            "$e = \"``\"\n",
            "$f = \"Path: $(Join-Path $tmp \"file.txt\")\"\n",
            "$g = \"try { x } catch {}\"\n",
            "$h = \"`$(try { x } catch {})\"\n",
            "$i = \"$(try { x } catch {})\"\n", // line 9 -> hit
            "$j = \"Sum: $((1 + 2)) $(try { y } catch {})\"\n", // line 10 -> hit
            "try `\n{\n    $a\n} catch `\n{\n}\n", // line 14 -> hit
        );
        assert_eq!(lines(script), vec![9, 10, 14]);
    }

    #[test]
    fn here_strings_with_indented_false_terminators_and_subexpressions() {
        let script = concat!(
            "$single = @'\n",                  // 1
            "  '@\n",                          // 2 (indented - does NOT close)
            "try { x } catch {}\n",            // 3 (inside single here-string)
            "$(try { x } catch {})\n",         // 4 (no interpolation in single here-string)
            "'@\n",                            // 5 (closes)
            "$double = @\"\n",                 // 6
            "  \"@\n",                         // 7 (indented - does NOT close)
            "\"quoted\" try { x } catch {}\n", // 8 (plain text inside double here-string)
            "$(try { x } catch {})\n",         // 9 -> hit (subexpression inside double here-string)
            "\"@\n",                           // 10 (closes)
            "try { real } catch {}\n",         // 11 -> hit
        );
        assert_eq!(lines(script), vec![9, 11]);
    }

    #[test]
    fn here_strings_with_trailing_horizontal_whitespace_and_same_line_code_after_close() {
        // Space and tab after `@'` before newline (PowerShell §2.3.5.2): must NOT false-positive.
        let single_with_ws = "$s = @' \t\ncan't stop\ntry { fake } catch {}\n'@\n";
        assert!(lines(single_with_ws).is_empty());

        // Space/tab after `@"` before newline (CRLF and LF): unpaired `"` inside must NOT hide
        // the real `try { real } catch {}` following the closing `"@`.
        let double_with_ws = "$s = @\" \t\r\nunpaired \"quote\r\n\"@\r\ntry { real } catch {}\r\n";
        assert_eq!(lines(double_with_ws), vec![4]);

        // Code immediately following the column-0 terminator on the same line must still be scanned.
        let same_line_after_close = "$s = @'\nhello\n'@; try { x } catch {}\n";
        assert_eq!(lines(same_line_after_close), vec![3]);

        // `switch` branch matching literal "catch" is not a `try`/`catch` statement.
        assert!(lines("switch ($x) { catch {} }\n").is_empty());
    }

    #[test]
    fn block_comment_is_non_nesting_boundary_aware_and_mid_word_hash_is_not_comment() {
        let script = concat!(
            "<# outer <# inner #> try { A } catch {}\n", // line 1 -> hit
            "Write-Host https://example.com#frag; try { B } catch {}\n", // line 2 -> hit
            "try { C } catch {#tight comment\n}\n",      // line 3 -> hit
            "Write-Output foo<#\n", // line 5: `<#` glued inside bareword is NOT a comment
            "try { D } catch {}\n", // line 6 -> hit
            "try { E }<# inline block comment #>catch {}\n", // line 7 -> hit (boundary after `}`)
        );
        assert_eq!(lines(script), vec![1, 2, 3, 6, 7]);
    }

    #[test]
    fn unicode_smart_quote_delimiters_in_ordinary_and_here_strings() {
        // Smart double quotes containing an ASCII apostrophe must not swallow following code.
        let smart_double = "$msg = \u{201C}can't connect\u{201D}\ntry { A } catch {}\n";
        assert_eq!(lines(smart_double), vec![2]);

        // Doubled smart double quotes and backtick-escaped smart quotes stay inside the string.
        let smart_double_escaped = concat!(
            "$a = \u{201C}say \u{201C}\u{201C}try { fake } catch {}\u{201D}\u{201D} `\u{201D}ok\u{201D}\n",
            "$b = \u{201E}sub $(try { sub } catch {})\u{201D}\n", // line 2 -> hit
            "try { real } catch {}\n",                            // line 3 -> hit
        );
        assert_eq!(lines(smart_double_escaped), vec![2, 3]);

        // Smart single quotes with doubled smart single quote escape.
        let smart_single = concat!(
            "$s = \u{2018}don\u{2019}\u{2019}t try { fake } catch {}\u{2019}\n",
            "$t = \u{201A}other \u{201B}\u{201B} try { fake2 } catch {}\u{201B}\n",
            "try { after } catch {}\n", // line 3 -> hit
        );
        assert_eq!(lines(smart_single), vec![3]);

        // Smart here-strings (single and double) with mixed family closers.
        let smart_here = concat!(
            "$hs = @\u{2018} \n",            // 1
            "can't try { fake } catch {}\n", // 2
            "\u{2019}@\n",                   // 3
            "$hd = @\u{201C}\t\n",           // 4
            "unpaired \" quote\n",           // 5
            "$(try { inner } catch {})\n",   // 6 -> hit
            "\u{201D}@\n",                   // 7
            "try { final } catch {}\n",      // 8 -> hit
        );
        assert_eq!(lines(smart_here), vec![6, 8]);
    }

    #[test]
    fn stop_parsing_marker_consumes_only_rest_of_line_on_token_boundary() {
        // Unclosed `"` after `--%` must not hide `try { A } catch {}` on the next line.
        let unclosed_quote = "cmd /c --% echo \"\ntry { A } catch {}\n";
        assert_eq!(lines(unclosed_quote), vec![2]);

        // CRLF variant and verbatim `try/catch` after `--%` on the same line.
        let crlf_and_verbatim = "cmd /c --% try { fake } catch {}\r\ntry { real } catch {}\r\n";
        assert_eq!(lines(crlf_and_verbatim), vec![2]);

        // `--%` glued inside a word (`foo--%`) is NOT a stop-parsing marker.
        let glued_in_word = "Write-Output foo--%; try { B } catch {}\n";
        assert_eq!(lines(glued_in_word), vec![1]);

        // `--%` inside a try block with an unclosed quote still leaves closing `}` intact.
        let in_try_block = "try {\n    cmd /c --% echo \"\n} catch {}\n";
        assert_eq!(lines(in_try_block), vec![3]);

        // `--%` inside a catch body still counts as executable code (not empty).
        let in_catch = "try { Do-Work } catch { cmd /c --% echo err }\n";
        assert!(lines(in_catch).is_empty());
    }

    #[test]
    fn function_filter_workflow_declaration_context_vs_arguments() {
        // `function`/`filter`/`workflow` used as command arguments must NOT suppress a following `try`.
        let arg_newline = "Write-Output function\ntry { A } catch {}\n";
        assert_eq!(lines(arg_newline), vec![2]);

        let arg_semicolon = "Write-Output function; try { B } catch {}\n";
        assert_eq!(lines(arg_semicolon), vec![1]);

        let filter_arg = "Write-Output filter\ntry { C } catch {}\n";
        assert_eq!(lines(filter_arg), vec![2]);

        let workflow_arg = "Write-Output workflow\ntry { D } catch {}\n";
        assert_eq!(lines(workflow_arg), vec![2]);

        // True declaration contexts remain excluded (including after `;`, `{`, and line continuation).
        let declarations = concat!(
            "function try { A } catch {}\n",
            "filter try {} catch {}\n",
            "workflow try {} catch {}\n",
            "Write-Host ok; function try { A } catch {}\n",
            "if ($true) {\n    function try { A } catch {}\n}\n",
            "function `\n    try { A } catch {}\n",
        );
        assert!(lines(declarations).is_empty());
    }

    #[test]
    fn variables_parameters_cmdlets_member_access_and_functions_are_not_confused() {
        let script = concat!(
            "$p = ${env:ProgramFiles(x86)}\n",
            "${catch} = {}\n",
            "$catch = {}\n",
            "Invoke-Foo -Catch {}\n",
            "Get-Catch {}\n",
            "Test-Catch {}\n",
            "try-parse { x } catch-all {}\n",
            "function catch {}\n",
            "function try { x } catch {}\n",
            "$obj.catch {}\n",
            "[System.Type]::catch {}\n",
            "$obj.try { x } catch {}\n",
            "try { ${catch} } catch {}\n", // line 13 -> hit
        );
        assert_eq!(lines(script), vec![13]);
    }

    #[test]
    fn utf8_polish_characters_and_unbalanced_inputs_never_panic() {
        let polish = concat!(
            "# Błąd połączenia z żółtą bazą danych\n",
            "try {\n",
            "    Write-Host \"Zażółć gęślą jaźń\"\n",
            "} catch {\n", // line 4 -> hit
            "    # Cicho pominięto błąd\n",
            "}\n",
        );
        assert_eq!(lines(polish), vec![4]);

        for malformed in [
            "try {",
            "try { x } catch {",
            "try { x } catch [Broken",
            "try { x } catch [Broken {",
            "}}}",
            "[[[",
            "\"unterminated",
            "\u{201C}unterminated",
            "'unterminated",
            "\u{2018}unterminated",
            "<# unterminated",
            "@\"\nunterminated",
            "@'\nunterminated",
            "@\u{201C}\nunterminated",
            "@\u{2018}\nunterminated",
            "${unterminated",
            "\"$( unclosed",
            "cmd --%",
            "`",
        ] {
            assert!(
                lines(malformed).is_empty(),
                "malformed input must not panic or falsely flag: {malformed:?}"
            );
        }
    }

    fn run_pattern_scan_and_summary(
        files: &[(&str, &str, &str)],
        changes: Vec<FileChange>,
    ) -> (Option<serde_json::Value>, String) {
        let (_repo_tmp, repo, base_id, target_id) = make_test_repo(files);
        let out = TempDir::new().unwrap();
        let context_dir = out.path().join("30_context");
        fs::create_dir_all(&context_dir).unwrap();
        let diffs = vec![make_diff_with_ids(base_id, target_id, changes)];

        generate_pattern_scan(&context_dir, &diffs, &repo).unwrap();
        crate::artifacts::review_html::generate_review_summary(out.path(), &[]).unwrap();

        let scan_path = context_dir.join("PATTERN_SCAN.json");
        let scan_json = if scan_path.exists() {
            let raw = fs::read_to_string(&scan_path).unwrap();
            Some(serde_json::from_str(&raw).unwrap())
        } else {
            None
        };
        let summary = fs::read_to_string(out.path().join("REVIEW_SUMMARY.md")).unwrap();
        (scan_json, summary)
    }

    #[test]
    fn integration_variant_1_handled_pwsh_catch_produces_no_pattern_scan_or_summary_entry() {
        let handled = "\u{FEFF}try {\r\n    Invoke-Step\r\n} catch {\r\n    Write-Error \"boom\"\r\n    exit 1\r\n}\r\n";
        let (scan, summary) = run_pattern_scan_and_summary(
            &[
                ("scripts/ci/test-windows-store-lane.ps1", "", handled),
                ("scripts/windows-release.ps1", "", handled),
            ],
            vec![
                mock_file_change(
                    "scripts/ci/test-windows-store-lane.ps1",
                    FileStatus::Added,
                    6,
                    0,
                ),
                mock_file_change("scripts/windows-release.ps1", FileStatus::Added, 6, 0),
            ],
        );

        assert!(
            scan.is_none(),
            "handled PowerShell catch must not emit PATTERN_SCAN.json: {scan:?}"
        );
        assert!(
            !summary.contains("PATTERN_SCAN.json"),
            "REVIEW_SUMMARY.md must not link absent PATTERN_SCAN.json:\n{summary}"
        );
    }

    #[test]
    fn integration_variant_2_empty_pwsh_catch_in_prod_ps1_and_psm1_counts_as_prod_hits() {
        let empty_catch = "try {\n    Invoke-Release\n} catch {\n    # swallow\n}\n";
        let (scan, summary) = run_pattern_scan_and_summary(
            &[
                ("scripts/windows-release.ps1", "", empty_catch),
                ("scripts/lib/helper.psm1", "", "try { Work } catch {}\n"),
            ],
            vec![
                mock_file_change("scripts/windows-release.ps1", FileStatus::Added, 5, 0),
                mock_file_change("scripts/lib/helper.psm1", FileStatus::Added, 1, 0),
            ],
        );

        let parsed = scan.expect("PATTERN_SCAN.json must be generated for empty prod catches");
        assert_eq!(parsed["prod_hits"].as_u64(), Some(2), "{parsed}");
        assert_eq!(parsed["test_hits"].as_u64(), Some(0), "{parsed}");
        let bare = parsed["by_pattern"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["pattern"] == "bare-catch")
            .expect("bare-catch entry");
        assert_eq!(bare["prod_count"].as_u64(), Some(2));
        assert_eq!(bare["test_count"].as_u64(), Some(0));
        assert!(
            summary.contains("30_context/PATTERN_SCAN.json"),
            "REVIEW_SUMMARY.md must list PATTERN_SCAN.json:\n{summary}"
        );
    }

    #[test]
    fn integration_variant_3_empty_pwsh_catch_in_test_ps1_counts_as_test_hits() {
        let (scan, summary) = run_pattern_scan_and_summary(
            &[
                (
                    "scripts/ci/test-windows-store-lane.ps1",
                    "",
                    "try { Assert-Lane } catch {}\n",
                ),
                (
                    "scripts/WindowsStoreLane.Tests.ps1",
                    "",
                    "try { Assert-Pester } catch { ; }\n",
                ),
            ],
            vec![
                mock_file_change(
                    "scripts/ci/test-windows-store-lane.ps1",
                    FileStatus::Added,
                    1,
                    0,
                ),
                mock_file_change(
                    "scripts/WindowsStoreLane.Tests.ps1",
                    FileStatus::Added,
                    1,
                    0,
                ),
            ],
        );

        let parsed = scan.expect("PATTERN_SCAN.json must be generated for empty test catches");
        assert_eq!(parsed["prod_hits"].as_u64(), Some(0), "{parsed}");
        assert_eq!(parsed["test_hits"].as_u64(), Some(2), "{parsed}");
        let bare = parsed["by_pattern"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["pattern"] == "bare-catch")
            .expect("bare-catch entry");
        assert_eq!(bare["prod_count"].as_u64(), Some(0));
        assert_eq!(bare["test_count"].as_u64(), Some(2));
        assert!(
            summary.contains("30_context/PATTERN_SCAN.json"),
            "REVIEW_SUMMARY.md must list PATTERN_SCAN.json:\n{summary}"
        );
    }

    #[test]
    fn integration_variant_4_todo_in_pwsh_still_detected_as_prod_hit() {
        let (scan, summary) = run_pattern_scan_and_summary(
            &[(
                "scripts/windows-release.ps1",
                "",
                "# TODO: fix this\ntry { Release } catch { throw }\n",
            )],
            vec![mock_file_change(
                "scripts/windows-release.ps1",
                FileStatus::Added,
                2,
                0,
            )],
        );

        let parsed = scan.expect("PATTERN_SCAN.json must be generated for TODO in .ps1");
        assert_eq!(parsed["prod_hits"].as_u64(), Some(1), "{parsed}");
        assert_eq!(parsed["test_hits"].as_u64(), Some(0), "{parsed}");
        let todo = parsed["by_pattern"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["pattern"] == "todo")
            .expect("todo entry");
        assert_eq!(todo["prod_count"].as_u64(), Some(1));
        assert_eq!(todo["test_count"].as_u64(), Some(0));
        assert!(
            summary.contains("30_context/PATTERN_SCAN.json"),
            "REVIEW_SUMMARY.md must list PATTERN_SCAN.json:\n{summary}"
        );
    }
}
