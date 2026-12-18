//! Environment-variable requirement detection across diff hunks.
//!
//! Distinguishes genuinely required new environment variables (such as
//! `std::env::var("FOO").expect(...)`, `.unwrap()`, `?`, `os.environ["FOO"]`,
//! `${FOO:?...}`, unguarded `process.env.FOO`, or `REQUIRED_ENV` markers) from
//! optional or conditionally guarded reads (such as `if let Ok(...) = env::var`,
//! `env::var_os`, `.ok()`, `.unwrap_or*`, `os.environ.get`, `os.getenv`,
//! `if [ -n "${VAR:-}" ]`, `process.env.VAR ?? ...`, `if (process.env.VAR)`,
//! and check-then-read sequences). Repeated references to the same variable name
//! are deduplicated across the diff.

use super::breaking::{BreakingFinding, BreakingKind, BreakingRisk, compute_breaking_risk};
use super::common::{
    LegacyPatchHeader, LegacyPatchSides, ReviewFileCategory, classify_review_file, is_js_ts_path,
};
use crate::regression::tests::{is_config_like, is_test_file};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EnvDialect {
    Rust,
    JsTs,
    Python,
    Shell,
    OtherCode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EnvScanScope {
    RustOnly,
    NonJsNonRust,
    AllCodeAndScripts,
}

impl EnvScanScope {
    fn includes(self, dialect: EnvDialect) -> bool {
        match self {
            Self::RustOnly => dialect == EnvDialect::Rust,
            Self::NonJsNonRust => {
                matches!(
                    dialect,
                    EnvDialect::Python | EnvDialect::Shell | EnvDialect::OtherCode
                )
            }
            Self::AllCodeAndScripts => true,
        }
    }
}

fn is_shell_script_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    [".sh", ".bash", ".zsh", ".ksh"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

pub(crate) fn env_dialect_for_path(path: &str) -> Option<EnvDialect> {
    if is_test_file(path) {
        return None;
    }
    match classify_review_file(path) {
        ReviewFileCategory::Code => {
            let lower = path.to_ascii_lowercase();
            if lower.ends_with(".rs") {
                Some(EnvDialect::Rust)
            } else if is_js_ts_path(path) {
                Some(EnvDialect::JsTs)
            } else if lower.ends_with(".py") {
                Some(EnvDialect::Python)
            } else {
                Some(EnvDialect::OtherCode)
            }
        }
        ReviewFileCategory::NonCode if is_shell_script_path(path) && !is_config_like(path) => {
            Some(EnvDialect::Shell)
        }
        _ => None,
    }
}

/// Analyze non-JS/TS, non-Rust code and script files (Python, shell, etc.) for
/// new required environment variables.
pub fn analyze_non_js_non_rust_env_requirements(patch_texts: &[String]) -> Vec<BreakingFinding> {
    analyze_env_requirements(patch_texts, EnvScanScope::NonJsNonRust)
}

/// Deduplicate `NewEnvRequirement` findings by variable name, keeping the first
/// occurrence and retaining the highest risk level observed for that variable.
pub fn deduplicate_env_requirements(findings: &mut Vec<BreakingFinding>) {
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut deduped: Vec<BreakingFinding> = Vec::with_capacity(findings.len());

    for finding in findings.drain(..) {
        if let BreakingKind::NewEnvRequirement { variable } = &finding.kind {
            if let Some(&idx) = seen.get(variable) {
                if risk_rank(&finding.risk_level) > risk_rank(&deduped[idx].risk_level) {
                    deduped[idx].risk_level = finding.risk_level.clone();
                }
                continue;
            }
            seen.insert(variable.clone(), deduped.len());
        }
        deduped.push(finding);
    }

    *findings = deduped;
}

fn risk_rank(risk: &BreakingRisk) -> u8 {
    match risk {
        BreakingRisk::Low => 0,
        BreakingRisk::Medium => 1,
        BreakingRisk::High => 2,
    }
}

pub(crate) fn analyze_env_requirements(
    patch_texts: &[String],
    scope: EnvScanScope,
) -> Vec<BreakingFinding> {
    let mut findings = Vec::new();
    for patch in patch_texts {
        findings.extend(analyze_env_requirements_in_patch(patch, scope));
    }
    deduplicate_env_requirements(&mut findings);
    findings
}

pub(crate) fn analyze_env_requirements_in_patch(
    patch: &str,
    scope: EnvScanScope,
) -> Vec<BreakingFinding> {
    let mut findings = Vec::new();
    let mut sides = LegacyPatchSides::default();
    let mut active_file = String::new();
    let mut active_dialect: Option<EnvDialect> = None;
    let mut current_hunk: Vec<HunkLine<'_>> = Vec::new();

    for line in patch.lines() {
        if let Some(header) = sides.read(line) {
            if header == LegacyPatchHeader::Section && !current_hunk.is_empty() {
                if let Some(dialect) = active_dialect {
                    analyze_hunk(&active_file, dialect, &current_hunk, &mut findings);
                }
                current_hunk.clear();
            }
            active_file = sides.new.clone();
            active_dialect =
                env_dialect_for_path(&active_file).filter(|dialect| scope.includes(*dialect));
            continue;
        }

        if active_dialect.is_none() {
            continue;
        }

        if line.starts_with("@@") {
            if !current_hunk.is_empty()
                && let Some(dialect) = active_dialect
            {
                analyze_hunk(&active_file, dialect, &current_hunk, &mut findings);
                current_hunk.clear();
            }
            continue;
        }

        if line.starts_with("---") || line.starts_with("+++") || line.starts_with('\\') {
            continue;
        }
        if line.starts_with('-') {
            continue;
        }
        if let Some(content) = line.strip_prefix('+') {
            current_hunk.push(HunkLine {
                is_added: true,
                raw: content,
            });
        } else {
            let content = line.strip_prefix(' ').unwrap_or(line);
            current_hunk.push(HunkLine {
                is_added: false,
                raw: content,
            });
        }
    }

    if !current_hunk.is_empty()
        && let Some(dialect) = active_dialect
    {
        analyze_hunk(&active_file, dialect, &current_hunk, &mut findings);
    }

    deduplicate_env_requirements(&mut findings);
    findings
}

struct HunkLine<'a> {
    is_added: bool,
    raw: &'a str,
}

#[derive(Debug)]
struct BraceGuard {
    open_depth: usize,
    vars: Vec<String>,
}

#[derive(Debug)]
struct IndentGuard {
    indent: usize,
    vars: Vec<String>,
    is_try_keyerror: bool,
}

#[derive(Debug)]
struct ShellIfGuard {
    depth: usize,
    vars: Vec<String>,
}

struct LineCtx<'a> {
    file: &'a str,
    raw_trimmed: &'a str,
    is_added: bool,
    clean: &'a str,
    stmt: &'a str,
    cur_start: usize,
    cur_end: usize,
    clean_lines: &'a [&'a str],
    indents: &'a [usize],
    idx: usize,
    indent: usize,
    active_guards: &'a HashSet<String>,
}

fn analyze_hunk(
    file: &str,
    dialect: EnvDialect,
    lines: &[HunkLine<'_>],
    findings: &mut Vec<BreakingFinding>,
) {
    let clean_lines: Vec<&str> = lines
        .iter()
        .map(|l| strip_inline_comment(l.raw, dialect).trim())
        .collect();
    let indents: Vec<usize> = lines.iter().map(|l| leading_indent(l.raw)).collect();

    let mut brace_depth: usize = 0;
    let mut brace_guards: Vec<BraceGuard> = Vec::new();
    let mut early_return_guards: HashMap<String, usize> = HashMap::new();
    let mut pending_single_line_guard: Vec<String> = Vec::new();
    let mut js_aliases: HashMap<String, String> = HashMap::new();

    let mut py_guards: Vec<IndentGuard> = Vec::new();
    let mut py_early_guards: HashMap<String, usize> = HashMap::new();

    let mut shell_depth: usize = 0;
    let mut shell_guards: Vec<ShellIfGuard> = Vec::new();

    for idx in 0..lines.len() {
        let raw_trimmed = lines[idx].raw.trim();
        let clean = clean_lines[idx];
        let indent = leading_indent(lines[idx].raw);

        // Pop expired scopes before inspecting line `idx`.
        match dialect {
            EnvDialect::Python => {
                if !clean.is_empty() && !is_comment_only_line(clean, dialect) {
                    while let Some(top) = py_guards.last() {
                        let is_try_continuation = top.is_try_keyerror
                            && indent == top.indent
                            && (clean.starts_with("except")
                                || clean.starts_with("else:")
                                || clean.starts_with("finally:"));
                        let is_if_continuation = !top.is_try_keyerror
                            && indent == top.indent
                            && (clean.starts_with("elif ") || clean.starts_with("else:"));
                        if indent < top.indent
                            || (indent == top.indent && !is_try_continuation && !is_if_continuation)
                        {
                            py_guards.pop();
                        } else {
                            break;
                        }
                    }
                    py_early_guards.retain(|_, guard_indent| indent >= *guard_indent);
                }
            }
            EnvDialect::Shell => {
                if shell_closes_if(clean) {
                    shell_guards.retain(|g| g.depth < shell_depth);
                    shell_depth = shell_depth.saturating_sub(1);
                }
            }
            EnvDialect::Rust | EnvDialect::JsTs | EnvDialect::OtherCode => {
                let leading_closes = leading_closing_braces(clean);
                let effective_depth = brace_depth.saturating_sub(leading_closes);
                brace_guards.retain(|g| g.open_depth <= effective_depth);
                early_return_guards.retain(|_, min_depth| effective_depth >= *min_depth);
                if effective_depth == 0 {
                    js_aliases.clear();
                }
            }
        }

        // Build statement window once for non-comment code lines.
        let (stmt, cur_start, cur_end) =
            if !clean.is_empty() && !is_comment_only_line(clean, dialect) {
                statement_window(&clean_lines, idx, dialect)
            } else {
                (String::new(), 0, 0)
            };

        // Explicit `REQUIRED_ENV` / standalone `.env` marker on added lines.
        if lines[idx].is_added {
            emit_explicit_markers(file, raw_trimmed, findings);
        }

        if clean.is_empty() || is_comment_only_line(clean, dialect) {
            continue;
        }

        // Determine currently guarded variables.
        let mut active_guards: HashSet<String> = HashSet::new();
        for g in &brace_guards {
            active_guards.extend(g.vars.iter().cloned());
        }
        active_guards.extend(early_return_guards.keys().cloned());
        active_guards.extend(pending_single_line_guard.iter().cloned());
        for g in &py_guards {
            active_guards.extend(g.vars.iter().cloned());
        }
        active_guards.extend(py_early_guards.keys().cloned());
        for g in &shell_guards {
            active_guards.extend(g.vars.iter().cloned());
        }
        let in_try_keyerror = py_guards.iter().any(|g| g.is_try_keyerror);

        pending_single_line_guard.clear();

        let mut new_block_guards: Vec<String> = Vec::new();
        let mut new_early_guards: Vec<String> = Vec::new();
        let ctx = LineCtx {
            file,
            raw_trimmed,
            is_added: lines[idx].is_added,
            clean,
            stmt: &stmt,
            cur_start,
            cur_end,
            clean_lines: &clean_lines,
            indents: &indents,
            idx,
            indent,
            active_guards: &active_guards,
        };

        match dialect {
            EnvDialect::Rust => {
                process_rust_line(&ctx, &mut new_block_guards, &mut new_early_guards, findings);
            }
            EnvDialect::JsTs => {
                process_jsts_line(
                    &ctx,
                    &mut js_aliases,
                    &mut new_block_guards,
                    &mut new_early_guards,
                    findings,
                );
            }
            EnvDialect::Python => {
                process_python_line(
                    &ctx,
                    in_try_keyerror,
                    &mut py_guards,
                    &mut py_early_guards,
                    findings,
                );
            }
            EnvDialect::Shell => {
                process_shell_line(&ctx, &mut shell_depth, &mut shell_guards, findings);
            }
            EnvDialect::OtherCode => {
                // Synthetic cross-language snippets in code files may still use
                // `process.env` or `import.meta.env`.
                if has_jsts_env_expression(clean) {
                    process_jsts_line(
                        &ctx,
                        &mut js_aliases,
                        &mut new_block_guards,
                        &mut new_early_guards,
                        findings,
                    );
                }
            }
        }

        // Also handle synthetic JS `process.env` snippets inside `.rs` test fixtures
        // (e.g., `new_env_requirement_detected_despite_adjacent_punctuation`).
        if dialect == EnvDialect::Rust && has_jsts_env_expression(clean) {
            process_jsts_line(
                &ctx,
                &mut js_aliases,
                &mut new_block_guards,
                &mut new_early_guards,
                findings,
            );
        }

        if matches!(
            dialect,
            EnvDialect::Rust | EnvDialect::JsTs | EnvDialect::OtherCode
        ) {
            let (opens, closes) = count_braces(clean);
            let prev_depth = brace_depth;
            brace_depth = brace_depth.saturating_add(opens).saturating_sub(closes);

            if !new_block_guards.is_empty() {
                if brace_depth > prev_depth || clean.ends_with('{') {
                    brace_guards.push(BraceGuard {
                        open_depth: brace_depth.max(prev_depth + 1),
                        vars: new_block_guards,
                    });
                } else if is_braceless_if_header(clean) {
                    pending_single_line_guard = new_block_guards;
                }
            }
            for var in new_early_guards {
                early_return_guards.insert(var, prev_depth);
            }
        }
    }
}

fn push_finding(
    file: &str,
    variable: &str,
    raw_trimmed: &str,
    findings: &mut Vec<BreakingFinding>,
) {
    findings.push(BreakingFinding {
        file: file.to_owned(),
        kind: BreakingKind::NewEnvRequirement {
            variable: variable.to_owned(),
        },
        line: raw_trimmed.to_owned(),
        risk_level: compute_breaking_risk(file),
    });
}

fn emit_explicit_markers(file: &str, raw_trimmed: &str, findings: &mut Vec<BreakingFinding>) {
    let has_required_marker = contains_token_word(raw_trimmed, "REQUIRED_ENV");
    let has_dotenv_marker = contains_standalone_dotenv_marker(raw_trimmed);
    if !has_required_marker && !has_dotenv_marker {
        return;
    }
    if !has_required_marker && has_optional_comment_word(raw_trimmed) {
        return;
    }
    for word in raw_trimmed.split_whitespace() {
        for candidate in word.split(|c: char| !c.is_ascii_alphanumeric() && c != '_') {
            if candidate.len() > 3
                && candidate != "REQUIRED_ENV"
                && candidate.contains('_')
                && candidate
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || c == '_')
            {
                push_finding(file, candidate, raw_trimmed, findings);
            }
        }
    }
}

fn has_optional_comment_word(trimmed: &str) -> bool {
    let lower = trimmed.to_ascii_lowercase();
    contains_token_word(&lower, "optional") || contains_token_word(&lower, "if set")
}

fn contains_standalone_dotenv_marker(line: &str) -> bool {
    let bytes = line.as_bytes();
    let needle = b".env";
    let mut start = 0;
    while let Some(rel) = line[start..].find(".env") {
        let idx = start + rel;
        let prev_ok = idx == 0 || {
            let b = bytes[idx - 1];
            !b.is_ascii_alphanumeric() && b != b'_'
        };
        let after = idx + needle.len();
        let next_ok = after >= bytes.len() || {
            let b = bytes[after];
            !b.is_ascii_alphanumeric() && b != b'_'
        };
        if prev_ok && next_ok {
            return true;
        }
        start = idx + 1;
    }
    false
}

fn find_token_word(haystack: &str, needle: &str) -> Option<usize> {
    let bytes = haystack.as_bytes();
    let mut start = 0;
    while let Some(rel) = haystack[start..].find(needle) {
        let idx = start + rel;
        let prev_ok = idx == 0 || !is_ident_byte(bytes[idx - 1]);
        let after = idx + needle.len();
        let next_ok = after >= bytes.len() || !is_ident_byte(bytes[after]);
        if prev_ok && next_ok {
            return Some(idx);
        }
        start = idx + 1;
    }
    None
}

fn contains_token_word(haystack: &str, needle: &str) -> bool {
    find_token_word(haystack, needle).is_some()
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_valid_env_var_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    name.len() >= 2
        && name != "REQUIRED_ENV"
        && first.is_ascii_uppercase()
        && chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

fn is_cargo_builtin_env(name: &str) -> bool {
    name.starts_with("CARGO_")
        || matches!(
            name,
            "OUT_DIR"
                | "TARGET"
                | "HOST"
                | "PROFILE"
                | "OPT_LEVEL"
                | "DEBUG"
                | "NUM_JOBS"
                | "CARGO"
        )
}

fn strip_inline_comment(line: &str, dialect: EnvDialect) -> &str {
    let bytes = line.as_bytes();
    let mut i = 0;
    let mut quote: Option<u8> = None;
    let mut escaped = false;
    let mut brace_interp = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if escaped {
                escaped = false;
                i += 1;
                continue;
            }
            if b == b'\\' && q != b'\'' {
                escaped = true;
                i += 1;
                continue;
            }
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }

        match b {
            b'"' | b'\'' | b'`' => {
                // Rust lifetimes `'a` / `'static` are not string literals.
                if dialect == EnvDialect::Rust && b == b'\'' {
                    let is_char_lit =
                        bytes.get(i + 1) == Some(&b'\\') || bytes.get(i + 2) == Some(&b'\'');
                    if !is_char_lit {
                        i += 1;
                        continue;
                    }
                }
                quote = Some(b);
            }
            b'/' if matches!(
                dialect,
                EnvDialect::Rust | EnvDialect::JsTs | EnvDialect::OtherCode
            ) && bytes.get(i + 1) == Some(&b'/') =>
            {
                return &line[..i];
            }
            b'#' if matches!(dialect, EnvDialect::Python | EnvDialect::Shell) => {
                if dialect == EnvDialect::Python {
                    return &line[..i];
                }
                // In shell, `#` starts a comment only at start-of-line or after whitespace
                // (so `${#VAR}` and `foo#bar` are preserved).
                let is_comment =
                    brace_interp == 0 && (i == 0 || bytes[i - 1].is_ascii_whitespace());
                if is_comment {
                    return &line[..i];
                }
            }
            b'$' if dialect == EnvDialect::Shell && bytes.get(i + 1) == Some(&b'{') => {
                brace_interp += 1;
            }
            b'}' if dialect == EnvDialect::Shell && brace_interp > 0 => {
                brace_interp -= 1;
            }
            _ => {}
        }
        i += 1;
    }
    line
}

fn is_comment_only_line(trimmed: &str, dialect: EnvDialect) -> bool {
    match dialect {
        EnvDialect::Rust | EnvDialect::JsTs | EnvDialect::OtherCode => {
            trimmed.starts_with("//") || trimmed.starts_with("/*") || trimmed.starts_with('*')
        }
        EnvDialect::Python | EnvDialect::Shell => trimmed.starts_with('#'),
    }
}

fn leading_indent(line: &str) -> usize {
    line.bytes()
        .take_while(|b| *b == b' ' || *b == b'\t')
        .count()
}

fn leading_closing_braces(trimmed: &str) -> usize {
    trimmed.bytes().take_while(|b| *b == b'}').count()
}

fn count_braces(line: &str) -> (usize, usize) {
    let mut opens = 0usize;
    let mut closes = 0usize;
    let mut quote: Option<u8> = None;
    let mut escaped = false;
    for b in line.bytes() {
        if let Some(q) = quote {
            if escaped {
                escaped = false;
                continue;
            }
            if b == b'\\' {
                escaped = true;
                continue;
            }
            if b == q {
                quote = None;
            }
            continue;
        }
        match b {
            b'"' | b'\'' | b'`' => quote = Some(b),
            b'{' => opens += 1,
            b'}' => closes += 1,
            _ => {}
        }
    }
    (opens, closes)
}

fn paren_bracket_balance(text: &str) -> i32 {
    let mut depth = 0i32;
    let mut quote: Option<u8> = None;
    let mut escaped = false;
    for b in text.bytes() {
        if let Some(q) = quote {
            if escaped {
                escaped = false;
                continue;
            }
            if b == b'\\' {
                escaped = true;
                continue;
            }
            if b == q {
                quote = None;
            }
            continue;
        }
        match b {
            b'"' | b'\'' | b'`' => quote = Some(b),
            b'(' | b'[' => depth += 1,
            b')' | b']' => depth -= 1,
            _ => {}
        }
    }
    depth
}

fn statement_window(
    clean_lines: &[&str],
    idx: usize,
    dialect: EnvDialect,
) -> (String, usize, usize) {
    let mut start = idx;
    for back in 1..=4 {
        let Some(prev_idx) = idx.checked_sub(back) else {
            break;
        };
        let prev = clean_lines[prev_idx];
        if prev.is_empty() || is_comment_only_line(prev, dialect) {
            break;
        }
        if prev.ends_with(';') || prev.ends_with('{') || prev.ends_with('}') {
            break;
        }
        if dialect == EnvDialect::Python && prev.ends_with(':') {
            break;
        }
        start = prev_idx;
    }

    let mut parts: Vec<&str> = Vec::new();
    let mut cur_start = 0usize;
    let mut cur_end = 0usize;
    let mut acc = String::new();

    for (j, line) in clean_lines.iter().enumerate().take(idx + 1).skip(start) {
        if !acc.is_empty() {
            acc.push(' ');
        }
        if j == idx {
            cur_start = acc.len();
        }
        acc.push_str(line);
        if j == idx {
            cur_end = acc.len();
        }
        parts.push(*line);
    }

    for next in clean_lines
        .iter()
        .take(clean_lines.len().min(idx + 7))
        .skip(idx + 1)
        .copied()
    {
        if next.is_empty() || is_comment_only_line(next, dialect) {
            break;
        }
        let prev_line = parts.last().copied().unwrap_or("");
        let balance = paren_bracket_balance(&acc);
        let continuation_token = next.starts_with('.')
            || next.starts_with("?.")
            || next.starts_with("??")
            || next.starts_with("||")
            || next.starts_with("&&")
            || next.starts_with("else")
            || next.starts_with('?')
            || next.starts_with(':')
            || next.starts_with(')')
            || next.starts_with(']');
        if prev_line.ends_with(';') && !continuation_token {
            break;
        }
        if balance <= 0 && !continuation_token {
            break;
        }
        acc.push(' ');
        acc.push_str(next);
        parts.push(next);
    }

    (acc, cur_start, cur_end)
}

fn is_braceless_if_header(clean: &str) -> bool {
    clean.starts_with("if ") || clean.starts_with("if(")
}

// ---------------------------------------------------------------------------
// Rust
// ---------------------------------------------------------------------------

fn process_rust_line(
    ctx: &LineCtx<'_>,
    new_block_guards: &mut Vec<String>,
    new_early_guards: &mut Vec<String>,
    findings: &mut Vec<BreakingFinding>,
) {
    let calls = find_rust_env_calls(ctx.stmt);
    for call in calls {
        if call.span_start < ctx.cur_start || call.span_start >= ctx.cur_end {
            continue;
        }
        if ctx.active_guards.contains(&call.var) {
            continue;
        }

        let prefix = ctx.stmt[..call.call_start].trim_end();
        let tail = extract_rust_chain_tail(&ctx.stmt[call.span_end..]);
        let classification =
            classify_rust_env_call(&call, prefix, tail, ctx.stmt, ctx.clean_lines, ctx.idx);

        match classification {
            RustEnvOutcome::OptionalGuard => {
                new_block_guards.push(call.var.clone());
            }
            RustEnvOutcome::EarlyReturnGuard => {
                new_early_guards.push(call.var.clone());
            }
            RustEnvOutcome::Optional => {}
            RustEnvOutcome::Required => {
                if ctx.is_added {
                    push_finding(ctx.file, &call.var, ctx.raw_trimmed, findings);
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RustEnvCallee {
    Var,
    VarOs,
    EnvMacro,
    OptionEnvMacro,
}

#[derive(Debug)]
struct RustEnvCall {
    callee: RustEnvCallee,
    var: String,
    call_start: usize,
    span_start: usize,
    span_end: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RustEnvOutcome {
    Optional,
    OptionalGuard,
    EarlyReturnGuard,
    Required,
}

fn find_rust_env_calls(stmt: &str) -> Vec<RustEnvCall> {
    let patterns: &[(&str, RustEnvCallee)] = &[
        ("env::var_os(", RustEnvCallee::VarOs),
        ("env::var(", RustEnvCallee::Var),
        ("option_env!(", RustEnvCallee::OptionEnvMacro),
        ("env!(", RustEnvCallee::EnvMacro),
    ];
    let bytes = stmt.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;

    while i < bytes.len() {
        if !bytes[i].is_ascii() {
            i += 1;
            continue;
        }
        if bytes[i] == b'\'' {
            let is_char_lit = bytes.get(i + 1) == Some(&b'\\') || bytes.get(i + 2) == Some(&b'\'');
            if is_char_lit {
                i = skip_quoted_any(stmt, i);
                continue;
            }
        }
        if bytes[i] == b'"' {
            i = skip_double_quoted(stmt, i);
            continue;
        }
        let mut matched = None;
        for (pat, callee) in patterns {
            if stmt[i..].starts_with(pat) {
                let prev_ok = i == 0 || !is_ident_byte(bytes[i - 1]);
                if prev_ok {
                    matched = Some((*pat, *callee));
                    break;
                }
            }
        }
        let Some((pat, callee)) = matched else {
            i += 1;
            continue;
        };

        let open_paren = i + pat.len() - 1;
        if let Some(close_paren) = find_matching_delim(stmt, open_paren, b'(', b')') {
            let inner = stmt[open_paren + 1..close_paren].trim();
            if let Some(var) = parse_quoted_string_literal(inner)
                && is_valid_env_var_name(&var)
            {
                let mut call_start = i;
                if stmt[..i].ends_with("std::") {
                    call_start = i - 5;
                }
                if stmt[..call_start].ends_with("::") {
                    call_start -= 2;
                }
                out.push(RustEnvCall {
                    callee,
                    var,
                    call_start,
                    span_start: i,
                    span_end: close_paren + 1,
                });
            }
            i = close_paren + 1;
        } else {
            i += pat.len();
        }
    }
    out
}

fn extract_rust_chain_tail(after: &str) -> &str {
    let bytes = after.as_bytes();
    let mut depth = 0i32;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                i = skip_double_quoted(after, i);
                continue;
            }
            b'(' | b'[' => depth += 1,
            b')' | b']' => {
                if depth == 0 {
                    return &after[..i];
                }
                depth -= 1;
            }
            b';' | b',' | b'{' | b'}' if depth == 0 => return &after[..i],
            b'=' if depth == 0 && bytes.get(i + 1) == Some(&b'>') => return &after[..i],
            _ => {}
        }
        i += 1;
    }
    after
}

fn classify_rust_env_call(
    call: &RustEnvCall,
    prefix: &str,
    tail: &str,
    stmt: &str,
    clean_lines: &[&str],
    idx: usize,
) -> RustEnvOutcome {
    if call.callee == RustEnvCallee::EnvMacro {
        return if is_cargo_builtin_env(&call.var) {
            RustEnvOutcome::Optional
        } else {
            RustEnvOutcome::Required
        };
    }

    // `if let Ok(...) = env::var(...)` / `if let Some(...) = env::var_os(...)`
    if prefix.ends_with('=')
        && (prefix.contains("if let Ok(")
            || prefix.contains("while let Ok(")
            || prefix.contains("if let Some(")
            || prefix.contains("while let Some("))
    {
        return RustEnvOutcome::OptionalGuard;
    }

    // `let Ok(...) = env::var(...) else { ... };`
    if prefix.ends_with('=')
        && (prefix.contains("let Ok(") || prefix.contains("let Some("))
        && stmt.contains(" else")
    {
        let else_body = collect_rust_else_body(stmt, clean_lines, idx);
        return if rust_body_fails(&else_body) {
            RustEnvOutcome::Required
        } else {
            RustEnvOutcome::EarlyReturnGuard
        };
    }

    if prefix.ends_with("match") || prefix.contains("match ") {
        let match_body = collect_block_window(clean_lines, idx, 8);
        if match_body.contains("Err(") && match_body.contains("panic!") {
            return RustEnvOutcome::Required;
        }
        return RustEnvOutcome::Optional;
    }

    // Scan method chain left-to-right.
    let chain = analyze_rust_chain(
        tail,
        matches!(
            call.callee,
            RustEnvCallee::VarOs | RustEnvCallee::OptionEnvMacro
        ),
    );
    match chain {
        RustChainResult::OptionalFallback => RustEnvOutcome::Optional,
        RustChainResult::PresenceCheck(is_positive) => {
            if is_in_if_condition(prefix) {
                if is_positive {
                    RustEnvOutcome::OptionalGuard
                } else {
                    let body = collect_block_window(clean_lines, idx, 6);
                    if rust_body_fails(&body) {
                        RustEnvOutcome::Required
                    } else {
                        RustEnvOutcome::EarlyReturnGuard
                    }
                }
            } else {
                RustEnvOutcome::Optional
            }
        }
        RustChainResult::Required => RustEnvOutcome::Required,
        RustChainResult::Unconsumed => {
            if matches!(
                call.callee,
                RustEnvCallee::VarOs | RustEnvCallee::OptionEnvMacro
            ) {
                return RustEnvOutcome::Optional;
            }
            // If bound to a local Result (`let r = std::env::var("FOO");`), check
            // later lines in the hunk for `.unwrap()` / `.expect(...)`.
            if let Some(ident) = extract_rust_let_ident(prefix)
                && rust_local_var_unwrapped(&ident, clean_lines, idx + 1)
            {
                return RustEnvOutcome::Required;
            }
            RustEnvOutcome::Optional
        }
    }
}

enum RustChainResult {
    OptionalFallback,
    PresenceCheck(bool),
    Required,
    Unconsumed,
}

fn analyze_rust_chain(tail: &str, starts_as_option: bool) -> RustChainResult {
    let mut is_option = starts_as_option;
    let bytes = tail.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        if bytes[i] == b'?' {
            return if is_option {
                RustChainResult::OptionalFallback
            } else {
                RustChainResult::Required
            };
        }
        if bytes[i] != b'.' {
            // Comparison or operator (`==`, `!=`, etc.) means conditional use.
            break;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let name_start = i;
        while i < bytes.len() && is_ident_byte(bytes[i]) {
            i += 1;
        }
        let method = &tail[name_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        // Skip turbofish `::<...>` if present
        if tail[i..].starts_with("::<") {
            let mut angle = 0usize;
            while i < bytes.len() {
                match bytes[i] {
                    b'<' => angle += 1,
                    b'>' => {
                        angle = angle.saturating_sub(1);
                        if angle == 0 {
                            i += 1;
                            break;
                        }
                    }
                    _ => {}
                }
                i += 1;
            }
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
        }
        let has_parens = bytes.get(i) == Some(&b'(');
        if has_parens && let Some(close) = find_matching_delim(tail, i, b'(', b')') {
            i = close + 1;
        } else if has_parens {
            i = bytes.len();
        }

        match method {
            "unwrap_or" | "unwrap_or_else" | "unwrap_or_default" | "or" | "or_else" | "map_or"
            | "map_or_else" => {
                return RustChainResult::OptionalFallback;
            }
            "is_ok" | "is_some" => return RustChainResult::PresenceCheck(true),
            "is_err" | "is_none" => return RustChainResult::PresenceCheck(false),
            "ok" => {
                is_option = true;
            }
            "ok_or" | "ok_or_else" | "context" | "with_context" => {
                is_option = false;
                if tail[i..].trim_start().starts_with('?') {
                    return RustChainResult::Required;
                }
            }
            "unwrap" | "expect" => return RustChainResult::Required,
            _ => {}
        }
    }
    RustChainResult::Unconsumed
}

fn is_in_if_condition(prefix: &str) -> bool {
    let trimmed = prefix.trim();
    trimmed == "if"
        || trimmed == "else if"
        || trimmed.starts_with("if ")
        || trimmed.starts_with("if(")
        || trimmed.starts_with("else if ")
        || trimmed.contains(" if ")
}

fn collect_rust_else_body(stmt: &str, clean_lines: &[&str], idx: usize) -> String {
    let mut out = String::new();
    if let Some(pos) = stmt.find(" else") {
        out.push_str(&stmt[pos..]);
    }
    out.push(' ');
    out.push_str(&collect_block_window(clean_lines, idx, 5));
    out
}

fn collect_block_window(clean_lines: &[&str], start_idx: usize, max_lines: usize) -> String {
    let mut out = String::new();
    for line in clean_lines.iter().skip(start_idx).take(max_lines) {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(line);
    }
    out
}

fn rust_body_fails(body: &str) -> bool {
    body.contains("panic!")
        || body.contains("unreachable!")
        || body.contains("bail!")
        || body.contains("ensure!")
        || body.contains("return Err(")
        || body.contains("process::exit")
        || body.contains("abort(")
}

fn extract_rust_let_ident(prefix: &str) -> Option<String> {
    let before_eq = prefix.strip_suffix('=')?.trim();
    let rest = before_eq
        .strip_prefix("let mut ")
        .or_else(|| before_eq.strip_prefix("let "))?;
    let ident = rest.split(':').next()?.trim();
    if !ident.is_empty() && ident.bytes().all(is_ident_byte) {
        Some(ident.to_owned())
    } else {
        None
    }
}

fn rust_local_var_unwrapped(ident: &str, clean_lines: &[&str], start_idx: usize) -> bool {
    let unwrap_pat = format!("{ident}.unwrap(");
    let expect_pat = format!("{ident}.expect(");
    for line in clean_lines.iter().skip(start_idx).take(12) {
        if line.contains(&unwrap_pat) || line.contains(&expect_pat) {
            return true;
        }
        if line.contains("if let Ok(") && contains_token_word(line, ident) {
            return false;
        }
    }
    false
}

// ---------------------------------------------------------------------------
// JavaScript / TypeScript
// ---------------------------------------------------------------------------

fn has_jsts_env_expression(line: &str) -> bool {
    line.contains("process.env")
        || line.contains("import.meta.env")
        || line.contains("Bun.env")
        || line.contains("Deno.env.get")
}

fn process_jsts_line(
    ctx: &LineCtx<'_>,
    js_aliases: &mut HashMap<String, String>,
    new_block_guards: &mut Vec<String>,
    new_early_guards: &mut Vec<String>,
    findings: &mut Vec<BreakingFinding>,
) {
    let stmt = ctx.stmt;
    let clean_lines = ctx.clean_lines;
    let idx = ctx.idx;
    let file = ctx.file;
    let raw_trimmed = ctx.raw_trimmed;
    let is_added = ctx.is_added;

    // Check if an `if (<alias>)` opens a guard for a variable captured earlier.
    if let Some((alias_var, is_positive)) = match_jsts_alias_if(stmt, js_aliases) {
        if is_positive {
            new_block_guards.push(alias_var);
        } else {
            let body = jsts_if_body(stmt, clean_lines, idx);
            if !jsts_body_fails(&body) {
                new_early_guards.push(alias_var);
            }
        }
    }

    let accesses = find_jsts_env_accesses(stmt);
    for acc in accesses {
        if acc.span_start < ctx.cur_start || acc.span_start >= ctx.cur_end {
            continue;
        }
        if ctx.active_guards.contains(&acc.var) {
            continue;
        }

        if acc.is_presence_check {
            if let Some(is_pos) = classify_jsts_if_condition(stmt, acc.span_start) {
                if is_pos {
                    new_block_guards.push(acc.var);
                } else {
                    let body = jsts_if_body(stmt, clean_lines, idx);
                    if jsts_body_fails(&body) {
                        if is_added {
                            push_finding(file, &acc.var, raw_trimmed, findings);
                        }
                    } else {
                        new_early_guards.push(acc.var);
                    }
                }
            }
            continue;
        }

        if acc.has_destructure_default {
            continue;
        }

        if acc.is_destructured_binding {
            js_aliases.insert(acc.var.clone(), acc.var.clone());
            match jsts_alias_disposition(&acc.var, clean_lines, idx + 1) {
                AliasDisposition::Optional => continue,
                AliasDisposition::Required | AliasDisposition::Uncertain => {
                    if is_added {
                        push_finding(file, &acc.var, raw_trimmed, findings);
                    }
                    continue;
                }
            }
        }

        let before = stmt[..acc.span_start].trim_end();
        let after = jsts_expr_tail(&stmt[acc.span_end..]);

        // Direct fallback or conditional operators on this access.
        if jsts_has_optional_suffix(after) || jsts_has_optional_prefix(before) {
            continue;
        }

        // Inside `if (...)` / `else if (...)` / `while (...)` condition.
        if let Some(is_pos) = classify_jsts_if_condition(stmt, acc.span_start) {
            if is_pos {
                new_block_guards.push(acc.var);
            } else {
                let body = jsts_if_body(stmt, clean_lines, idx);
                if jsts_body_fails(&body) {
                    if is_added {
                        push_finding(file, &acc.var, raw_trimmed, findings);
                    }
                } else {
                    new_early_guards.push(acc.var);
                }
            }
            continue;
        }

        // Comparison / boolean coercion outside `if` (e.g. `const isProd = process.env.NODE_ENV === "production"`).
        if jsts_is_boolean_or_comparison(before, after) {
            continue;
        }

        // Local variable binding: `const summary = process.env.GITHUB_STEP_SUMMARY;`
        if let Some(alias) = extract_jsts_binding_ident(before) {
            js_aliases.insert(alias.clone(), acc.var.clone());
            match jsts_alias_disposition(&alias, clean_lines, idx + 1) {
                AliasDisposition::Optional => continue,
                AliasDisposition::Required => {
                    if is_added {
                        push_finding(file, &acc.var, raw_trimmed, findings);
                    }
                    continue;
                }
                AliasDisposition::Uncertain => {
                    // Preserve direct assignment detection (e.g. `const token = process.env.MY_DATABASE_TOKEN;`).
                    if is_added {
                        push_finding(file, &acc.var, raw_trimmed, findings);
                    }
                    continue;
                }
            }
        }

        if is_added {
            push_finding(file, &acc.var, raw_trimmed, findings);
        }
    }
}

#[derive(Debug)]
struct JsTsEnvAccess {
    var: String,
    span_start: usize,
    span_end: usize,
    is_presence_check: bool,
    has_destructure_default: bool,
    is_destructured_binding: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AliasDisposition {
    Optional,
    Required,
    Uncertain,
}

fn advance_template_text(s: &str, start: usize, template_depths: &mut Vec<usize>) -> usize {
    let bytes = s.as_bytes();
    let mut i = start;
    let mut escaped = false;
    while i < bytes.len() {
        if escaped {
            escaped = false;
            i += 1;
            continue;
        }
        if bytes[i] == b'\\' {
            escaped = true;
            i += 1;
            continue;
        }
        if bytes[i] == b'`' {
            return i + 1;
        }
        if bytes[i] == b'$' && bytes.get(i + 1) == Some(&b'{') {
            template_depths.push(1);
            return i + 2;
        }
        i += 1;
    }
    bytes.len()
}

fn find_jsts_env_accesses(stmt: &str) -> Vec<JsTsEnvAccess> {
    let mut out = Vec::new();
    let bytes = stmt.as_bytes();
    let mut i = 0;
    let mut template_depths: Vec<usize> = Vec::new();

    while i < bytes.len() {
        if !bytes[i].is_ascii() {
            i += 1;
            continue;
        }
        if !template_depths.is_empty() {
            if bytes[i] == b'{' {
                if let Some(top) = template_depths.last_mut() {
                    *top += 1;
                }
                i += 1;
                continue;
            }
            if bytes[i] == b'}' {
                if let Some(top) = template_depths.last_mut() {
                    *top -= 1;
                    if *top == 0 {
                        template_depths.pop();
                        i = advance_template_text(stmt, i + 1, &mut template_depths);
                        continue;
                    }
                }
                i += 1;
                continue;
            }
        }

        if bytes[i] == b'`' {
            i = advance_template_text(stmt, i + 1, &mut template_depths);
            continue;
        }

        if matches!(bytes[i], b'"' | b'\'') {
            // Check `"VAR" in process.env` / `"VAR" in import.meta.env` / `"VAR" in Bun.env`
            let quote = bytes[i];
            if let Some(end_q) = find_closing_quote(stmt, i, quote) {
                let lit = &stmt[i + 1..end_q];
                let rest = stmt[end_q + 1..].trim_start();
                if is_valid_env_var_name(lit)
                    && let Some(after_in) = rest.strip_prefix("in ")
                {
                    let after_in_trim = after_in.trim_start();
                    if after_in_trim.starts_with("process.env")
                        || after_in_trim.starts_with("import.meta.env")
                        || after_in_trim.starts_with("Bun.env")
                    {
                        let end = stmt.len() - after_in_trim.len()
                            + "process.env".len().min(after_in_trim.len());
                        out.push(JsTsEnvAccess {
                            var: lit.to_owned(),
                            span_start: i,
                            span_end: end,
                            is_presence_check: true,
                            has_destructure_default: false,
                            is_destructured_binding: false,
                        });
                        i = end_q + 1;
                        continue;
                    }
                }
            }
            i = skip_quoted_any(stmt, i);
            continue;
        }

        // `Deno.env.get("VAR")`
        if stmt[i..].starts_with("Deno.env.get(") && (i == 0 || !is_ident_byte(bytes[i - 1])) {
            let open = i + "Deno.env.get".len();
            if let Some(close) = find_matching_delim(stmt, open, b'(', b')') {
                let inner = stmt[open + 1..close].trim();
                if let Some(var) = parse_quoted_string_literal(inner)
                    && is_valid_env_var_name(&var)
                {
                    out.push(JsTsEnvAccess {
                        var,
                        span_start: i,
                        span_end: close + 1,
                        is_presence_check: false,
                        has_destructure_default: false,
                        is_destructured_binding: false,
                    });
                }
                i = close + 1;
                continue;
            }
        }

        // `process.env`, `import.meta.env`, `Bun.env`
        let env_prefix = ["process.env", "import.meta.env", "Bun.env"]
            .into_iter()
            .find(|p| stmt[i..].starts_with(p) && (i == 0 || !is_ident_byte(bytes[i - 1])));

        if let Some(prefix) = env_prefix {
            let after_idx = i + prefix.len();
            let rest = &stmt[after_idx..];
            if let Some(prop_rest) = rest.strip_prefix('.').or_else(|| rest.strip_prefix("?.")) {
                let is_opt_chain = rest.starts_with("?.");
                let ident_len = prop_rest.bytes().take_while(|b| is_ident_byte(*b)).count();
                let var = &prop_rest[..ident_len];
                if is_valid_env_var_name(var) {
                    let span_end = after_idx + (if is_opt_chain { 2 } else { 1 }) + ident_len;
                    out.push(JsTsEnvAccess {
                        var: var.to_owned(),
                        span_start: i,
                        span_end,
                        is_presence_check: is_opt_chain,
                        has_destructure_default: false,
                        is_destructured_binding: false,
                    });
                    i = span_end;
                    continue;
                }
            } else if rest.starts_with('[') || rest.starts_with("?.[") {
                let open = after_idx + if rest.starts_with("?.[") { 2 } else { 0 };
                let is_opt_chain = rest.starts_with("?.[");
                if let Some(close) = find_matching_delim(stmt, open, b'[', b']') {
                    let inner = stmt[open + 1..close].trim();
                    if let Some(var) = parse_quoted_string_literal(inner)
                        && is_valid_env_var_name(&var)
                    {
                        out.push(JsTsEnvAccess {
                            var,
                            span_start: i,
                            span_end: close + 1,
                            is_presence_check: is_opt_chain,
                            has_destructure_default: false,
                            is_destructured_binding: false,
                        });
                    }
                    i = close + 1;
                    continue;
                }
            } else if let Some(destructured) = parse_js_destructure(stmt, i) {
                for (var, has_default) in destructured {
                    out.push(JsTsEnvAccess {
                        var,
                        span_start: i,
                        span_end: after_idx,
                        is_presence_check: false,
                        has_destructure_default: has_default,
                        is_destructured_binding: true,
                    });
                }
                i = after_idx;
                continue;
            }
        }

        i += 1;
    }

    out
}

fn parse_js_destructure(stmt: &str, env_pos: usize) -> Option<Vec<(String, bool)>> {
    let before = stmt[..env_pos].trim_end();
    let before_eq = before.strip_suffix('=')?.trim_end();
    if !before_eq.ends_with('}') {
        return None;
    }
    let open_brace = before_eq.rfind('{')?;
    let inner = &before_eq[open_brace + 1..before_eq.len() - 1];
    let mut vars = Vec::new();
    for part in inner.split(',') {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        let has_default = p.contains('=');
        let name = p.split(['=', ':']).next().unwrap_or("").trim();
        if is_valid_env_var_name(name) {
            vars.push((name.to_owned(), has_default));
        }
    }
    if vars.is_empty() { None } else { Some(vars) }
}

fn jsts_expr_tail(after: &str) -> &str {
    let bytes = after.as_bytes();
    let mut depth = 0i32;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' | b'\'' | b'`' => {
                i = skip_quoted_any(after, i);
                continue;
            }
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => {
                if depth == 0 {
                    return &after[..i];
                }
                depth -= 1;
            }
            b';' | b',' if depth == 0 => return &after[..i],
            _ => {}
        }
        i += 1;
    }
    after
}

fn jsts_has_optional_suffix(after: &str) -> bool {
    let t = after.trim_start();
    // Allow optional property access / call like `.trim()` before fallback `??`
    let after_calls = skip_js_member_chain(t).trim_start();
    for candidate in [t, after_calls] {
        if candidate.starts_with("??")
            || candidate.starts_with("||")
            || candidate.starts_with("?.")
            || candidate.starts_with("&&")
            || (candidate.starts_with('?') && !candidate.starts_with("?."))
        {
            return true;
        }
    }
    false
}

fn skip_js_member_chain(mut s: &str) -> &str {
    loop {
        let trimmed = s.trim_start();
        if let Some(rest) = trimmed
            .strip_prefix('.')
            .or_else(|| trimmed.strip_prefix("?."))
        {
            let ident_len = rest.bytes().take_while(|b| is_ident_byte(*b)).count();
            let after_ident = &rest[ident_len..];
            if after_ident.starts_with('(')
                && let Some(close) = find_matching_delim(after_ident, 0, b'(', b')')
            {
                s = &after_ident[close + 1..];
                continue;
            }
            s = after_ident;
            continue;
        }
        return s;
    }
}

fn jsts_has_optional_prefix(before: &str) -> bool {
    before.ends_with("??") || before.ends_with("||") || before.ends_with("&&")
}

fn jsts_is_boolean_or_comparison(before: &str, after: &str) -> bool {
    let t_after = skip_js_member_chain(after.trim_start()).trim_start();
    if t_after.starts_with("===")
        || t_after.starts_with("!==")
        || t_after.starts_with("==")
        || t_after.starts_with("!=")
    {
        return true;
    }
    before.ends_with("Boolean(")
        || before.ends_with("!!")
        || before.ends_with("typeof")
        || before.ends_with('!')
}

fn classify_jsts_if_condition(stmt: &str, access_start: usize) -> Option<bool> {
    let trimmed = stmt.trim_start();
    let cond_open = if trimmed.starts_with("if") {
        trimmed.find('(')?
    } else if let Some(pos) = trimmed.find(" else if") {
        pos + trimmed[pos..].find('(')?
    } else if trimmed.starts_with("while") {
        trimmed.find('(')?
    } else {
        return None;
    };
    let cond_close = find_matching_delim(trimmed, cond_open, b'(', b')')?;
    let stmt_offset = stmt.len() - trimmed.len();
    if access_start < stmt_offset + cond_open || access_start > stmt_offset + cond_close {
        return None;
    }
    let cond = &trimmed[cond_open + 1..cond_close];
    let access_in_cond = access_start - (stmt_offset + cond_open + 1);
    let before = cond[..access_in_cond].trim_end();
    let after = cond[access_in_cond..].trim_start();

    let is_negated = before.ends_with('!') && !before.ends_with("!!")
        || before.ends_with("!(")
        || after.contains("=== undefined")
        || after.contains("== undefined")
        || after.contains("=== null")
        || after.contains("== null")
        || after.contains("!== \"string\"")
        || after.contains("!== 'string'");

    Some(!is_negated)
}

fn jsts_if_body(stmt: &str, clean_lines: &[&str], idx: usize) -> String {
    let mut out = String::new();
    if let Some(cond_open) = stmt.find('(')
        && let Some(cond_close) = find_matching_delim(stmt, cond_open, b'(', b')')
    {
        out.push_str(&stmt[cond_close + 1..]);
    }
    out.push(' ');
    out.push_str(&collect_block_window(clean_lines, idx + 1, 5));
    out
}

fn jsts_body_fails(body: &str) -> bool {
    contains_token_word(body, "throw")
        || body.contains("process.exit(")
        || body.contains("Deno.exit(")
        || body.contains("reject(")
}

fn extract_jsts_binding_ident(before: &str) -> Option<String> {
    let before_eq = before.strip_suffix('=')?.trim_end();
    for kw in ["const ", "let ", "var "] {
        if let Some(pos) = before_eq.rfind(kw) {
            let ident = before_eq[pos + kw.len()..].split(':').next()?.trim();
            if !ident.is_empty() && ident.bytes().all(is_ident_byte) {
                return Some(ident.to_owned());
            }
        }
    }
    None
}

fn jsts_alias_disposition(alias: &str, clean_lines: &[&str], start_idx: usize) -> AliasDisposition {
    let mut saw_optional = false;
    for (offset, line) in clean_lines.iter().skip(start_idx).take(12).enumerate() {
        let Some(pos) = find_token_word(line, alias) else {
            continue;
        };
        // `if (!alias) throw ...` -> required!
        {
            let before = line[..pos].trim_end();
            let after = line[pos + alias.len()..].trim_start();
            let negated_if = (line.contains("if ") || line.contains("if("))
                && (before.ends_with('!')
                    || before.ends_with("!(")
                    || after.starts_with("=== undefined")
                    || after.starts_with("== null")
                    || after.starts_with("=== null"));
            if negated_if {
                let body = jsts_if_body(line, clean_lines, start_idx + offset);
                if jsts_body_fails(&body) {
                    return AliasDisposition::Required;
                }
                saw_optional = true;
                continue;
            }
            if ((line.contains("if ") || line.contains("if(")) && !before.ends_with('!'))
                || after.starts_with("??")
                || after.starts_with("||")
                || after.starts_with("?.")
                || after.starts_with('?')
                || after.starts_with("&&")
                || after.starts_with("===")
                || after.starts_with("!==")
                || before.ends_with("Boolean(")
                || before.ends_with("!!")
            {
                saw_optional = true;
            }
        }
    }
    if saw_optional {
        AliasDisposition::Optional
    } else {
        AliasDisposition::Uncertain
    }
}

fn match_jsts_alias_if(stmt: &str, js_aliases: &HashMap<String, String>) -> Option<(String, bool)> {
    let trimmed = stmt.trim_start();
    if !trimmed.starts_with("if ") && !trimmed.starts_with("if(") {
        return None;
    }
    let open = trimmed.find('(')?;
    let close = find_matching_delim(trimmed, open, b'(', b')')?;
    let cond = trimmed[open + 1..close].trim();
    if let Some(rest) = cond.strip_prefix('!') {
        let ident = rest.trim();
        return js_aliases.get(ident).map(|var| (var.clone(), false));
    }
    js_aliases.get(cond).map(|var| (var.clone(), true))
}

// ---------------------------------------------------------------------------
// Python
// ---------------------------------------------------------------------------

fn process_python_line(
    ctx: &LineCtx<'_>,
    in_try_keyerror: bool,
    py_guards: &mut Vec<IndentGuard>,
    py_early_guards: &mut HashMap<String, usize>,
    findings: &mut Vec<BreakingFinding>,
) {
    let clean = ctx.clean;
    let stmt = ctx.stmt;
    let clean_lines = ctx.clean_lines;
    let indents = ctx.indents;
    let idx = ctx.idx;
    let indent = ctx.indent;
    let file = ctx.file;
    let raw_trimmed = ctx.raw_trimmed;
    let is_added = ctx.is_added;

    if clean == "try:" && py_try_catches_keyerror(clean_lines, indents, idx, indent) {
        py_guards.push(IndentGuard {
            indent,
            vars: Vec::new(),
            is_try_keyerror: true,
        });
    }

    let accesses = find_python_env_accesses(stmt);
    for acc in accesses {
        if ctx.active_guards.contains(&acc.var) {
            continue;
        }
        match acc.kind {
            PythonEnvKind::OptionalGet | PythonEnvKind::MembershipIn => {
                if stmt.trim_start().starts_with("if ") || stmt.trim_start().starts_with("elif ") {
                    let is_negated = stmt.contains("if not ")
                        || stmt.contains("elif not ")
                        || stmt.contains(" not in os.environ");
                    if is_negated {
                        let body = collect_py_body(clean_lines, indents, idx, indent);
                        if py_body_fails(&body) {
                            if is_added {
                                push_finding(file, &acc.var, raw_trimmed, findings);
                            }
                        } else if py_body_returns(&body) {
                            py_early_guards.insert(acc.var, indent);
                        }
                    } else {
                        py_guards.push(IndentGuard {
                            indent,
                            vars: vec![acc.var],
                            is_try_keyerror: false,
                        });
                    }
                } else if stmt.trim_start().starts_with("assert ") {
                    if is_added {
                        push_finding(file, &acc.var, raw_trimmed, findings);
                    }
                } else if let Some(alias) = extract_py_binding_ident(stmt)
                    && py_alias_checked_with_raise(&alias, clean_lines, indents, idx + 1)
                    && is_added
                {
                    push_finding(file, &acc.var, raw_trimmed, findings);
                }
            }
            PythonEnvKind::DirectIndex => {
                if in_try_keyerror {
                    continue;
                }
                if is_added {
                    push_finding(file, &acc.var, raw_trimmed, findings);
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PythonEnvKind {
    OptionalGet,
    MembershipIn,
    DirectIndex,
}

#[derive(Debug)]
struct PythonEnvAccess {
    var: String,
    kind: PythonEnvKind,
}

fn find_python_env_accesses(stmt: &str) -> Vec<PythonEnvAccess> {
    let mut out = Vec::new();
    let bytes = stmt.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if !bytes[i].is_ascii() {
            i += 1;
            continue;
        }
        if matches!(bytes[i], b'"' | b'\'') {
            let q = bytes[i];
            if let Some(end_q) = find_closing_quote(stmt, i, q) {
                let lit = &stmt[i + 1..end_q];
                let rest = stmt[end_q + 1..].trim_start();
                if is_valid_env_var_name(lit)
                    && (rest.starts_with("in os.environ") || rest.starts_with("not in os.environ"))
                {
                    out.push(PythonEnvAccess {
                        var: lit.to_owned(),
                        kind: PythonEnvKind::MembershipIn,
                    });
                    i = end_q + 1;
                    continue;
                }
            }
            i = skip_quoted_any(stmt, i);
            continue;
        }

        let prev_ok = i == 0 || !is_ident_byte(bytes[i - 1]);
        if prev_ok
            && (stmt[i..].starts_with("os.environ.get(") || stmt[i..].starts_with("os.getenv("))
        {
            let pat_len = if stmt[i..].starts_with("os.environ.get(") {
                "os.environ.get".len()
            } else {
                "os.getenv".len()
            };
            let open = i + pat_len;
            if let Some(close) = find_matching_delim(stmt, open, b'(', b')') {
                let inner = stmt[open + 1..close].trim();
                let first_arg = inner.split(',').next().unwrap_or("").trim();
                if let Some(var) = parse_quoted_string_literal(first_arg)
                    && is_valid_env_var_name(&var)
                {
                    out.push(PythonEnvAccess {
                        var,
                        kind: PythonEnvKind::OptionalGet,
                    });
                }
                i = close + 1;
                continue;
            }
        } else if prev_ok && stmt[i..].starts_with("os.environ[") {
            let open = i + "os.environ".len();
            if let Some(close) = find_matching_delim(stmt, open, b'[', b']') {
                let inner = stmt[open + 1..close].trim();
                if let Some(var) = parse_quoted_string_literal(inner)
                    && is_valid_env_var_name(&var)
                {
                    out.push(PythonEnvAccess {
                        var,
                        kind: PythonEnvKind::DirectIndex,
                    });
                }
                i = close + 1;
                continue;
            }
        }
        i += 1;
    }
    out
}

fn py_try_catches_keyerror(
    clean_lines: &[&str],
    indents: &[usize],
    try_idx: usize,
    try_indent: usize,
) -> bool {
    for offset in 1..=12 {
        let j = try_idx + offset;
        let Some(&line) = clean_lines.get(j) else {
            break;
        };
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let l_indent = indents[j];
        if l_indent < try_indent {
            return false;
        }
        if l_indent == try_indent && line.starts_with("except") {
            return line.starts_with("except:")
                || line.contains("KeyError")
                || line.contains("Exception");
        }
    }
    false
}

fn collect_py_body(
    clean_lines: &[&str],
    indents: &[usize],
    if_idx: usize,
    if_indent: usize,
) -> String {
    let mut out = String::new();
    if let Some(colon) = clean_lines[if_idx].find(':') {
        let inline = clean_lines[if_idx][colon + 1..].trim();
        if !inline.is_empty() {
            out.push_str(inline);
            out.push(' ');
        }
    }
    for offset in 1..=6 {
        let j = if_idx + offset;
        let Some(&line) = clean_lines.get(j) else {
            break;
        };
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if indents[j] <= if_indent {
            break;
        }
        out.push_str(line);
        out.push(' ');
    }
    out
}

fn py_body_fails(body: &str) -> bool {
    contains_token_word(body, "raise")
        || body.contains("sys.exit(")
        || body.contains("os._exit(")
        || contains_token_word(body, "exit")
}

fn py_body_returns(body: &str) -> bool {
    contains_token_word(body, "return")
        || contains_token_word(body, "continue")
        || contains_token_word(body, "break")
}

fn extract_py_binding_ident(stmt: &str) -> Option<String> {
    let eq_pos = stmt.find('=')?;
    if stmt[eq_pos..].starts_with("==") {
        return None;
    }
    let lhs = stmt[..eq_pos].trim();
    if !lhs.is_empty() && lhs.bytes().all(is_ident_byte) {
        Some(lhs.to_owned())
    } else {
        None
    }
}

fn py_alias_checked_with_raise(
    alias: &str,
    clean_lines: &[&str],
    indents: &[usize],
    start_idx: usize,
) -> bool {
    let neg_if = format!("if not {alias}");
    let is_none_if = format!("if {alias} is None");
    for offset in 0..8 {
        let j = start_idx + offset;
        let Some(&line) = clean_lines.get(j) else {
            break;
        };
        if line.contains(&neg_if) || line.contains(&is_none_if) {
            let body = collect_py_body(clean_lines, indents, j, indents[j]);
            if py_body_fails(&body) {
                return true;
            }
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Shell
// ---------------------------------------------------------------------------

fn shell_closes_if(clean: &str) -> bool {
    clean == "fi" || clean.starts_with("fi ") || clean.starts_with("fi;")
}

fn process_shell_line(
    ctx: &LineCtx<'_>,
    shell_depth: &mut usize,
    shell_guards: &mut Vec<ShellIfGuard>,
    findings: &mut Vec<BreakingFinding>,
) {
    let clean = ctx.clean;
    let opens_if = clean.starts_with("if ") || clean.contains("; if ");
    if opens_if {
        *shell_depth += 1;
    }

    // 1. Required parameter expansion `${VAR:?...}` or `${VAR?...}`.
    for var in find_shell_required_expansions(clean) {
        if !ctx.active_guards.contains(&var) && ctx.is_added {
            push_finding(ctx.file, &var, ctx.raw_trimmed, findings);
        }
    }

    // 2. Conditional `[ -n ... ]` / `[[ -n ... ]]` / `[[ -v ... ]]` / `[ -z ... ]`.
    if let Some((var, is_positive)) = find_shell_conditional_var(clean) {
        if is_positive {
            if opens_if {
                shell_guards.push(ShellIfGuard {
                    depth: *shell_depth,
                    vars: vec![var],
                });
            }
        } else {
            let body = if opens_if {
                collect_shell_if_body(ctx.clean_lines, ctx.idx)
            } else {
                clean.to_owned()
            };
            if shell_body_fails(&body) && !ctx.active_guards.contains(&var) && ctx.is_added {
                push_finding(ctx.file, &var, ctx.raw_trimmed, findings);
            }
        }
    }
}

fn find_shell_required_expansions(clean: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = clean.as_bytes();
    let mut i = 0;
    while i + 3 < bytes.len() {
        if bytes[i] == b'$' && bytes[i + 1] == b'{' {
            let name_start = i + 2;
            let mut j = name_start;
            while j < bytes.len() && is_ident_byte(bytes[j]) {
                j += 1;
            }
            let name = &clean[name_start..j];
            if is_valid_env_var_name(name)
                && (clean[j..].starts_with(":?") || clean[j..].starts_with('?'))
            {
                out.push(name.to_owned());
            }
            i = j;
            continue;
        }
        i += 1;
    }
    out
}

fn find_shell_conditional_var(clean: &str) -> Option<(String, bool)> {
    let is_positive = clean.contains("-n ") || clean.contains("[[ -v ") || clean.contains(" -v ");
    let is_negative = clean.contains("-z ") || clean.contains("! -v ");
    if !is_positive && !is_negative {
        return None;
    }
    let var = extract_shell_var_in_test(clean)?;
    Some((var, is_positive && !is_negative))
}

fn extract_shell_var_in_test(clean: &str) -> Option<String> {
    let bytes = clean.as_bytes();
    // Look for `${VAR...}` or `$VAR` first, or ` -v VAR`.
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' {
            if bytes.get(i + 1) == Some(&b'{') {
                let start = i + 2;
                let mut end = start;
                while end < bytes.len() && is_ident_byte(bytes[end]) {
                    end += 1;
                }
                let name = &clean[start..end];
                if is_valid_env_var_name(name) {
                    return Some(name.to_owned());
                }
            } else {
                let start = i + 1;
                let mut end = start;
                while end < bytes.len() && is_ident_byte(bytes[end]) {
                    end += 1;
                }
                let name = &clean[start..end];
                if is_valid_env_var_name(name) {
                    return Some(name.to_owned());
                }
            }
        }
        i += 1;
    }
    if let Some(pos) = clean.find("-v ") {
        let rest = clean[pos + 3..].trim_start();
        let len = rest.bytes().take_while(|b| is_ident_byte(*b)).count();
        let name = &rest[..len];
        if is_valid_env_var_name(name) {
            return Some(name.to_owned());
        }
    }
    None
}

fn collect_shell_if_body(clean_lines: &[&str], if_idx: usize) -> String {
    let mut out = String::new();
    for line in clean_lines.iter().skip(if_idx).take(6) {
        if shell_closes_if(line) {
            break;
        }
        out.push_str(line);
        out.push(' ');
    }
    out
}

fn shell_body_fails(body: &str) -> bool {
    contains_token_word(body, "die")
        || contains_token_word(body, "return 1")
        || body.contains("exit 1")
        || (contains_token_word(body, "exit") && !body.contains("exit 0"))
}

// ---------------------------------------------------------------------------
// Quote & delimiter helpers
// ---------------------------------------------------------------------------

fn skip_double_quoted(s: &str, start: usize) -> usize {
    let bytes = s.as_bytes();
    let mut i = start + 1;
    let mut escaped = false;
    while i < bytes.len() {
        if escaped {
            escaped = false;
            i += 1;
            continue;
        }
        if bytes[i] == b'\\' {
            escaped = true;
            i += 1;
            continue;
        }
        if bytes[i] == b'"' {
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn find_closing_quote(s: &str, start: usize, quote: u8) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = start + 1;
    let mut escaped = false;
    while i < bytes.len() {
        if escaped {
            escaped = false;
            i += 1;
            continue;
        }
        if bytes[i] == b'\\' {
            escaped = true;
            i += 1;
            continue;
        }
        if bytes[i] == quote {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn skip_quoted_any(s: &str, start: usize) -> usize {
    let q = s.as_bytes()[start];
    find_closing_quote(s, start, q).map_or(s.len(), |end| end + 1)
}

fn find_matching_delim(s: &str, open_idx: usize, open: u8, close: u8) -> Option<usize> {
    let bytes = s.as_bytes();
    if bytes.get(open_idx) != Some(&open) {
        return None;
    }
    let mut depth = 0usize;
    let mut i = open_idx;
    while i < bytes.len() {
        let b = bytes[i];
        if matches!(b, b'"' | b'\'' | b'`') {
            i = skip_quoted_any(s, i);
            continue;
        }
        if b == open {
            depth += 1;
        } else if b == close {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

fn parse_quoted_string_literal(s: &str) -> Option<String> {
    let t = s.trim();
    if t.len() < 2 {
        return None;
    }
    let bytes = t.as_bytes();
    let q = bytes[0];
    if (q == b'"' || q == b'\'') && bytes[t.len() - 1] == q {
        let inner = &t[1..t.len() - 1];
        if !inner.contains(char::from(q)) && !inner.contains('\\') {
            return Some(inner.to_owned());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::artifacts::signal::breaking::{
        analyze_all_breaking_changes, analyze_js_ts_breaking_changes, analyze_rust_env_requirements,
    };
    use crate::artifacts::verdict::{apply_breaking_escalation, breaking_change_breakdown};
    use crate::policy::engine::MergeRecommendation;

    fn patch(file: &str, added_lines: &[&str]) -> String {
        let mut out = format!(
            "diff --git a/{file} b/{file}\n--- a/{file}\n+++ b/{file}\n@@ -1,1 +1,{} @@\n",
            added_lines.len()
        );
        for line in added_lines {
            out.push('+');
            out.push_str(line);
            out.push('\n');
        }
        out
    }

    fn env_vars(findings: &[BreakingFinding]) -> Vec<String> {
        findings
            .iter()
            .filter_map(|f| match &f.kind {
                BreakingKind::NewEnvRequirement { variable } => Some(variable.clone()),
                _ => None,
            })
            .collect()
    }

    fn assert_zero_env_and_no_escalation(findings: &[BreakingFinding], label: &str) {
        let vars = env_vars(findings);
        assert!(
            vars.is_empty(),
            "{label}: expected 0 NewEnvRequirement findings, got {vars:?}"
        );
        let breakdown = breaking_change_breakdown(findings);
        assert_eq!(
            breakdown.new_env_requirements, 0,
            "{label}: breakdown should show 0 new env requirements"
        );
        let mut merge = MergeRecommendation::Approve;
        let escalation = apply_breaking_escalation(true, findings, &mut merge);
        assert!(
            escalation.is_none(),
            "{label}: expected no breaking escalation, got {escalation:?}"
        );
        assert_eq!(merge, MergeRecommendation::Approve);
    }

    #[test]
    fn optional_github_step_summary_in_rust_yields_zero_findings() {
        let p_if_let = patch(
            "src/ci.rs",
            &[
                r#"if let Ok(path) = std::env::var("GITHUB_STEP_SUMMARY") {"#,
                r#"    std::fs::write(&path, "ok").ok();"#,
                "}",
                r#"let via_os = std::env::var_os("GITHUB_STEP_SUMMARY");"#,
                r#"let via_ok = std::env::var("GITHUB_STEP_SUMMARY").ok();"#,
                r#"let via_or = std::env::var("GITHUB_STEP_SUMMARY").unwrap_or_default();"#,
                r#"let via_or_else = std::env::var("GITHUB_STEP_SUMMARY").unwrap_or_else(|_| String::new());"#,
            ],
        );
        let findings = analyze_rust_env_requirements(&[p_if_let]);
        assert_zero_env_and_no_escalation(&findings, "rust if-let/var_os/ok/unwrap_or");

        // Exact check + write pattern where second call uses `.unwrap()` inside `.is_some()` guard.
        let p_check_write = patch(
            "src/ci.rs",
            &[
                r#"if std::env::var_os("GITHUB_STEP_SUMMARY").is_some() {"#,
                r#"    let summary = std::env::var("GITHUB_STEP_SUMMARY").unwrap();"#,
                r#"    append_summary(&summary);"#,
                "}",
            ],
        );
        let findings = analyze_rust_env_requirements(&[p_check_write]);
        assert_zero_env_and_no_escalation(&findings, "rust check + write");
    }

    #[test]
    fn optional_rust_multiline_chain_and_let_else_yield_zero_findings() {
        let p = patch(
            "src/ci.rs",
            &[
                r#"let summary = std::env::var("GITHUB_STEP_SUMMARY")"#,
                r#"    .unwrap_or_else(|_| String::new());"#,
                r#"let Ok(path) = std::env::var("GITHUB_STEP_SUMMARY") else {"#,
                r#"    return Ok(());"#,
                "};",
            ],
        );
        let findings = analyze_rust_env_requirements(&[p]);
        assert_zero_env_and_no_escalation(&findings, "rust multiline + let-else");
    }

    #[test]
    fn optional_github_step_summary_in_ts_yields_zero_findings() {
        // Exact Vista #958 pattern: check + append in TypeScript.
        let p_direct = patch(
            "src/ci.ts",
            &[
                "if (process.env.GITHUB_STEP_SUMMARY) {",
                "  fs.appendFileSync(process.env.GITHUB_STEP_SUMMARY, line);",
                "}",
                "const alt = process.env.GITHUB_STEP_SUMMARY ?? '';",
                "const alt2 = process.env.GITHUB_STEP_SUMMARY || '';",
            ],
        );
        let findings = analyze_js_ts_breaking_changes(&[p_direct]);
        assert_zero_env_and_no_escalation(&findings, "ts check + write");

        // Local variable alias checked conditionally.
        let p_alias = patch(
            "src/ci.ts",
            &[
                "const summaryPath = process.env.GITHUB_STEP_SUMMARY;",
                "if (summaryPath) {",
                "  fs.appendFileSync(summaryPath, line);",
                "}",
            ],
        );
        let findings = analyze_js_ts_breaking_changes(&[p_alias]);
        assert_zero_env_and_no_escalation(&findings, "ts local alias check + write");

        // Early return guard.
        let p_early = patch(
            "src/ci.ts",
            &[
                "if (!process.env.GITHUB_STEP_SUMMARY) return;",
                "fs.appendFileSync(process.env.GITHUB_STEP_SUMMARY, line);",
            ],
        );
        let findings = analyze_js_ts_breaking_changes(&[p_early]);
        assert_zero_env_and_no_escalation(&findings, "ts early return guard");
    }

    #[test]
    fn optional_github_step_summary_in_python_yields_zero_findings() {
        let p_get = patch(
            "src/ci.py",
            &[
                r#"if os.environ.get("GITHUB_STEP_SUMMARY"):"#,
                r#"    with open(os.environ["GITHUB_STEP_SUMMARY"], "a") as f:"#,
                r#"        f.write(msg)"#,
                r#"extra = os.getenv("GITHUB_STEP_SUMMARY", "")"#,
            ],
        );
        let findings = analyze_non_js_non_rust_env_requirements(&[p_get]);
        assert_zero_env_and_no_escalation(&findings, "python os.environ.get + os.getenv");

        let p_in = patch(
            "src/ci.py",
            &[
                r#"if "GITHUB_STEP_SUMMARY" in os.environ:"#,
                r#"    with open(os.environ["GITHUB_STEP_SUMMARY"], "a") as f:"#,
                r#"        f.write(msg)"#,
            ],
        );
        let findings = analyze_all_breaking_changes(&[p_in]);
        assert_zero_env_and_no_escalation(&findings, "python membership check + write");
    }

    #[test]
    fn optional_github_step_summary_in_shell_yields_zero_findings() {
        let p_shell = patch(
            "scripts/ci.sh",
            &[
                r#"if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then"#,
                r#"    echo "Summary" >> "$GITHUB_STEP_SUMMARY""#,
                "fi",
            ],
        );
        let findings = analyze_non_js_non_rust_env_requirements(std::slice::from_ref(&p_shell));
        assert_zero_env_and_no_escalation(&findings, "shell check + write (production path)");

        let findings_all = analyze_all_breaking_changes(&[p_shell]);
        assert_zero_env_and_no_escalation(&findings_all, "shell check + write (all)");
    }

    #[test]
    fn required_env_var_referenced_multiple_times_is_detected_once() {
        // Rust positive control: repeated .expect() / .unwrap() -> 1 deduplicated finding.
        let p_rust = patch(
            "src/auth.rs",
            &[
                r#"let key = std::env::var("FOO").expect("FOO is required");"#,
                r#"let key_again = std::env::var("FOO").unwrap();"#,
            ],
        );
        let findings_rust = analyze_rust_env_requirements(&[p_rust]);
        assert_eq!(env_vars(&findings_rust), vec!["FOO".to_string()]);
        let breakdown = breaking_change_breakdown(&findings_rust);
        assert_eq!(breakdown.new_env_requirements, 1);
        let mut merge = MergeRecommendation::Approve;
        let esc = apply_breaking_escalation(true, &findings_rust, &mut merge);
        assert_eq!(
            esc.as_deref(),
            Some("breaking API change detected: 1 finding")
        );

        // Python positive control: repeated os.environ["FOO"] -> 1 deduplicated finding.
        let p_py = patch(
            "src/auth.py",
            &[
                r#"first = os.environ["FOO"]"#,
                r#"second = os.environ["FOO"]"#,
            ],
        );
        let findings_py = analyze_non_js_non_rust_env_requirements(&[p_py]);
        assert_eq!(env_vars(&findings_py), vec!["FOO".to_string()]);

        // TS positive control: repeated unguarded process.env.FOO -> 1 deduplicated finding.
        let p_ts = patch(
            "src/auth.ts",
            &["const a = process.env.FOO;", "const b = process.env.FOO;"],
        );
        let findings_ts = analyze_js_ts_breaking_changes(&[p_ts]);
        assert_eq!(env_vars(&findings_ts), vec!["FOO".to_string()]);

        // Shell positive control: repeated ${FOO:?...} -> 1 deduplicated finding.
        let p_sh = patch(
            "scripts/auth.sh",
            &[
                r#": "${FOO:?FOO must be set}""#,
                r#"echo "${FOO:?missing}" >/dev/null"#,
            ],
        );
        let findings_sh = analyze_non_js_non_rust_env_requirements(&[p_sh]);
        assert_eq!(env_vars(&findings_sh), vec!["FOO".to_string()]);
    }

    #[test]
    fn cross_language_dedup_keeps_highest_risk_and_single_count() {
        let p_deep_rs = patch(
            "src/internal/deep/mod.rs",
            &[r#"let k = std::env::var("SHARED_SECRET").expect("missing");"#],
        );
        let p_root_ts = patch(
            "src/index.ts",
            &["export const secret = process.env.SHARED_SECRET;"],
        );
        let mut combined = analyze_js_ts_breaking_changes(&[p_root_ts]);
        combined.extend(analyze_rust_env_requirements(&[p_deep_rs]));
        deduplicate_env_requirements(&mut combined);
        assert_eq!(env_vars(&combined), vec!["SHARED_SECRET".to_string()]);
        assert_eq!(combined[0].risk_level, BreakingRisk::High);
    }

    #[test]
    fn cargo_builtin_env_macro_is_ignored() {
        let p = patch(
            "src/build_info.rs",
            &[
                r#"const MANIFEST: &str = env!("CARGO_MANIFEST_DIR");"#,
                r#"const OUT: &str = env!("OUT_DIR");"#,
            ],
        );
        let findings = analyze_rust_env_requirements(&[p]);
        assert_zero_env_and_no_escalation(&findings, "cargo builtin env!");
    }

    #[test]
    fn additional_optional_and_required_edge_cases() {
        // Rust: `.unwrap_or_else(...).parse().unwrap()` is optional for the env var,
        // while `?` and `let Ok(...) else { panic!(...) }` are required.
        let p_rust_opt = patch(
            "src/cfg.rs",
            &[
                r#"let port: u16 = std::env::var("OPT_PORT").unwrap_or_else(|_| "8080".into()).parse().unwrap();"#,
            ],
        );
        assert_zero_env_and_no_escalation(
            &analyze_rust_env_requirements(&[p_rust_opt]),
            "rust unwrap_or + parse().unwrap()",
        );

        let p_rust_req = patch(
            "src/cfg.rs",
            &[
                r#"let a = std::env::var("REQ_TOKEN")?;"#,
                r#"let Ok(b) = std::env::var("REQ_PANIC") else { panic!("missing"); };"#,
            ],
        );
        assert_eq!(
            env_vars(&analyze_rust_env_requirements(&[p_rust_req])),
            vec!["REQ_TOKEN".to_string(), "REQ_PANIC".to_string()]
        );

        // TS: template interpolation mixing required and fallback vars, plus destructuring & throw guard.
        let p_ts_mixed = patch(
            "src/cfg.ts",
            &[
                "const addr = `${process.env.HOST_REQ}:${process.env.PORT_OPT ?? \"8080\"}`;",
                "const { GITHUB_STEP_SUMMARY, OPT_FLAG = \"0\" } = process.env;",
                "if (GITHUB_STEP_SUMMARY) { console.log(GITHUB_STEP_SUMMARY); }",
                "if (!process.env.SECRET_REQ) { throw new Error(\"missing\"); }",
            ],
        );
        assert_eq!(
            env_vars(&analyze_js_ts_breaking_changes(&[p_ts_mixed])),
            vec!["HOST_REQ".to_string(), "SECRET_REQ".to_string()]
        );

        // Python: try/except KeyError is optional; if not ... raise is required.
        let p_py_try = patch(
            "src/cfg.py",
            &[
                "try:",
                "    summary = os.environ[\"GITHUB_STEP_SUMMARY\"]",
                "except KeyError:",
                "    summary = None",
            ],
        );
        assert_zero_env_and_no_escalation(
            &analyze_non_js_non_rust_env_requirements(&[p_py_try]),
            "python try/except KeyError",
        );

        let p_py_raise = patch(
            "src/cfg.py",
            &[
                "if not os.environ.get(\"REQ_PY_KEY\"):",
                "    raise RuntimeError(\"missing\")",
            ],
        );
        assert_eq!(
            env_vars(&analyze_non_js_non_rust_env_requirements(&[p_py_raise])),
            vec!["REQ_PY_KEY".to_string()]
        );

        // Shell: early return 0 on -z is optional; exit 1 on -z is required.
        let p_sh_opt = patch(
            "scripts/cfg.sh",
            &[
                "if [ -z \"${GITHUB_STEP_SUMMARY:-}\" ]; then",
                "    return 0",
                "fi",
                "echo \"ok\" >> \"$GITHUB_STEP_SUMMARY\"",
            ],
        );
        assert_zero_env_and_no_escalation(
            &analyze_non_js_non_rust_env_requirements(&[p_sh_opt]),
            "shell -z return 0",
        );

        let p_sh_req = patch(
            "scripts/cfg.sh",
            &[
                "if [ -z \"${REQ_SH_KEY:-}\" ]; then",
                "    echo \"missing\" >&2",
                "    exit 1",
                "fi",
            ],
        );
        assert_eq!(
            env_vars(&analyze_non_js_non_rust_env_requirements(&[p_sh_req])),
            vec!["REQ_SH_KEY".to_string()]
        );
    }

    #[test]
    fn non_ascii_utf8_in_statements_does_not_panic() {
        let p_rust = patch(
            "src/unicode.rs",
            &[
                r#"let label = "za\u{301}żółć"; let _ = label; let x = std::env::var("UTF8_REQ").expect("req");"#,
                "let label2 = \"café\u{301}\"; let opt = std::env::var(\"UTF8_OPT\").ok();",
                "let quote = '\"'; let opt2 = std::env::var(\"UTF8_OPT2\").unwrap_or_default();",
            ],
        );
        assert_eq!(
            env_vars(&analyze_rust_env_requirements(&[p_rust])),
            vec!["UTF8_REQ".to_string()]
        );

        let p_ts = patch(
            "src/unicode.ts",
            &[
                "const prefix = \"za\u{301}żółć\"; const v = process.env.TS_UTF8_OPT ?? \"\";",
                "const prefix2 = \"café\u{301}\"; const r = process.env.TS_UTF8_REQ;",
            ],
        );
        assert_eq!(
            env_vars(&analyze_js_ts_breaking_changes(&[p_ts])),
            vec!["TS_UTF8_REQ".to_string()]
        );

        let p_py = patch(
            "src/unicode.py",
            &[
                "label = \"za\u{301}żółć\"; v = os.environ.get(\"PY_UTF8_OPT\")",
                "label2 = \"café\u{301}\"; r = os.environ[\"PY_UTF8_REQ\"]",
            ],
        );
        assert_eq!(
            env_vars(&analyze_non_js_non_rust_env_requirements(&[p_py])),
            vec!["PY_UTF8_REQ".to_string()]
        );
    }
}
