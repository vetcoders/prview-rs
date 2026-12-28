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
use crate::rust_source::SourceScanner;
use std::borrow::Cow;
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
            } else if is_shell_script_path(path) {
                Some(EnvDialect::Shell)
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

/// Environment variables the base revision already required, from whole base
/// files, kept apart by what the evidence was.
///
/// The requirement analyzer reads diff hunks, so a hunk that only moves or
/// re-indents an existing read — or rewrites a log line that names the
/// variable beside a `.env` marker — looks like a new requirement. Read over
/// the complete base contents of the changed files, the same analyzer says
/// what the program already required before the change.
///
/// The two kinds of evidence are not interchangeable. A marker is text — a
/// comment, a log message beside `.env` — and it says nothing about whether
/// the old code read the variable at all, let alone required it. So only a
/// base read in code may suppress a requirement the target reads in code;
/// a marker at the base may suppress only a target finding that is itself
/// nothing but a marker.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BaseEnvRequirements {
    /// Required by code at the base (markers excluded).
    pub code: HashSet<String>,
    /// Required by code or named by a marker at the base.
    pub code_or_marker: HashSet<String>,
}

impl BaseEnvRequirements {
    /// What every one of several bases required: a requirement is old only if
    /// no base lacked it.
    pub fn intersect(&self, other: &Self) -> Self {
        Self {
            code: self.code.intersection(&other.code).cloned().collect(),
            code_or_marker: self
                .code_or_marker
                .intersection(&other.code_or_marker)
                .cloned()
                .collect(),
        }
    }
}

fn env_variables(findings: Vec<BreakingFinding>) -> HashSet<String> {
    findings
        .into_iter()
        .filter_map(|finding| match finding.kind {
            BreakingKind::NewEnvRequirement { variable } => Some(variable),
            _ => None,
        })
        .collect()
}

/// Visit added and context lines in Rust hunks with their target line numbers
/// and byte positions in the patch. Removed lines do not advance the target.
fn visit_rust_target_lines<'a>(patch: &'a str, mut visit: impl FnMut(&str, usize, usize, &'a str)) {
    if !patch.contains("env") && !patch.contains("REQUIRED_ENV") {
        return;
    }
    let mut sides = LegacyPatchSides::default();
    let mut next = None;
    let mut cursor = 0;
    for raw in patch.split_inclusive('\n') {
        let start = cursor;
        cursor += raw.len();
        let line = raw.trim_end_matches('\n');
        if sides.read(line).is_some() {
            next = None;
            continue;
        }
        if line.starts_with("@@") {
            next = super::common::parse_patch_new_start(line);
            continue;
        }
        let Some(number) = next else { continue };
        if !line.starts_with(['+', ' ']) {
            continue;
        }
        next = number.checked_add(1);
        if sides.new.ends_with(".rs") {
            visit(&sides.new, number, start, &line[1..]);
        }
    }
}

/// Project just the requested target lines from a full Rust source file. Read
/// the source in order so a comment or literal opened outside a hunk has the
/// same lexical meaning inside it. If the patch and source disagree, neither
/// the lexical projection nor the test classification is trustworthy.
fn rust_target_projection(
    source: &str,
    mut requested: Vec<(usize, &str)>,
) -> Option<HashMap<usize, String>> {
    requested.sort_unstable_by_key(|(number, _)| *number);
    let mut requested = requested.into_iter().peekable();
    let tests = if source.contains("test") {
        super::patterns::build_test_line_set(source)
    } else {
        HashSet::new()
    };
    let mut scanner = RustEnvScanner::default();
    let mut projection = HashMap::new();
    for (index, line) in source.lines().enumerate() {
        let number = index + 1;
        let code = scanner.code(line);
        let mut needed = false;
        while let Some(&(requested_number, expected)) = requested.peek()
            && requested_number == number
        {
            if expected.strip_suffix('\r').unwrap_or(expected) != line {
                return None;
            }
            requested.next();
            needed = true;
        }
        if needed {
            if tests.contains(&number) {
                // Remove all test lines, including any lexical delimiters.
                projection.insert(number, String::new());
            } else if code != line
                && !line
                    .strip_prefix(code.as_ref())
                    .is_some_and(|tail| tail.starts_with("//"))
            {
                let mut replacement = code.into_owned();
                // Explicit markers are textual evidence even if they occur
                // in comments or literals. Keep their original text in a
                // line comment, where it cannot become a code-derived read.
                if contains_token_word(line, "REQUIRED_ENV")
                    || contains_standalone_dotenv_marker(line)
                {
                    replacement.push_str(" // ");
                    replacement.push_str(line);
                }
                projection.insert(number, replacement);
            }
        }
        if requested.peek().is_none() {
            break;
        }
    }
    requested.peek().is_none().then_some(projection)
}

/// Give the environment scan a production-only view of the Rust hunks.
/// Both test modules and lexical context can start outside a hunk. Read the
/// target source once per needed file, project only the lines in the hunks,
/// and leave line numbering and the original patch intact for other analyses.
pub(crate) fn production_env_patches<'a>(
    patches: &'a [String],
    mut target_source: impl FnMut(&str) -> Option<String>,
) -> Cow<'a, [String]> {
    let mut requested = HashMap::<String, Vec<(usize, &str)>>::new();
    for patch in patches {
        visit_rust_target_lines(patch, |path, number, _, content| {
            if let Some(lines) = requested.get_mut(path) {
                lines.push((number, content));
            } else {
                requested.insert(path.to_owned(), vec![(number, content)]);
            }
        });
    }
    let projections: HashMap<_, _> = requested
        .into_iter()
        .filter_map(|(path, lines)| {
            let source = target_source(&path)?;
            let projection = rust_target_projection(&source, lines)?;
            (!projection.is_empty()).then_some((path, projection))
        })
        .collect();

    let mut output = Cow::Borrowed(patches);
    if projections.is_empty() {
        return output;
    }
    for (index, patch) in patches.iter().enumerate() {
        let mut kept = String::new();
        let mut copied = 0;
        visit_rust_target_lines(patch, |path, number, start, content| {
            if let Some(replacement) = projections.get(path).and_then(|lines| lines.get(&number)) {
                kept.push_str(&patch[copied..start + 1]);
                kept.push_str(replacement);
                if content.ends_with('\r') {
                    kept.push('\r');
                }
                copied = start + 1 + content.len();
            }
        });
        if copied != 0 {
            kept.push_str(&patch[copied..]);
            output.to_mut()[index] = kept;
        }
    }
    output
}

pub fn env_requirements_required_at_base<'a>(
    base_files: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> BaseEnvRequirements {
    let mut base = BaseEnvRequirements::default();
    for (path, content) in base_files {
        if env_dialect_for_path(path).is_none() {
            continue;
        }
        let mut patch = format!(
            "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -0,0 +1,{} @@\n",
            content.lines().count()
        );
        let test_lines = if path.ends_with(".rs") && content.contains("test") {
            super::patterns::build_test_line_set(content)
        } else {
            HashSet::new()
        };
        for (index, line) in content.lines().enumerate() {
            patch.push('+');
            if !test_lines.contains(&(index + 1)) {
                patch.push_str(line);
            }
            patch.push('\n');
        }
        base.code
            .extend(env_variables(analyze_env_requirements_in_patch_with(
                &patch,
                EnvScanScope::AllCodeAndScripts,
                MarkerReads::Exclude,
            )));
        base.code_or_marker
            .extend(env_variables(analyze_env_requirements_in_patch_with(
                &patch,
                EnvScanScope::AllCodeAndScripts,
                MarkerReads::Include,
            )));
    }
    base
}

/// Drop `NewEnvRequirement` findings the base already required, comparing
/// like with like (see [`BaseEnvRequirements`]). `patch_texts` are the review's
/// patches: a finding the target reads in code is kept unless the base read it
/// in code too. Other findings are untouched.
pub fn drop_env_requirements_required_at_base(
    findings: &mut Vec<BreakingFinding>,
    patch_texts: &[String],
    base: &BaseEnvRequirements,
) {
    let target_code: HashSet<String> = patch_texts
        .iter()
        .flat_map(|patch| {
            env_variables(analyze_env_requirements_in_patch_with(
                patch,
                EnvScanScope::AllCodeAndScripts,
                MarkerReads::Exclude,
            ))
        })
        .collect();
    findings.retain(|finding| match &finding.kind {
        BreakingKind::NewEnvRequirement { variable } => {
            if target_code.contains(variable) {
                !base.code.contains(variable)
            } else {
                !base.code_or_marker.contains(variable)
            }
        }
        _ => true,
    });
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
    analyze_env_requirements_in_patch_with(patch, scope, MarkerReads::Include)
}

/// Whether explicit `REQUIRED_ENV` / standalone `.env` markers count.
///
/// A marker is a textual hint — a log line, a comment, a message naming a
/// variable beside `.env` — not a read the program performs. Code-derived and
/// marker-derived requirements are told apart wherever one is used to
/// suppress the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MarkerReads {
    Include,
    Exclude,
}

fn analyze_env_requirements_in_patch_with(
    patch: &str,
    scope: EnvScanScope,
    markers: MarkerReads,
) -> Vec<BreakingFinding> {
    let mut findings = Vec::new();
    let mut sides = LegacyPatchSides::default();
    let mut active_file = String::new();
    let mut active_dialect: Option<EnvDialect> = None;
    let mut current_hunk: Vec<HunkLine<'_>> = Vec::new();
    let mut in_hunk = false;

    for line in patch.lines() {
        if let Some(header) = sides.read(line) {
            if header == LegacyPatchHeader::Section && !current_hunk.is_empty() {
                if let Some(dialect) = active_dialect {
                    analyze_hunk(&active_file, dialect, &current_hunk, markers, &mut findings);
                }
                current_hunk.clear();
            }
            if header == LegacyPatchHeader::Section {
                in_hunk = false;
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
                analyze_hunk(&active_file, dialect, &current_hunk, markers, &mut findings);
                current_hunk.clear();
            }
            in_hunk = true;
            continue;
        }

        if !in_hunk
            && (line.starts_with("---")
                || line.starts_with("+++")
                || (!line.starts_with('+') && !line.starts_with('-')))
        {
            continue;
        }
        if line.starts_with('\\') || line.starts_with('-') {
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
        analyze_hunk(&active_file, dialect, &current_hunk, markers, &mut findings);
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
    stmt_end_idx: usize,
    clean_lines: &'a [&'a str],
    indents: &'a [usize],
    idx: usize,
    indent: usize,
    active_guards: &'a HashSet<String>,
}

/// A stateful Rust code view that hides comments and literal examples while
/// retaining ordinary string literals, which can name an environment variable.
#[derive(Default)]
struct RustEnvScanner {
    literals: SourceScanner,
    tokens: SourceScanner,
}

impl RustEnvScanner {
    fn code<'a>(&mut self, line: &'a str) -> Cow<'a, str> {
        let started_in_literal = self.literals.carries_literal();
        let (code, spans) = self.literals.code_with_literal_spans(line);
        let ends_in_literal = self.literals.carries_literal();
        // The token view inserts a separator for each block comment and a
        // quote marker for every literal fragment. Restore only the literals
        // understood by the downstream statement scanner. In particular,
        // `let/*comment*/value` must not turn into a single identifier.
        let tokens = self.tokens.code_for_tokens(line);
        if spans.is_empty() {
            return tokens;
        }

        let mut masked = String::with_capacity(code.len());
        let mut copied = 0;
        for (index, ((marker, _), span)) in tokens.match_indices('"').zip(&spans).enumerate() {
            masked.push_str(&tokens[copied..marker]);
            let literal = &code[span.clone()];
            let fragment =
                (started_in_literal && index == 0) || (ends_in_literal && index + 1 == spans.len());
            let raw =
                literal.starts_with('r') || literal.starts_with("br") || literal.starts_with("cr");
            if !fragment && !raw {
                masked.push_str(literal);
            } else {
                masked.push('"');
                // A complete raw string can itself name an environment
                // variable. Keep that simple value, never arbitrary example
                // code that could be mistaken for an executable expression.
                if !fragment
                    && literal.starts_with('r')
                    && let Some((_, rest)) = literal.split_once('"')
                    && let Some((value, _)) = rest.rsplit_once('"')
                    && is_valid_env_var_name(value)
                {
                    masked.push_str(value);
                }
                masked.push('"');
            }
            copied = marker + 1;
        }
        masked.push_str(&tokens[copied..]);
        Cow::Owned(masked)
    }
}

fn analyze_hunk(
    file: &str,
    dialect: EnvDialect,
    lines: &[HunkLine<'_>],
    markers: MarkerReads,
    findings: &mut Vec<BreakingFinding>,
) {
    let mut rust_scanner = RustEnvScanner::default();
    let code_lines: Vec<Cow<'_, str>> = lines
        .iter()
        .map(|line| {
            if dialect == EnvDialect::Rust {
                rust_scanner.code(line.raw)
            } else {
                Cow::Borrowed(strip_inline_comment(line.raw, dialect))
            }
        })
        .collect();
    let clean_lines: Vec<&str> = code_lines.iter().map(|line| line.trim()).collect();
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
                        if indent <= top.indent {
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
        let (stmt, cur_start, cur_end, stmt_end_idx) =
            if !clean.is_empty() && !is_comment_only_line(clean, dialect) {
                statement_window(&clean_lines, idx, dialect)
            } else {
                (String::new(), 0, 0, idx)
            };

        // Explicit `REQUIRED_ENV` / standalone `.env` marker on added lines.
        if lines[idx].is_added && markers == MarkerReads::Include {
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
            stmt_end_idx,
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
            let (opens, closes) = count_braces(clean, dialect);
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
                if dialect == EnvDialect::Rust
                    && b == b'\''
                    && !is_rust_char_literal_start(bytes, i)
                {
                    i += 1;
                    continue;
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

fn is_rust_char_literal_start(bytes: &[u8], i: usize) -> bool {
    bytes.get(i) == Some(&b'\'')
        && (bytes.get(i + 1) == Some(&b'\\') || bytes.get(i + 2) == Some(&b'\''))
}

fn count_braces(line: &str, dialect: EnvDialect) -> (usize, usize) {
    let mut opens = 0usize;
    let mut closes = 0usize;
    let mut quote: Option<u8> = None;
    let mut escaped = false;
    let bytes = line.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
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
            b'"' | b'\'' | b'`' => {
                if dialect == EnvDialect::Rust
                    && b == b'\''
                    && !is_rust_char_literal_start(bytes, i)
                {
                    continue;
                }
                quote = Some(b);
            }
            b'{' => opens += 1,
            b'}' => closes += 1,
            _ => {}
        }
    }
    (opens, closes)
}

fn delim_balance(text: &str, include_braces: bool, dialect: EnvDialect) -> i32 {
    let mut depth = 0i32;
    let mut quote: Option<u8> = None;
    let mut escaped = false;
    let bytes = text.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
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
            b'"' | b'\'' => {
                if dialect == EnvDialect::Rust
                    && b == b'\''
                    && !is_rust_char_literal_start(bytes, i)
                {
                    continue;
                }
                quote = Some(b);
            }
            b'`' if dialect != EnvDialect::Python => quote = Some(b),
            b'(' | b'[' => depth += 1,
            b')' | b']' => depth -= 1,
            b'{' if include_braces => depth += 1,
            b'}' if include_braces => depth -= 1,
            _ => {}
        }
    }
    depth
}

fn statement_window(
    clean_lines: &[&str],
    idx: usize,
    dialect: EnvDialect,
) -> (String, usize, usize, usize) {
    let mut start = idx;
    if dialect == EnvDialect::Python {
        // In Python, statements do not end with `;`. Walk backward only when an
        // earlier line leaves `()`/`[]`/`{}` open or explicitly continues with `\`.
        let mut trailing_balance = 0i32;
        for back in 1..=4 {
            let Some(prev_idx) = idx.checked_sub(back) else {
                break;
            };
            let prev = clean_lines[prev_idx];
            if prev.is_empty() || is_comment_only_line(prev, dialect) {
                break;
            }
            if prev.ends_with(';') || prev.ends_with(':') {
                break;
            }
            let bal = delim_balance(prev, true, EnvDialect::Python);
            if (prev.ends_with('\\') && start == prev_idx + 1)
                || (bal > 0 && bal + trailing_balance > 0)
            {
                start = prev_idx;
            }
            trailing_balance += bal;
        }
    } else {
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
            start = prev_idx;
        }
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

    let mut end_idx = idx;
    for (offset, next) in clean_lines
        .iter()
        .take(clean_lines.len().min(idx + 7))
        .skip(idx + 1)
        .copied()
        .enumerate()
    {
        if next.is_empty() || is_comment_only_line(next, dialect) {
            break;
        }
        let prev_line = parts.last().copied().unwrap_or("");
        if dialect == EnvDialect::Python {
            let balance = delim_balance(&acc, true, EnvDialect::Python);
            if balance <= 0 && !prev_line.ends_with('\\') {
                break;
            }
        } else {
            let balance = delim_balance(&acc, false, dialect);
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
        }
        acc.push(' ');
        acc.push_str(next);
        parts.push(next);
        end_idx = idx + 1 + offset;
    }

    (acc, cur_start, cur_end, end_idx)
}

/// Find the first `{` at paren/bracket depth 0 (outside string/char literals).
fn find_top_level_open_brace(s: &str, dialect: EnvDialect) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut paren_depth = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' || (b == b'`' && dialect != EnvDialect::Python) {
            i = skip_quoted_any(s, i);
            continue;
        }
        if b == b'\'' && (dialect != EnvDialect::Rust || is_rust_char_literal_start(bytes, i)) {
            i = skip_quoted_any(s, i);
            continue;
        }
        match b {
            b'(' | b'[' => paren_depth += 1,
            b')' | b']' => paren_depth = paren_depth.saturating_sub(1),
            b'{' if paren_depth == 0 => return Some(i),
            b';' if paren_depth == 0 => return None,
            _ => {}
        }
        i += 1;
    }
    None
}

/// Collect a brace-balanced `{ ... }` block starting either from the first
/// top-level `{` in `initial` or, if `initial` contains no `{`, from the next
/// non-empty line starting with `{` at `next_idx`.
/// Returns `(block_text, end_line_idx, trailing_after_close_brace)`.
fn collect_braced_block(
    initial: &str,
    clean_lines: &[&str],
    next_idx: usize,
    max_lines: usize,
    dialect: EnvDialect,
) -> Option<(String, usize, String)> {
    let (first_seg, mut cur_line_idx, mut scan_next_idx) =
        if let Some(open_pos) = find_top_level_open_brace(initial, dialect) {
            (&initial[open_pos..], next_idx.saturating_sub(1), next_idx)
        } else {
            // Only look ahead for an opening `{` on the next non-empty line if
            // `initial` didn't already terminate a statement.
            if initial.contains(';') {
                return None;
            }
            let mut found = None;
            for (j, &l) in clean_lines.iter().enumerate().skip(next_idx).take(2) {
                if l.is_empty() || is_comment_only_line(l, dialect) {
                    continue;
                }
                if let Some(open_pos) = find_top_level_open_brace(l, dialect)
                    && l[..open_pos].trim().is_empty()
                {
                    found = Some((&l[open_pos..], j, j + 1));
                }
                break;
            }
            found?
        };

    let mut out = String::new();
    let mut depth = 0usize;
    let mut seg = first_seg;
    let mut lines_read = 0usize;

    loop {
        let bytes = seg.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            let b = bytes[i];
            if b == b'"' || (b == b'`' && dialect != EnvDialect::Python) {
                i = skip_quoted_any(seg, i);
                continue;
            }
            if b == b'\'' && (dialect != EnvDialect::Rust || is_rust_char_literal_start(bytes, i)) {
                i = skip_quoted_any(seg, i);
                continue;
            }
            if b == b'{' {
                depth += 1;
            } else if b == b'}' {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    if !out.is_empty() {
                        out.push(' ');
                    }
                    out.push_str(&seg[..=i]);
                    return Some((out, cur_line_idx, seg[i + 1..].to_owned()));
                }
            }
            i += 1;
        }

        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(seg);
        lines_read += 1;
        if lines_read >= max_lines || scan_next_idx >= clean_lines.len() {
            return Some((out, cur_line_idx, String::new()));
        }
        seg = clean_lines[scan_next_idx];
        cur_line_idx = scan_next_idx;
        scan_next_idx += 1;
    }
}

/// Collect a single braceless statement (e.g. `return;` or `throw new Error(...)`),
/// stopping at top-level `;` or end of a complete line.
fn collect_single_statement(
    initial: &str,
    clean_lines: &[&str],
    next_idx: usize,
    max_lines: usize,
    dialect: EnvDialect,
) -> (String, usize, String) {
    let trimmed_init = initial.trim_start();
    let (first_seg, mut cur_line_idx, mut scan_next_idx) = if !trimmed_init.is_empty() {
        (trimmed_init, next_idx.saturating_sub(1), next_idx)
    } else {
        let mut found = None;
        for (j, &l) in clean_lines.iter().enumerate().skip(next_idx).take(2) {
            if l.is_empty() || is_comment_only_line(l, dialect) {
                continue;
            }
            found = Some((l, j, j + 1));
            break;
        }
        match found {
            Some(f) => f,
            None => return (String::new(), next_idx.saturating_sub(1), String::new()),
        }
    };

    let mut out = String::new();
    let mut depth = 0i32;
    let mut seg = first_seg;
    let mut lines_read = 0usize;

    loop {
        let bytes = seg.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            let b = bytes[i];
            if b == b'"' || b == b'`' {
                i = skip_quoted_any(seg, i);
                continue;
            }
            if b == b'\'' && (dialect != EnvDialect::Rust || is_rust_char_literal_start(bytes, i)) {
                i = skip_quoted_any(seg, i);
                continue;
            }
            match b {
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => depth -= 1,
                b';' if depth <= 0 => {
                    if !out.is_empty() {
                        out.push(' ');
                    }
                    out.push_str(&seg[..=i]);
                    return (out, cur_line_idx, seg[i + 1..].to_owned());
                }
                _ => {}
            }
            i += 1;
        }

        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(seg);
        lines_read += 1;
        let seg_trim = seg.trim_end();
        let continues = depth > 0
            || seg_trim.ends_with("&&")
            || seg_trim.ends_with("||")
            || seg_trim.ends_with("??")
            || seg_trim.ends_with(',')
            || seg_trim.ends_with('=')
            || seg_trim.ends_with('?')
            || seg_trim.ends_with(':')
            || seg_trim.ends_with('.');
        if !continues || lines_read >= max_lines || scan_next_idx >= clean_lines.len() {
            return (out, cur_line_idx, String::new());
        }
        seg = clean_lines[scan_next_idx];
        cur_line_idx = scan_next_idx;
        scan_next_idx += 1;
    }
}

/// Extract an immediately following `else` body (excluding `else if`) after a
/// closing `}` or single-statement `if` branch.
fn extract_trailing_else_after(
    trailing: &str,
    end_line_idx: usize,
    clean_lines: &[&str],
    dialect: EnvDialect,
) -> Option<String> {
    fn check_else(s: &str) -> Option<&str> {
        let t = s.trim_start();
        let rest = t.strip_prefix("else")?;
        if rest.is_empty()
            || (!is_ident_byte(rest.as_bytes()[0])
                && !rest.trim_start().starts_with("if ")
                && !rest.trim_start().starts_with("if("))
        {
            Some(rest)
        } else {
            None
        }
    }

    if let Some(after_else) = check_else(trailing) {
        if let Some((block, _, _)) =
            collect_braced_block(after_else, clean_lines, end_line_idx + 1, 16, dialect)
        {
            return Some(block);
        }
        let (stmt, _, _) =
            collect_single_statement(after_else, clean_lines, end_line_idx + 1, 6, dialect);
        return if stmt.is_empty() { None } else { Some(stmt) };
    }

    if !trailing.trim().is_empty() {
        return None;
    }

    for (j, &l) in clean_lines
        .iter()
        .enumerate()
        .skip(end_line_idx + 1)
        .take(2)
    {
        if l.is_empty() || is_comment_only_line(l, dialect) {
            continue;
        }
        if let Some(after_else) = check_else(l) {
            if let Some((block, _, _)) =
                collect_braced_block(after_else, clean_lines, j + 1, 16, dialect)
            {
                return Some(block);
            }
            let (stmt, _, _) = collect_single_statement(after_else, clean_lines, j + 1, 6, dialect);
            return if stmt.is_empty() { None } else { Some(stmt) };
        }
        break;
    }
    None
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
        if ctx.active_guards.contains(&call.var) || new_early_guards.contains(&call.var) {
            continue;
        }

        let prefix = ctx.stmt[..call.call_start].trim_end();
        let tail = extract_rust_chain_tail(&ctx.stmt[call.span_end..]);
        let classification = classify_rust_env_call(
            &call,
            prefix,
            tail,
            ctx.stmt,
            ctx.clean_lines,
            ctx.idx,
            ctx.stmt_end_idx,
        );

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
        if bytes[i] == b'\'' && is_rust_char_literal_start(bytes, i) {
            i = skip_quoted_any(stmt, i);
            continue;
        }
        if bytes[i] == b'"' {
            i = skip_quoted_any(stmt, i);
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
                i = skip_quoted_any(after, i);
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
    stmt_end_idx: usize,
) -> RustEnvOutcome {
    if call.callee == RustEnvCallee::EnvMacro {
        return if is_cargo_builtin_env(&call.var) {
            RustEnvOutcome::Optional
        } else {
            RustEnvOutcome::Required
        };
    }

    let starts_as_option = matches!(
        call.callee,
        RustEnvCallee::VarOs | RustEnvCallee::OptionEnvMacro
    );

    // `if let Ok(...) = env::var(...)` / `if let Some(...) = env::var_os(...)`
    if prefix.ends_with('=')
        && (prefix.contains("if let Ok(")
            || prefix.contains("while let Ok(")
            || prefix.contains("if let Some(")
            || prefix.contains("while let Some("))
    {
        if (prefix.contains("if let Ok(") || prefix.contains("if let Some("))
            && let Some((_, end_line, trailing)) = collect_braced_block(
                &stmt[call.span_end..],
                clean_lines,
                stmt_end_idx + 1,
                24,
                EnvDialect::Rust,
            )
            && let Some(else_body) =
                extract_trailing_else_after(&trailing, end_line, clean_lines, EnvDialect::Rust)
            && rust_body_fails(&else_body)
        {
            return RustEnvOutcome::Required;
        }
        return RustEnvOutcome::OptionalGuard;
    }

    // `if let Err(...) = env::var(...) { ... }` / `if let None = env::var_os(...) { ... }`
    if prefix.ends_with('=')
        && (prefix.contains("if let Err(")
            || (prefix.contains("if let ") && contains_token_word(prefix, "None")))
    {
        let body = collect_braced_block(
            &stmt[call.span_end..],
            clean_lines,
            stmt_end_idx + 1,
            16,
            EnvDialect::Rust,
        )
        .map(|(b, _, _)| b)
        .unwrap_or_default();
        return if rust_body_fails(&body) {
            RustEnvOutcome::Required
        } else if rust_body_exits_control_flow(&body) {
            RustEnvOutcome::EarlyReturnGuard
        } else {
            RustEnvOutcome::Optional
        };
    }

    // `let Ok(...) = env::var(...) else { ... };`
    if prefix.ends_with('=')
        && (prefix.contains("let Ok(") || prefix.contains("let Some("))
        && stmt[call.span_end..].contains(" else")
    {
        let else_body = collect_rust_else_body(stmt, call.span_end, clean_lines, stmt_end_idx);
        return if rust_body_fails(&else_body) {
            RustEnvOutcome::Required
        } else {
            RustEnvOutcome::EarlyReturnGuard
        };
    }

    // Direct `match std::env::var(...) { ... }` scrutinee (not inside an arm of another `match`).
    if is_direct_match_scrutinee(prefix) {
        match analyze_rust_chain(tail, starts_as_option) {
            RustChainResult::Required => return RustEnvOutcome::Required,
            RustChainResult::OptionalFallback => return RustEnvOutcome::Optional,
            _ => {}
        }
        let scrutinee_is_option = starts_as_option || tail.contains(".ok()");
        if let Some((match_block, _, _)) = collect_braced_block(
            &stmt[call.span_end..],
            clean_lines,
            stmt_end_idx + 1,
            24,
            EnvDialect::Rust,
        ) && rust_match_missing_arm_fails(&match_block, scrutinee_is_option)
        {
            return RustEnvOutcome::Required;
        }
        return RustEnvOutcome::Optional;
    }

    // Scan method chain left-to-right.
    let chain = analyze_rust_chain(tail, starts_as_option);
    match chain {
        RustChainResult::OptionalFallback => RustEnvOutcome::Optional,
        RustChainResult::PresenceCheck(is_positive) => {
            if is_in_if_condition(prefix) {
                let effective_positive = if prefix.trim_end().ends_with('!') {
                    !is_positive
                } else {
                    is_positive
                };
                if effective_positive {
                    if let Some((_, end_line, trailing)) = collect_braced_block(
                        &stmt[call.span_end..],
                        clean_lines,
                        stmt_end_idx + 1,
                        24,
                        EnvDialect::Rust,
                    ) && let Some(else_body) = extract_trailing_else_after(
                        &trailing,
                        end_line,
                        clean_lines,
                        EnvDialect::Rust,
                    ) && rust_body_fails(&else_body)
                    {
                        return RustEnvOutcome::Required;
                    }
                    RustEnvOutcome::OptionalGuard
                } else {
                    let body = collect_braced_block(
                        &stmt[call.span_end..],
                        clean_lines,
                        stmt_end_idx + 1,
                        16,
                        EnvDialect::Rust,
                    )
                    .map(|(b, _, _)| b)
                    .unwrap_or_default();
                    if rust_body_fails(&body) {
                        RustEnvOutcome::Required
                    } else if rust_body_exits_control_flow(&body) {
                        RustEnvOutcome::EarlyReturnGuard
                    } else {
                        RustEnvOutcome::Optional
                    }
                }
            } else {
                RustEnvOutcome::Optional
            }
        }
        RustChainResult::Required => RustEnvOutcome::Required,
        RustChainResult::Unconsumed => {
            if starts_as_option {
                return RustEnvOutcome::Optional;
            }
            // If bound to a local Result (`let r = std::env::var("FOO");`), check
            // the rest of the statement window and later lines in the hunk.
            if let Some(ident) = extract_rust_let_ident(prefix)
                && rust_local_var_unwrapped(
                    &ident,
                    &stmt[call.span_end + tail.len()..],
                    clean_lines,
                    stmt_end_idx + 1,
                    12usize.saturating_sub(stmt_end_idx.saturating_sub(idx)),
                )
            {
                return RustEnvOutcome::Required;
            }
            RustEnvOutcome::Optional
        }
    }
}

fn is_direct_match_scrutinee(prefix: &str) -> bool {
    let trimmed = prefix.trim_end().trim_end_matches('&').trim_end();
    if let Some(before) = trimmed.strip_suffix("match") {
        before.is_empty() || !is_ident_byte(*before.as_bytes().last().unwrap())
    } else {
        false
    }
}

/// Inspect the `Err(...)` (or `None` / `_`) arm(s) of a `match` block and return
/// `true` if any missing-value arm fails (panic/bail/return Err/process::exit/etc.).
fn rust_match_missing_arm_fails(match_block: &str, is_option: bool) -> bool {
    let trimmed = match_block.trim();
    let Some(interior) = trimmed.strip_prefix('{').and_then(|s| s.strip_suffix('}')) else {
        return false;
    };

    let bytes = interior.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b',') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let pat_start = i;
        let mut depth = 0usize;
        let mut arrow_pos = None;
        while i < bytes.len() {
            let b = bytes[i];
            if b == b'"' || (b == b'\'' && is_rust_char_literal_start(bytes, i)) {
                i = skip_quoted_any(interior, i);
                continue;
            }
            match b {
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => depth = depth.saturating_sub(1),
                b'=' if depth == 0 && bytes.get(i + 1) == Some(&b'>') => {
                    arrow_pos = Some(i);
                    break;
                }
                _ => {}
            }
            i += 1;
        }
        let Some(arrow) = arrow_pos else {
            break;
        };
        let pat = interior[pat_start..arrow].trim();
        i = arrow + 2;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let body_start = i;
        let body_end = if bytes.get(i) == Some(&b'{') {
            if let Some(close) = find_matching_delim(interior, i, b'{', b'}') {
                i = close + 1;
                i
            } else {
                i = bytes.len();
                i
            }
        } else {
            let mut body_depth = 0usize;
            while i < bytes.len() {
                let b = bytes[i];
                if b == b'"' || (b == b'\'' && is_rust_char_literal_start(bytes, i)) {
                    i = skip_quoted_any(interior, i);
                    continue;
                }
                match b {
                    b'(' | b'[' | b'{' => body_depth += 1,
                    b')' | b']' | b'}' => body_depth = body_depth.saturating_sub(1),
                    b',' if body_depth == 0 => break,
                    _ => {}
                }
                i += 1;
            }
            i
        };
        let arm_body = interior[body_start..body_end].trim();

        let is_missing_arm = if is_option {
            pat == "None"
                || pat.starts_with("None ")
                || pat.contains("::None")
                || pat == "_"
                || pat.starts_with("_ ")
        } else {
            pat.starts_with("Err(")
                || pat.starts_with("Err ")
                || pat.starts_with("Err{")
                || pat.contains("::Err(")
                || pat == "_"
                || pat.starts_with("_ ")
        };
        if is_missing_arm
            && (rust_body_fails(arm_body)
                || arm_body.starts_with("Err(")
                || arm_body.contains("=> Err("))
        {
            return true;
        }
    }
    false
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

fn collect_rust_else_body(
    stmt: &str,
    after_offset: usize,
    clean_lines: &[&str],
    stmt_end_idx: usize,
) -> String {
    let rest = &stmt[after_offset..];
    if let Some(pos) = rest.find(" else") {
        let after_else = &rest[pos + " else".len()..];
        if let Some((block, _, _)) = collect_braced_block(
            after_else,
            clean_lines,
            stmt_end_idx + 1,
            16,
            EnvDialect::Rust,
        ) {
            return block;
        }
    }
    String::new()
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

fn rust_body_exits_control_flow(body: &str) -> bool {
    contains_token_word(body, "return")
        || contains_token_word(body, "continue")
        || contains_token_word(body, "break")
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

/// Whether the `Result` a `let` bound to `ident` is unwrapped (`.unwrap()`,
/// `.expect(…)`) while that binding is still the one in scope.
///
/// Member and qualified paths do not refer to the local binding. A nested
/// `let` or closure parameter can shadow it temporarily; a same-scope `let`,
/// reassignment, fallback, or move ends the search. An initializer still sees
/// the old binding until its own statement finishes. Leaving the original
/// block also ends the search, even if the closing brace is on the declaration
/// line. This walk is shared by the hunk and base scans.
///
/// The lines are read through the shared [`SourceScanner`]: braces and names
/// inside string or char literals and comments are not code, a literal or
/// block comment carries across lines, and the text is walked by char.
fn rust_local_var_unwrapped(
    ident: &str,
    after_declaration: &str,
    clean_lines: &[&str],
    start_idx: usize,
    remaining_lines: usize,
) -> bool {
    let mut scanner = SourceScanner::default();
    let code = std::iter::once(after_declaration)
        .chain(
            clean_lines
                .iter()
                .skip(start_idx)
                .take(remaining_lines)
                .copied(),
        )
        .map(|line| scanner.code_for_tokens(line).into_owned())
        .collect::<Vec<_>>()
        .join("\n");
    let tokens = rust_result_tokens(&code);
    let mut block_depth = 0usize;
    let mut delimiter_depth = 0usize;
    let mut pending = Vec::<(usize, ResultUse)>::new();
    let mut shadowed_block = None;
    let mut closure_parameters = None::<(usize, bool)>;
    let mut shadowed_closure = None;
    let mut statement_let = None;
    let mut statement_macro = false;

    for (index, &token) in tokens.iter().enumerate() {
        let previous = index.checked_sub(1).map_or("", |i| tokens[i]);
        let qualified = matches!(previous, "." | "::");
        // A closure's expression body ends at an argument/statement boundary
        // in the enclosing delimiter group, not at a delimiter inside it.
        if shadowed_closure == Some(delimiter_depth) && matches!(token, "," | ";" | ")" | "]" | "}")
        {
            shadowed_closure = None;
        }

        if let Some((depth, shadows)) = closure_parameters.as_mut() {
            if token == "|" && *depth == delimiter_depth {
                if *shadows {
                    shadowed_closure = Some(delimiter_depth);
                }
                closure_parameters = None;
            } else if token == ident && !qualified {
                *shadows = true;
            }
        } else if shadowed_closure.is_none() && shadowed_block.is_none() {
            if token == "|"
                && matches!(
                    previous,
                    "" | "(" | "[" | "{" | "=" | "," | ";" | "=>" | "move" | "return" | "async"
                )
            {
                closure_parameters = Some((delimiter_depth, false));
            } else if token == ident && !qualified {
                match rust_result_use(&tokens, index, statement_let, statement_macro) {
                    ResultUse::Unwrapped => return true,
                    ResultUse::Consumed => return false,
                    rebind @ (ResultUse::Shadowed | ResultUse::Reassigned) => {
                        pending.push((delimiter_depth, rebind));
                    }
                    ResultUse::Read => {}
                }
            }
        }

        match token {
            "{" => {
                block_depth += 1;
                delimiter_depth += 1;
                statement_let = None;
                statement_macro = false;
            }
            "(" | "[" => delimiter_depth += 1,
            ";" | "}" | ")" | "]" => {
                if let Some(&(depth, rebind)) = pending.last()
                    && depth == delimiter_depth
                {
                    pending.pop();
                    if rebind == ResultUse::Reassigned || block_depth == 0 {
                        return false;
                    }
                    if token == ";" {
                        shadowed_block = Some(block_depth);
                    }
                }
                if token == "}" {
                    if block_depth == 0 {
                        return false;
                    }
                    block_depth -= 1;
                    if shadowed_block.is_some_and(|depth| depth > block_depth) {
                        shadowed_block = None;
                    }
                }
                if token != ";" {
                    delimiter_depth = delimiter_depth.saturating_sub(1);
                }
                if matches!(token, ";" | "}") {
                    statement_let = None;
                    statement_macro = false;
                }
            }
            "let" => statement_let = Some(index),
            "!" => statement_macro = true,
            _ => {}
        }
    }
    false
}

/// Split a literal-free window once. Delimiters, field selectors and adjacent
/// operators stay distinguishable without rescanning a statement for each use.
fn rust_result_tokens(code: &str) -> Vec<&str> {
    let is_ident_char = |c: char| c.is_alphanumeric() || c == '_';
    let mut tokens = Vec::new();
    let mut chars = code.char_indices().peekable();
    while let Some((start, ch)) = chars.next() {
        if ch.is_whitespace() {
            continue;
        }
        if is_ident_char(ch) {
            while chars.peek().is_some_and(|&(_, next)| is_ident_char(next)) {
                chars.next();
            }
        } else if chars.peek().is_some_and(|&(_, next)| {
            matches!(
                (ch, next),
                (':', ':') | ('=', '=') | ('=', '>') | ('|', '|')
            )
        }) {
            chars.next();
        }
        let end = chars.peek().map_or(code.len(), |&(pos, _)| pos);
        tokens.push(&code[start..end]);
    }
    tokens
}

/// What one use of a bound `Result` does with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResultUse {
    /// `.unwrap()` / `.expect(…)`.
    Unwrapped,
    /// Moved or converted: a later use of the name is another binding.
    Consumed,
    /// A declaration can shadow the name in the current lexical block.
    Shadowed,
    /// An assignment changes the original binding even inside a nested block.
    Reassigned,
    /// Only looked at; the binding lives on.
    Read,
}

fn rust_result_use(
    tokens: &[&str],
    index: usize,
    statement_let: Option<usize>,
    statement_macro: bool,
) -> ResultUse {
    let previous = index.checked_sub(1).map_or("", |i| tokens[i]);
    let before_previous = index.checked_sub(2).map_or("", |i| tokens[i]);
    let next = tokens.get(index + 1).copied().unwrap_or("");
    if next == "." {
        return match tokens.get(index + 2).copied().unwrap_or("") {
            "unwrap" | "expect" => ResultUse::Unwrapped,
            "is_ok" | "is_err" | "as_ref" | "as_deref" | "clone" | "iter" => ResultUse::Read,
            _ => ResultUse::Consumed,
        };
    }
    if previous == "&" || (previous == "mut" && before_previous == "&") {
        return ResultUse::Read;
    }
    if previous == "let" || (previous == "mut" && before_previous == "let") {
        return ResultUse::Shadowed;
    }
    if next == "=" {
        return ResultUse::Reassigned;
    }
    // `if let Ok(v) = ident`, `let Ok(v) = ident else { … }`, `let x = ident`
    // move it, unless the pattern binds nothing by value (`Err(ref e)`,
    // `Err(_)`).
    if previous == "="
        && let Some(let_at) = statement_let
    {
        let pattern = &tokens[let_at + 1..index - 1];
        let moves_nothing = pattern.contains(&"ref")
            || pattern
                .iter()
                .all(|word| matches!(*word, "_" | "Ok" | "Err" | "Some" | "None" | "(" | ")"));
        return if moves_nothing {
            ResultUse::Read
        } else {
            ResultUse::Consumed
        };
    }
    // Function arguments can move the result. A format macro's argument is
    // only read unless the argument itself unwraps or consumes the result.
    let moved = matches!(previous, "(" | ",") && !statement_macro;
    if previous == "match" || moved || next == "?" {
        return ResultUse::Consumed;
    }
    ResultUse::Read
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
    let next_idx = ctx.stmt_end_idx + 1;
    let file = ctx.file;
    let raw_trimmed = ctx.raw_trimmed;
    let is_added = ctx.is_added;

    // Check if an `if (<alias>)` opens a guard for a variable captured earlier.
    if let Some((alias_var, cond_kind, cond_close)) = match_jsts_alias_if(stmt, js_aliases) {
        let (body, else_body) =
            collect_jsts_if_body_and_else(stmt, cond_close, clean_lines, next_idx);
        match cond_kind {
            JsTsCondKind::PositivePresence => {
                if !jsts_body_fails(&body) && !else_body.as_deref().is_some_and(jsts_body_fails) {
                    new_block_guards.push(alias_var);
                }
            }
            JsTsCondKind::NegatedAbsence => {
                if !jsts_body_fails(&body) && jsts_body_exits_control_flow(&body) {
                    new_early_guards.push(alias_var);
                }
            }
            JsTsCondKind::ValueComparison => {}
        }
    }

    let accesses = find_jsts_env_accesses(stmt);
    for acc in accesses {
        if acc.span_start < ctx.cur_start || acc.span_start >= ctx.cur_end {
            continue;
        }
        if ctx.active_guards.contains(&acc.var) || new_early_guards.contains(&acc.var) {
            continue;
        }

        if acc.is_presence_check {
            if let Some((cond_kind, cond_close)) =
                classify_jsts_if_cond_at(stmt, acc.span_start, acc.span_end)
            {
                let (body, else_body) =
                    collect_jsts_if_body_and_else(stmt, cond_close, clean_lines, next_idx);
                match cond_kind {
                    JsTsCondKind::PositivePresence => {
                        if else_body.as_deref().is_some_and(jsts_body_fails) {
                            if is_added {
                                push_finding(file, &acc.var, raw_trimmed, findings);
                            }
                        } else {
                            new_block_guards.push(acc.var);
                        }
                    }
                    JsTsCondKind::NegatedAbsence => {
                        if jsts_body_fails(&body) {
                            if is_added {
                                push_finding(file, &acc.var, raw_trimmed, findings);
                            }
                        } else if jsts_body_exits_control_flow(&body) {
                            new_early_guards.push(acc.var);
                        }
                    }
                    JsTsCondKind::ValueComparison => {}
                }
            }
            continue;
        }

        if acc.has_destructure_default {
            continue;
        }

        if let Some(alias) = acc.destructured_alias {
            js_aliases.insert(alias.clone(), acc.var.clone());
            match jsts_alias_disposition(&alias, clean_lines, idx + 1) {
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
        if let Some((cond_kind, cond_close)) =
            classify_jsts_if_cond_at(stmt, acc.span_start, acc.span_end)
        {
            let (body, else_body) =
                collect_jsts_if_body_and_else(stmt, cond_close, clean_lines, next_idx);
            match cond_kind {
                JsTsCondKind::PositivePresence => {
                    if else_body.as_deref().is_some_and(jsts_body_fails) {
                        if is_added {
                            push_finding(file, &acc.var, raw_trimmed, findings);
                        }
                    } else {
                        new_block_guards.push(acc.var);
                    }
                }
                JsTsCondKind::NegatedAbsence => {
                    if jsts_body_fails(&body) {
                        if is_added {
                            push_finding(file, &acc.var, raw_trimmed, findings);
                        }
                    } else if jsts_body_exits_control_flow(&body) {
                        new_early_guards.push(acc.var);
                    }
                }
                JsTsCondKind::ValueComparison => {}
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
    destructured_alias: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AliasDisposition {
    Optional,
    Required,
    Uncertain,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JsTsCondKind {
    PositivePresence,
    NegatedAbsence,
    ValueComparison,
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
                        let env_len = if after_in_trim.starts_with("import.meta.env") {
                            "import.meta.env".len()
                        } else if after_in_trim.starts_with("Bun.env") {
                            "Bun.env".len()
                        } else {
                            "process.env".len()
                        };
                        let end = stmt.len() - after_in_trim.len() + env_len;
                        out.push(JsTsEnvAccess {
                            var: lit.to_owned(),
                            span_start: i,
                            span_end: end,
                            is_presence_check: true,
                            has_destructure_default: false,
                            destructured_alias: None,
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
                        destructured_alias: None,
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
                        destructured_alias: None,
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
                            destructured_alias: None,
                        });
                    }
                    i = close + 1;
                    continue;
                }
            } else if let Some(destructured) = parse_js_destructure(stmt, i) {
                for (var, local_alias, has_default) in destructured {
                    out.push(JsTsEnvAccess {
                        var,
                        span_start: i,
                        span_end: after_idx,
                        is_presence_check: false,
                        has_destructure_default: has_default,
                        destructured_alias: Some(local_alias),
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

fn parse_js_destructure(stmt: &str, env_pos: usize) -> Option<Vec<(String, String, bool)>> {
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
        let (raw_name, local_binding) = if let Some((lhs, rhs)) = p.split_once(':') {
            (lhs.trim(), rhs.trim())
        } else {
            (p, p)
        };
        let has_default = local_binding.contains('=');
        let env_name_clean = raw_name.split('=').next().unwrap_or("").trim();
        let env_name = parse_quoted_string_literal(env_name_clean)
            .unwrap_or_else(|| env_name_clean.to_owned());
        if !is_valid_env_var_name(&env_name) {
            continue;
        }
        let alias_candidate = local_binding.split('=').next().unwrap_or("").trim();
        let local_alias =
            if !alias_candidate.is_empty() && alias_candidate.bytes().all(is_ident_byte) {
                alias_candidate.to_owned()
            } else {
                env_name.clone()
            };
        vars.push((env_name, local_alias, has_default));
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

fn jsts_rhs_is_empty_or_nullish(rhs: &str) -> bool {
    let t = rhs.trim_start();
    let starts_word =
        |w: &str| t.starts_with(w) && t.as_bytes().get(w.len()).is_none_or(|b| !is_ident_byte(*b));
    starts_word("undefined")
        || starts_word("null")
        || t.starts_with("\"\"")
        || t.starts_with("''")
        || t.starts_with("``")
}

fn jsts_rhs_is_string_type(rhs: &str) -> bool {
    let t = rhs.trim_start();
    t.starts_with("\"string\"") || t.starts_with("'string'")
}

fn jsts_rhs_is_undefined_type(rhs: &str) -> bool {
    let t = rhs.trim_start();
    t.starts_with("\"undefined\"") || t.starts_with("'undefined'")
}

fn strip_jsts_eq_op(s: &str) -> Option<(bool, &str)> {
    let t = s.trim_start();
    if let Some(rest) = t.strip_prefix("===") {
        Some((true, rest.trim_start()))
    } else if let Some(rest) = t.strip_prefix("!==") {
        Some((false, rest.trim_start()))
    } else if let Some(rest) = t.strip_prefix("==") {
        Some((true, rest.trim_start()))
    } else if let Some(rest) = t.strip_prefix("!=") {
        Some((false, rest.trim_start()))
    } else {
        None
    }
}

fn jsts_is_nullish_or_empty_comparison(before: &str, after: &str) -> bool {
    let t_after = skip_js_member_chain(after.trim_start()).trim_start();
    if before.ends_with("typeof") {
        if let Some((_, rhs)) = strip_jsts_eq_op(t_after) {
            return jsts_rhs_is_string_type(rhs) || jsts_rhs_is_undefined_type(rhs);
        }
        return false;
    }
    if let Some((_, rhs)) = strip_jsts_eq_op(t_after) {
        return jsts_rhs_is_empty_or_nullish(rhs);
    }
    false
}

fn find_enclosing_jsts_if_cond(
    stmt: &str,
    expr_start: usize,
    expr_end: usize,
) -> Option<(usize, usize)> {
    let bytes = stmt.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if matches!(b, b'"' | b'\'' | b'`') {
            i = skip_quoted_any(stmt, i);
            continue;
        }
        let kw_len = if stmt[i..].starts_with("if")
            && (i == 0 || !is_ident_byte(bytes[i - 1]))
            && bytes.get(i + 2).is_none_or(|c| !is_ident_byte(*c))
        {
            Some(2)
        } else if stmt[i..].starts_with("while")
            && (i == 0 || !is_ident_byte(bytes[i - 1]))
            && bytes.get(i + 5).is_none_or(|c| !is_ident_byte(*c))
        {
            Some(5)
        } else {
            None
        };
        if let Some(len) = kw_len {
            let mut j = i + len;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if bytes.get(j) == Some(&b'(')
                && let Some(close) = find_matching_delim(stmt, j, b'(', b')')
                && expr_start > j
                && expr_end <= close
            {
                return Some((j, close));
            }
            i = j;
            continue;
        }
        i += 1;
    }
    None
}

fn classify_jsts_cond_expr(cond: &str, expr_start: usize, expr_end: usize) -> JsTsCondKind {
    let before = cond[..expr_start].trim_end();
    let after = cond[expr_end..].trim_start();
    let is_prefix_negated =
        (before.ends_with('!') && !before.ends_with("!!")) || before.ends_with("!(");

    // `typeof x !== "string"` / `typeof x === "undefined"` / `typeof x === "string"`
    if before.ends_with("typeof") {
        if let Some((is_eq, rhs)) = strip_jsts_eq_op(after) {
            if jsts_rhs_is_string_type(rhs) {
                return if is_eq {
                    JsTsCondKind::PositivePresence
                } else {
                    JsTsCondKind::NegatedAbsence
                };
            }
            if jsts_rhs_is_undefined_type(rhs) {
                return if is_eq {
                    JsTsCondKind::NegatedAbsence
                } else {
                    JsTsCondKind::PositivePresence
                };
            }
        }
        return JsTsCondKind::ValueComparison;
    }

    // `x.length === 0` / `!x.length` / `x.length > 0`
    if let Some(after_len) = after
        .strip_prefix(".length")
        .or_else(|| after.strip_prefix("?.length"))
        .filter(|rest| rest.as_bytes().first().is_none_or(|b| !is_ident_byte(*b)))
    {
        let t_len = after_len.trim_start();
        if is_prefix_negated {
            return JsTsCondKind::NegatedAbsence;
        }
        if t_len.starts_with("=== 0")
            || t_len.starts_with("== 0")
            || t_len.starts_with("<= 0")
            || t_len.starts_with("< 1")
        {
            return JsTsCondKind::NegatedAbsence;
        }
        if t_len.starts_with("> 0")
            || t_len.starts_with(">= 1")
            || t_len.starts_with("!== 0")
            || t_len.starts_with("!= 0")
        {
            return JsTsCondKind::PositivePresence;
        }
        return JsTsCondKind::ValueComparison;
    }

    // Comparisons: `x === undefined`, `x == null`, `x.trim() === ""`, vs `x === "legacy"`
    let after_chain = skip_js_member_chain(after).trim_start();
    if let Some((is_eq, rhs)) = strip_jsts_eq_op(after_chain) {
        if jsts_rhs_is_empty_or_nullish(rhs) {
            return if is_eq {
                JsTsCondKind::NegatedAbsence
            } else {
                JsTsCondKind::PositivePresence
            };
        }
        return JsTsCondKind::ValueComparison;
    }

    if is_prefix_negated {
        JsTsCondKind::NegatedAbsence
    } else {
        JsTsCondKind::PositivePresence
    }
}

fn classify_jsts_if_cond_at(
    stmt: &str,
    expr_start: usize,
    expr_end: usize,
) -> Option<(JsTsCondKind, usize)> {
    let (cond_open, cond_close) = find_enclosing_jsts_if_cond(stmt, expr_start, expr_end)?;
    let cond = &stmt[cond_open + 1..cond_close];
    let rel_start = expr_start - (cond_open + 1);
    let rel_end = expr_end - (cond_open + 1);
    Some((
        classify_jsts_cond_expr(cond, rel_start, rel_end),
        cond_close,
    ))
}

fn collect_jsts_if_body_and_else(
    stmt: &str,
    cond_close: usize,
    clean_lines: &[&str],
    next_idx: usize,
) -> (String, Option<String>) {
    let after_cond = &stmt[cond_close + 1..];
    if let Some((block, end_line, trailing)) =
        collect_braced_block(after_cond, clean_lines, next_idx, 16, EnvDialect::JsTs)
    {
        let else_body =
            extract_trailing_else_after(&trailing, end_line, clean_lines, EnvDialect::JsTs);
        return (block, else_body);
    }
    let (single, end_line, trailing) =
        collect_single_statement(after_cond, clean_lines, next_idx, 6, EnvDialect::JsTs);
    let else_body = extract_trailing_else_after(&trailing, end_line, clean_lines, EnvDialect::JsTs);
    (single, else_body)
}

fn jsts_body_fails(body: &str) -> bool {
    contains_token_word(body, "throw")
        || body.contains("process.exit(")
        || body.contains("Deno.exit(")
        || body.contains("reject(")
}

fn jsts_body_exits_control_flow(body: &str) -> bool {
    contains_token_word(body, "return")
        || contains_token_word(body, "continue")
        || contains_token_word(body, "break")
}

fn jsts_body_reassigns_alias(body: &str, alias: &str) -> bool {
    let mut start = 0;
    while let Some(rel) = find_token_word(&body[start..], alias) {
        let pos = start + rel;
        let after = body[pos + alias.len()..].trim_start();
        if after.starts_with('=') && !after.starts_with("==") {
            return true;
        }
        start = pos + alias.len();
    }
    false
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
        if find_token_word(line, alias).is_none() {
            continue;
        }
        let line_idx = start_idx + offset;
        let (line_stmt, cur_start, cur_end, stmt_end_idx) =
            statement_window(clean_lines, line_idx, EnvDialect::JsTs);
        let slice = &line_stmt[cur_start..cur_end];
        let mut search_from = 0;
        while let Some(rel) = find_token_word(&slice[search_from..], alias) {
            let pos = cur_start + search_from + rel;
            let end = pos + alias.len();
            search_from += rel + alias.len();

            if let Some((cond_kind, cond_close)) = classify_jsts_if_cond_at(&line_stmt, pos, end) {
                let (body, else_body) = collect_jsts_if_body_and_else(
                    &line_stmt,
                    cond_close,
                    clean_lines,
                    stmt_end_idx + 1,
                );
                let body_fails = jsts_body_fails(&body);
                match cond_kind {
                    JsTsCondKind::NegatedAbsence => {
                        if body_fails {
                            return AliasDisposition::Required;
                        }
                        if jsts_body_exits_control_flow(&body)
                            || jsts_body_reassigns_alias(&body, alias)
                            || else_body.as_deref().is_some_and(|eb| !jsts_body_fails(eb))
                        {
                            saw_optional = true;
                        }
                    }
                    JsTsCondKind::PositivePresence => {
                        if else_body.as_deref().is_some_and(jsts_body_fails) {
                            return AliasDisposition::Required;
                        }
                        if !body_fails {
                            saw_optional = true;
                        }
                    }
                    JsTsCondKind::ValueComparison => {
                        // Value checks like `if (token === "legacy")` are not optionality guards.
                    }
                }
                continue;
            }

            let before = line_stmt[..pos].trim_end();
            let after = line_stmt[end..].trim_start();
            if after.starts_with("??")
                || after.starts_with("||")
                || after.starts_with("?.")
                || (after.starts_with('?') && !after.starts_with("?."))
                || after.starts_with("&&")
                || before.ends_with("Boolean(")
                || before.ends_with("!!")
                || jsts_is_nullish_or_empty_comparison(before, after)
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

fn match_jsts_alias_if(
    stmt: &str,
    js_aliases: &HashMap<String, String>,
) -> Option<(String, JsTsCondKind, usize)> {
    for (alias, env_var) in js_aliases {
        let mut search_from = 0;
        while let Some(rel) = find_token_word(&stmt[search_from..], alias) {
            let pos = search_from + rel;
            let end = pos + alias.len();
            search_from = end;
            if let Some((cond_kind, cond_close)) = classify_jsts_if_cond_at(stmt, pos, end) {
                return Some((env_var.clone(), cond_kind, cond_close));
            }
        }
    }
    None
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
        if acc.span_start < ctx.cur_start || acc.span_start >= ctx.cur_end {
            continue;
        }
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
    span_start: usize,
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
                        span_start: i,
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
                        span_start: i,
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
                        span_start: i,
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
    for offset in 1..=24 {
        let j = try_idx + offset;
        let Some(&line) = clean_lines.get(j) else {
            break;
        };
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let l_indent = indents[j];
        if l_indent < try_indent {
            break;
        }
        if l_indent == try_indent {
            if line.starts_with("except") {
                let catches_key_error = line.starts_with("except:")
                    || line.contains("KeyError")
                    || line.contains("Exception");
                if catches_key_error {
                    let body = collect_py_body(clean_lines, indents, j, l_indent);
                    return !py_body_fails(&body);
                }
                continue;
            }
            if line.starts_with("else:") || line.starts_with("finally:") {
                continue;
            }
            break;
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

fn shell_closes_inline_if(clean: &str) -> bool {
    let bytes = clean.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if matches!(bytes[i], b'"' | b'\'') {
            i = skip_quoted_any(clean, i);
            continue;
        }
        if bytes[i] == b';' {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if clean[j..].starts_with("fi") {
                let after = j + 2;
                let end_ok = after >= bytes.len()
                    || matches!(bytes[after], b' ' | b'\t' | b';' | b'&' | b'|' | b')');
                if end_ok {
                    return true;
                }
            }
        }
        i += 1;
    }
    false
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

    // 2. Conditional `[ -n ... ]` / `[[ -n ... ]]` / `[[ -v ... ]]` / `[ -z ... ]` / `test ...`.
    if let Some((var, is_positive, test_end)) = find_shell_conditional_var(clean) {
        if is_positive {
            if opens_if {
                shell_guards.push(ShellIfGuard {
                    depth: *shell_depth,
                    vars: vec![var],
                });
            } else if let Some(or_body) =
                collect_shell_short_circuit_body(&clean[test_end..], "||", ctx.clean_lines, ctx.idx)
                && shell_body_fails(&or_body)
                && !ctx.active_guards.contains(&var)
                && ctx.is_added
            {
                push_finding(ctx.file, &var, ctx.raw_trimmed, findings);
            }
        } else {
            let body = if opens_if {
                Some(collect_shell_if_body(ctx.clean_lines, ctx.idx))
            } else {
                collect_shell_short_circuit_body(&clean[test_end..], "&&", ctx.clean_lines, ctx.idx)
            };
            if let Some(body) = body
                && shell_body_fails(&body)
                && !ctx.active_guards.contains(&var)
                && ctx.is_added
            {
                push_finding(ctx.file, &var, ctx.raw_trimmed, findings);
            }
        }
    }

    // Close one-line `if ...; then ...; fi` (or trailing `; fi`) on the same line.
    if !shell_closes_if(clean) && shell_closes_inline_if(clean) {
        shell_guards.retain(|g| g.depth < *shell_depth);
        *shell_depth = shell_depth.saturating_sub(1);
    }
}

fn collect_shell_short_circuit_body(
    after_test: &str,
    op: &str,
    clean_lines: &[&str],
    idx: usize,
) -> Option<String> {
    let trimmed = after_test.trim_start();
    let rhs = trimmed.strip_prefix(op)?.trim_start();
    if rhs.starts_with('{') && !rhs.contains('}') {
        let mut out = rhs.to_owned();
        for line in clean_lines.iter().skip(idx + 1).take(6) {
            out.push(' ');
            out.push_str(line);
            if line.contains('}') {
                break;
            }
        }
        Some(out)
    } else {
        Some(rhs.to_owned())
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

/// Extract an actual shell test expression (`[[ ... ]]`, `[ ... ]`, or `test ...`)
/// at a command boundary, returning `(inner_expr, negated_outer, end_byte_offset)`.
fn extract_shell_test_expr(clean: &str) -> Option<(&str, bool, usize)> {
    let bytes = clean.as_bytes();
    let mut i = 0;
    let mut at_cmd_start = true;
    let mut negated = false;

    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        if at_cmd_start {
            // Command prefixes that precede the test command: `if`, `elif`, `!`.
            if clean[i..].starts_with("if ") || clean[i..].starts_with("if\t") {
                i += 2;
                continue;
            }
            if clean[i..].starts_with("elif ") || clean[i..].starts_with("elif\t") {
                i += 4;
                continue;
            }
            if clean[i..].starts_with("! ") || clean[i..].starts_with("!\t") {
                negated = !negated;
                i += 1;
                continue;
            }

            if clean[i..].starts_with("[[ ") || clean[i..].starts_with("[[\t") {
                if let Some(rel_close) = clean[i + 2..].find("]]") {
                    let inner = clean[i + 2..i + 2 + rel_close].trim();
                    return Some((inner, negated, i + 2 + rel_close + 2));
                }
                return None;
            }
            if clean[i..].starts_with("[ ") || clean[i..].starts_with("[\t") {
                if let Some(rel_close) = clean[i + 1..].find(" ]") {
                    let inner = clean[i + 1..i + 1 + rel_close].trim();
                    return Some((inner, negated, i + 1 + rel_close + 2));
                }
                return None;
            }
            if clean[i..].starts_with("test ") || clean[i..].starts_with("test\t") {
                let start = i + 4;
                let mut end = start;
                while end < bytes.len() {
                    if matches!(bytes[end], b'"' | b'\'') {
                        end = skip_quoted_any(clean, end);
                        continue;
                    }
                    if bytes[end] == b';'
                        || clean[end..].starts_with("&&")
                        || clean[end..].starts_with("||")
                    {
                        break;
                    }
                    end += 1;
                }
                let inner = clean[start..end].trim();
                return Some((inner, negated, end));
            }
            at_cmd_start = false;
            negated = false;
        }

        if matches!(bytes[i], b'"' | b'\'') {
            i = skip_quoted_any(clean, i);
            continue;
        }
        if bytes[i] == b';' {
            at_cmd_start = true;
            negated = false;
            i += 1;
            continue;
        }
        if clean[i..].starts_with("&&") || clean[i..].starts_with("||") {
            at_cmd_start = true;
            negated = false;
            i += 2;
            continue;
        }
        i += 1;
    }
    None
}

fn find_shell_conditional_var(clean: &str) -> Option<(String, bool, usize)> {
    let (test_expr, negated_outer, test_end) = extract_shell_test_expr(clean)?;
    let has_flag = |flag: &str| {
        let mut start = 0;
        while let Some(rel) = test_expr[start..].find(flag) {
            let pos = start + rel;
            let prev_ok = pos == 0 || test_expr.as_bytes()[pos - 1].is_ascii_whitespace();
            if prev_ok {
                return true;
            }
            start = pos + 1;
        }
        false
    };

    let has_neg_inside = test_expr.starts_with("! ") || test_expr.contains(" ! ");
    let is_positive = has_flag("-n ") || has_flag("-v ");
    let is_negative = has_flag("-z ");
    if !is_positive && !is_negative {
        return None;
    }
    let var = extract_shell_var_in_test(test_expr)?;
    let mut effective_positive = is_positive && !is_negative;
    if has_neg_inside {
        effective_positive = !effective_positive;
    }
    if negated_outer {
        effective_positive = !effective_positive;
    }
    Some((var, effective_positive, test_end))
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
    for (offset, line) in clean_lines.iter().skip(if_idx).take(6).enumerate() {
        if offset > 0 && shell_closes_if(line) {
            break;
        }
        out.push_str(line);
        out.push(' ');
        if shell_closes_inline_if(line) {
            break;
        }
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

    #[test]
    fn env_scan_uses_the_target_test_module_even_outside_the_hunk() {
        let target = r#"#[cfg(test)]
mod tests {
    #[test]
    fn example() {
        // put FIXTURE_HOST in .env
        let _ = std::env::var("TEST_KEY").unwrap();
    }
}
#[cfg(not(test))]
pub fn live() { let _ = std::env::var("LIVE_TOKEN").unwrap(); }
"#;
        let change = "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n\
@@ -4,3 +4,4 @@\n     fn example() {\n-        // old\n+        // put FIXTURE_HOST in .env\n+        let _ = std::env::var(\"TEST_KEY\").unwrap();\n     }\n\
@@ -8,0 +10,1 @@\n+pub fn live() { let _ = std::env::var(\"LIVE_TOKEN\").unwrap(); }\n";
        let patches = vec![
            change.to_owned(),
            patch("src/other.rs", &["// REQUIRED_ENV OTHER_HOST"]),
        ];
        let view = production_env_patches(&patches, |path| {
            (path == "src/lib.rs").then(|| target.to_owned())
        });
        let mut vars = env_vars(&analyze_rust_env_requirements(&view));
        vars.sort();
        assert_eq!(vars, ["LIVE_TOKEN", "OTHER_HOST"]);
        assert_eq!(patches[0], change);
    }

    #[test]
    fn an_inline_test_at_the_base_cannot_hide_a_new_production_requirement() {
        let base = r#"#[cfg(test)]
mod tests {
    #[test]
    fn example() {
        let _ = std::env::var("SERVICE_TOKEN").expect("test only");
        // set FIXTURE_HOST in .env
    }
}
#[cfg(not(test))]
pub fn live() { let _ = std::env::var("LIVE_TOKEN").unwrap(); }
"#;
        let required = env_requirements_required_at_base([("src/lib.rs", base)]);
        assert!(required.code.contains("LIVE_TOKEN"));
        assert!(!required.code.contains("SERVICE_TOKEN"));
        assert!(!required.code_or_marker.contains("FIXTURE_HOST"));
        let change = patch(
            "src/lib.rs",
            &["let _ = std::env::var(\"SERVICE_TOKEN\").unwrap();"],
        );
        let mut findings = analyze_rust_env_requirements(std::slice::from_ref(&change));
        drop_env_requirements_required_at_base(&mut findings, &[change], &required);
        assert_eq!(env_vars(&findings), ["SERVICE_TOKEN"]);
    }

    #[test]
    fn rust_comment_and_literal_examples_cannot_hide_a_new_code_requirement() {
        let target =
            hunk_lines("fn live() {\n    std::env::var(\"APP_TOKEN\").expect(\"required\");\n}\n");
        for (name, base) in [
            (
                "block comment",
                "/*\nstd::env::var(\"APP_TOKEN\").unwrap();\n*/\npub fn config() {}\n",
            ),
            (
                "nested block comments",
                "/* outer\n/* inner */\nstd::env::var(\"APP_TOKEN\").unwrap();\n*/\n",
            ),
            (
                "inline block comment",
                "fn config() { /* std::env::var(\"APP_TOKEN\").unwrap(); */ }\n",
            ),
            (
                "comment separating a later binding",
                "fn config() {\n    let value = std::env::var(\"APP_TOKEN\");\n    let/* shadow */value = Some(1u8);\n    value.unwrap();\n}\n",
            ),
            (
                "multiline ordinary string",
                "const EXAMPLE: &str = \"\nstd::env::var(\\\"APP_TOKEN\\\").unwrap();\n\";\n",
            ),
            (
                "multiline raw string",
                r##"const EXAMPLE: &str = r#"
std::env::var("APP_TOKEN").unwrap();
"#;
"##,
            ),
            (
                "raw string with an interior quote",
                r##"const EXAMPLE: &str = r#"" std::env::var("APP_TOKEN").unwrap();"#;
"##,
            ),
        ] {
            let required = env_requirements_required_at_base([("src/config.rs", base)]);
            assert!(!required.code.contains("APP_TOKEN"), "{name}: {required:?}");
            assert!(
                !required.code_or_marker.contains("APP_TOKEN"),
                "{name}: {required:?}"
            );
            assert!(
                env_vars(&analyze_rust_env_requirements(&[hunk_lines(base)])).is_empty(),
                "example text in an added hunk: {name}"
            );
            let mut findings = analyze_rust_env_requirements(std::slice::from_ref(&target));
            drop_env_requirements_required_at_base(
                &mut findings,
                std::slice::from_ref(&target),
                &required,
            );
            assert_eq!(env_vars(&findings), ["APP_TOKEN"], "{name}");
        }
    }

    #[test]
    fn rust_lexical_context_preserves_markers_and_real_reads() {
        let base = r##"/*
REQUIRED_ENV DOC_TOKEN
std::env::var("DOC_TOKEN").unwrap();
*/ fn live() { std::env::var("REAL_TOKEN").unwrap(); }
const EXAMPLE: &str = r#"
std::env::var("FAKE_TOKEN").unwrap();
"#; fn other() { std::env::var("ANOTHER_TOKEN").unwrap(); }
fn raw_name() { std::env::var(r"RAW_TOKEN").unwrap(); }
"##;
        let mut findings = analyze_rust_env_requirements(&[hunk_lines(base)]);
        let required = env_requirements_required_at_base([("src/config.rs", base)]);
        let mut code: Vec<_> = required.code.iter().cloned().collect();
        code.sort();
        assert_eq!(code, ["ANOTHER_TOKEN", "RAW_TOKEN", "REAL_TOKEN"]);
        let mut vars = env_vars(&findings);
        vars.sort();
        assert_eq!(
            vars,
            ["ANOTHER_TOKEN", "DOC_TOKEN", "RAW_TOKEN", "REAL_TOKEN"]
        );
        assert!(required.code_or_marker.contains("DOC_TOKEN"));
        let target = hunk_lines(
            "fn live() {\n    std::env::var(\"DOC_TOKEN\").expect(\"required\");\n    std::env::var(\"REAL_TOKEN\").unwrap();\n}\n",
        );
        findings = analyze_rust_env_requirements(std::slice::from_ref(&target));
        drop_env_requirements_required_at_base(&mut findings, &[target], &required);
        assert_eq!(env_vars(&findings), ["DOC_TOKEN"]);
        let marker = hunk_lines("// REQUIRED_ENV DOC_TOKEN\n");
        findings = analyze_rust_env_requirements(std::slice::from_ref(&marker));
        drop_env_requirements_required_at_base(&mut findings, &[marker], &required);
        assert!(
            findings.is_empty(),
            "the existing textual marker still suppresses a marker"
        );
    }

    #[test]
    fn parameterized_test_attributes_cannot_hide_a_new_production_requirement() {
        for attribute in [
            "#[tokio::test]",
            "#[tokio::test(flavor = \"current_thread\")]",
            "#[tokio::test(\n    flavor = \"multi_thread\",\n    worker_threads = 2,\n)]",
            "#[ignore] #[tokio :: test(flavor = \"current_thread\")]",
        ] {
            let base = format!(
                "{attribute}\nasync fn example() {{\n    std::env::var(\"SERVICE_TOKEN\").unwrap();\n    // REQUIRED_ENV TEST_TOKEN\n}}\nfn live() {{ std::env::var(\"LIVE_TOKEN\").unwrap(); }}\n"
            );
            let required = env_requirements_required_at_base([("src/config.rs", base.as_str())]);
            assert!(required.code.contains("LIVE_TOKEN"), "{attribute}");
            assert!(!required.code.contains("SERVICE_TOKEN"), "{attribute}");
            assert!(
                !required.code_or_marker.contains("TEST_TOKEN"),
                "{attribute}"
            );
            let target =
                hunk_lines("fn new_live() { std::env::var(\"SERVICE_TOKEN\").unwrap(); }\n");
            let mut findings = analyze_rust_env_requirements(std::slice::from_ref(&target));
            drop_env_requirements_required_at_base(&mut findings, &[target], &required);
            assert_eq!(env_vars(&findings), ["SERVICE_TOKEN"], "{attribute}");

            let patches = [hunk_lines(&base)];
            let production = production_env_patches(&patches, |_| Some(base.clone()));
            assert_eq!(
                env_vars(&analyze_rust_env_requirements(&production)),
                ["LIVE_TOKEN"],
                "{attribute}"
            );
        }
    }

    #[test]
    fn only_a_compound_cfg_that_requires_test_excludes_environment_evidence() {
        for (attribute, test_only) in [
            ("#[cfg(test)]", true),
            ("#[cfg(all(test, unix))]", true),
            ("#[cfg(all(unix, all(test, feature = \"x\")))]", true),
            ("#[cfg(any(all(test, unix), all(test, windows)))]", true),
            ("#[cfg(any(test, unix))]", false),
            ("#[cfg(all(unix, any(test, feature = \"bench\")))]", false),
            ("#[cfg(not(test))]", false),
            ("#[cfg(all(unix, feature = \"all(test, windows)\"))]", false),
        ] {
            let base = format!(
                "{attribute}\nfn fixture() {{\n    std::env::var(\"APP_TOKEN\").unwrap();\n    // REQUIRED_ENV FIXTURE_TOKEN\n}}\nfn live() {{ std::env::var(\"LIVE_TOKEN\").unwrap(); }}\n"
            );
            let required = env_requirements_required_at_base([("src/config.rs", base.as_str())]);
            assert!(required.code.contains("LIVE_TOKEN"), "{attribute}");
            assert_eq!(
                required.code.contains("APP_TOKEN"),
                !test_only,
                "{attribute}"
            );
            assert_eq!(
                required.code_or_marker.contains("FIXTURE_TOKEN"),
                !test_only,
                "{attribute}"
            );

            let target = hunk_lines("fn new_live() { std::env::var(\"APP_TOKEN\").unwrap(); }\n");
            let mut findings = analyze_rust_env_requirements(std::slice::from_ref(&target));
            drop_env_requirements_required_at_base(&mut findings, &[target], &required);
            let expected = if test_only {
                vec!["APP_TOKEN"]
            } else {
                Vec::new()
            };
            assert_eq!(env_vars(&findings), expected, "{attribute}");

            let patches = [hunk_lines(&base)];
            let production = production_env_patches(&patches, |_| Some(base.clone()));
            let mut vars = env_vars(&analyze_rust_env_requirements(&production));
            vars.sort();
            let expected = if test_only {
                vec!["LIVE_TOKEN"]
            } else {
                vec!["APP_TOKEN", "FIXTURE_TOKEN", "LIVE_TOKEN"]
            };
            assert_eq!(vars, expected, "{attribute}");
        }
    }

    #[test]
    fn a_cfg_test_only_structure_or_field_cannot_hide_a_later_production_requirement() {
        for attribute in ["#[cfg(test)]", "#[cfg(all(test, unix))]"] {
            for prefix in [
                format!("{attribute}\nstruct Fixture;\n"),
                format!("{attribute}\nstruct Fixture(u8, bool);\n"),
                format!(
                    "struct Config {{\n    {attribute}\n    fixture: bool,\n    live: bool,\n}}\n"
                ),
                format!("struct Config(\n    {attribute}\n    bool,\n    bool,\n);\n"),
                format!("enum Config {{\n    {attribute}\n    Fixture,\n    Live,\n}}\n"),
            ] {
                let target = format!(
                    "{prefix}fn live() {{\n    std::env::var(\"APP_TOKEN\").unwrap();\n}}\n"
                );
                let patches = [hunk_lines(&target)];
                let production = production_env_patches(&patches, |_| Some(target.clone()));
                assert_eq!(
                    env_vars(&analyze_rust_env_requirements(&production)),
                    ["APP_TOKEN"],
                    "{target}"
                );
                let baseline =
                    env_requirements_required_at_base([("src/config.rs", target.as_str())]);
                assert!(baseline.code.contains("APP_TOKEN"), "{target}");
            }
        }
    }

    #[test]
    fn production_filter_removes_test_literal_delimiters_with_the_test_body() {
        let target = r##"#[test]
fn example() {
    let _snippet = r#"std::env::var("TEST_TOKEN").unwrap();
    example text
    "#;
}
fn live() { std::env::var("LIVE_TOKEN").unwrap(); }
"##;
        let patches = [hunk_lines(target)];
        let production = production_env_patches(&patches, |_| Some(target.to_owned()));
        assert_eq!(
            env_vars(&analyze_rust_env_requirements(&production)),
            ["LIVE_TOKEN"]
        );
        assert!(!production[0].contains("example text"));
    }

    #[test]
    fn production_projection_keeps_a_real_read_after_a_raw_string_opened_before_the_hunk() {
        let target = r##"const EXAMPLE: &str = r#"
documentation example
"#;
fn live() { std::env::var("APP_TOKEN").unwrap(); }
"##;
        let change = "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -2,2 +2,3 @@\n documentation example\n \"#;\n+fn live() { std::env::var(\"APP_TOKEN\").unwrap(); }\n";
        let patches = [change.to_owned()];
        let production = production_env_patches(&patches, |_| Some(target.to_owned()));
        let findings = analyze_rust_env_requirements(&production);
        assert_eq!(env_vars(&findings), ["APP_TOKEN"]);
        assert_eq!(
            findings[0].line,
            "fn live() { std::env::var(\"APP_TOKEN\").unwrap(); }"
        );
        assert_eq!(patches[0], change);
    }

    #[test]
    fn production_projection_distinguishes_examples_and_markers_outside_hunk_context() {
        let target = r##"const EXAMPLE: &str = r#"
raw documentation
std::env::var("FAKE_TOKEN").unwrap();
REQUIRED_ENV DOC_TOKEN
"#;
/*
comment documentation
std::env::var("OTHER_FAKE").unwrap();
REQUIRED_ENV COMMENT_TOKEN
*/
fn live() { std::env::var("DOC_TOKEN").unwrap(); }
"##;
        let change = "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -2,1 +2,3 @@\n raw documentation\n+std::env::var(\"FAKE_TOKEN\").unwrap();\n+REQUIRED_ENV DOC_TOKEN\n@@ -7,1 +7,3 @@\n comment documentation\n+std::env::var(\"OTHER_FAKE\").unwrap();\n+REQUIRED_ENV COMMENT_TOKEN\n@@ -10,1 +10,2 @@\n */\n+fn live() { std::env::var(\"DOC_TOKEN\").unwrap(); }\n";
        let patches = [change.to_owned()];
        let mut reads = 0;
        let production = production_env_patches(&patches, |_| {
            reads += 1;
            Some(target.to_owned())
        });
        assert_eq!(reads, 1, "one full source read for all three hunks");
        let mut findings = analyze_rust_env_requirements(&production);
        let mut vars = env_vars(&findings);
        vars.sort();
        assert_eq!(vars, ["COMMENT_TOKEN", "DOC_TOKEN"]);

        let baseline = env_requirements_required_at_base([(
            "src/lib.rs",
            "// REQUIRED_ENV DOC_TOKEN COMMENT_TOKEN\n",
        )]);
        drop_env_requirements_required_at_base(&mut findings, &production, &baseline);
        assert_eq!(
            env_vars(&findings),
            ["DOC_TOKEN"],
            "only DOC_TOKEN has a new code read"
        );
    }

    #[test]
    fn production_projection_keeps_code_and_markers_after_a_literal_closes_on_the_added_line() {
        let target = r##"const EXAMPLE: &str = r#"
documentation example
"#; fn live() { std::env::var("APP_TOKEN").unwrap(); } // REQUIRED_ENV DOC_TOKEN
"##;
        let change = "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -3,0 +3,1 @@\n+\"#; fn live() { std::env::var(\"APP_TOKEN\").unwrap(); } // REQUIRED_ENV DOC_TOKEN\n";
        let patches = [change.to_owned()];
        let production = production_env_patches(&patches, |_| Some(target.to_owned()));
        let mut vars = env_vars(&analyze_rust_env_requirements(&production));
        vars.sort();
        assert_eq!(vars, ["APP_TOKEN", "DOC_TOKEN"]);
    }

    #[test]
    fn production_projection_does_not_guess_at_missing_or_mismatched_target_source() {
        let patches = [hunk_lines(
            "fn live() { std::env::var(\"APP_TOKEN\").unwrap(); }\n",
        )];
        for source in [None, Some("/* different target source */\n".to_owned())] {
            let production = production_env_patches(&patches, |_| source.clone());
            assert!(matches!(production, Cow::Borrowed(_)));
            assert_eq!(
                env_vars(&analyze_rust_env_requirements(&production)),
                ["APP_TOKEN"]
            );
        }
    }

    #[test]
    fn a_variable_the_base_already_required_is_not_new() {
        // The base logs the variable beside a `.env` marker; the change only
        // rewrites that log line. The hunk analyzer alone flags it.
        let base = "pub fn load() -> bool {\n    if let Err(e) = apply(\"APP_DEV_KEY\") {\n        warn!(error = %e, \"Failed to load APP_DEV_KEY (.env b64)\");\n        return false;\n    }\n    true\n}\n";
        let target = patch(
            "src/env.rs",
            &["        warn!(error = ?e, \"Failed to load APP_DEV_KEY (.env b64)\");"],
        );
        let mut findings = analyze_rust_env_requirements(std::slice::from_ref(&target));
        assert_eq!(
            env_vars(&findings),
            vec!["APP_DEV_KEY"],
            "the hunk alone reads as new"
        );

        let at_base = env_requirements_required_at_base([("src/env.rs", base)]);
        assert!(
            at_base.code_or_marker.contains("APP_DEV_KEY"),
            "{at_base:?}"
        );
        assert!(
            !at_base.code.contains("APP_DEV_KEY"),
            "a marker is not a code read"
        );
        drop_env_requirements_required_at_base(&mut findings, &[target], &at_base);
        assert!(env_vars(&findings).is_empty());
    }

    #[test]
    fn a_variable_new_to_the_base_or_newly_required_stays_reported() {
        let target = patch(
            "src/env.rs",
            &[
                "    let token = std::env::var(\"NEW_TOKEN\").expect(\"NEW_TOKEN must be set\");",
                "    let other = std::env::var(\"OPT_TO_REQ\").expect(\"now required\");",
            ],
        );
        let mut findings = analyze_rust_env_requirements(std::slice::from_ref(&target));
        // The base read OPT_TO_REQ only optionally, and never NEW_TOKEN.
        let base = "pub fn f() {\n    let other = std::env::var(\"OPT_TO_REQ\").ok();\n}\n";
        let at_base = env_requirements_required_at_base([("src/env.rs", base)]);
        assert!(
            at_base.code_or_marker.is_empty(),
            "an optional read is not a requirement: {at_base:?}"
        );
        drop_env_requirements_required_at_base(&mut findings, &[target], &at_base);
        let mut vars = env_vars(&findings);
        vars.sort();
        assert_eq!(vars, vec!["NEW_TOKEN", "OPT_TO_REQ"]);
    }

    #[test]
    fn a_base_marker_never_hides_a_new_requirement_in_code() {
        let target = patch(
            "src/db.rs",
            &[
                "    let url = std::env::var(\"DATABASE_URL\").expect(\"DATABASE_URL must be set\");",
            ],
        );
        // An optional read whose fallback logs beside `.env`, and a comment.
        for base in [
            "pub fn url() -> String {\n    std::env::var(\"DATABASE_URL\").unwrap_or_else(|_| {\n        warn!(\"DATABASE_URL not set in .env, falling back\");\n        String::from(\"sqlite::memory:\")\n    })\n}\n",
            "// put DATABASE_URL in .env\npub fn url() -> String {\n    String::new()\n}\n",
        ] {
            let mut findings = analyze_rust_env_requirements(std::slice::from_ref(&target));
            assert_eq!(env_vars(&findings), vec!["DATABASE_URL"]);
            let at_base = env_requirements_required_at_base([("src/db.rs", base)]);
            assert!(at_base.code_or_marker.contains("DATABASE_URL"), "{base}");
            drop_env_requirements_required_at_base(
                &mut findings,
                std::slice::from_ref(&target),
                &at_base,
            );
            assert_eq!(
                env_vars(&findings),
                vec!["DATABASE_URL"],
                "a marker at the base is not a code read: {base}"
            );
        }
    }

    #[test]
    fn a_requirement_read_in_code_at_the_base_is_not_new() {
        let target = patch(
            "src/db.rs",
            &["    let url = std::env::var(\"DATABASE_URL\").expect(\"must be set\"); // moved"],
        );
        let mut findings = analyze_rust_env_requirements(std::slice::from_ref(&target));
        let base = "pub fn url() -> String {\n    std::env::var(\"DATABASE_URL\").expect(\"must be set\")\n}\n";
        let at_base = env_requirements_required_at_base([("src/db.rs", base)]);
        assert!(at_base.code.contains("DATABASE_URL"));
        drop_env_requirements_required_at_base(&mut findings, &[target], &at_base);
        assert!(env_vars(&findings).is_empty());
    }

    /// A local `Result` counts as unwrapped only through its own binding: an
    /// unwrap of a same-named variable in another function, after a rebind, or
    /// after the result was consumed by a fallback is not the read's.
    #[test]
    fn a_base_unwrap_of_another_binding_does_not_hide_a_new_requirement() {
        let target = patch(
            "src/config.rs",
            &["    let value = std::env::var(\"APP_TOKEN\").expect(\"APP_TOKEN must be set\");"],
        );
        for base in [
            // The unwrap belongs to the next function's parameter.
            "pub fn optional() -> String {\n    let value = std::env::var(\"APP_TOKEN\");\n    value.unwrap_or_default()\n}\npub fn unrelated(value: Option<u8>) -> u8 {\n    value.unwrap()\n}\n",
            // Rebound before the unwrap.
            "pub fn optional() -> u8 {\n    let value = std::env::var(\"APP_TOKEN\");\n    let value = Some(value.is_ok() as u8);\n    value.unwrap()\n}\n",
            // Consumed by a fallback; the later unwrap is of a new binding.
            "pub fn optional() -> usize {\n    let mut value = std::env::var(\"APP_TOKEN\");\n    let text = value.unwrap_or_default();\n    value = Ok(text);\n    value.unwrap().len()\n}\n",
            // Moved into a call that decides what to do with it.
            "pub fn optional() -> String {\n    let value = std::env::var(\"APP_TOKEN\");\n    let text = fallback(value);\n    let value = Some(text);\n    value.unwrap()\n}\n",
        ] {
            let at_base = env_requirements_required_at_base([("src/config.rs", base)]);
            assert!(
                !at_base.code.contains("APP_TOKEN"),
                "the base never required APP_TOKEN: {base}\n{at_base:?}"
            );
            let mut findings = analyze_rust_env_requirements(std::slice::from_ref(&target));
            drop_env_requirements_required_at_base(
                &mut findings,
                std::slice::from_ref(&target),
                &at_base,
            );
            assert_eq!(env_vars(&findings), vec!["APP_TOKEN"], "{base}");
        }

        // The same reads in a changed hunk are no requirement either.
        let optional_hunk = patch(
            "src/config.rs",
            &[
                "pub fn optional() -> String {",
                "    let value = std::env::var(\"APP_TOKEN\");",
                "    value.unwrap_or_default()",
                "}",
                "pub fn unrelated(value: Option<u8>) -> u8 {",
                "    value.unwrap()",
                "}",
            ],
        );
        assert!(
            env_vars(&analyze_rust_env_requirements(&[optional_hunk])).is_empty(),
            "an optional read stays optional"
        );

        // Its own binding unwrapped, after a check and a borrow: required.
        let required = "pub fn token() -> String {\n    let value = std::env::var(\"APP_TOKEN\");\n    if value.is_err() {\n        log(&value);\n    }\n    value.expect(\"APP_TOKEN must be set\")\n}\n";
        let at_base = env_requirements_required_at_base([("src/config.rs", required)]);
        assert!(at_base.code.contains("APP_TOKEN"), "{at_base:?}");
    }

    fn hunk_lines(body: &str) -> String {
        patch("src/config.rs", &body.lines().collect::<Vec<_>>())
    }

    #[test]
    fn a_member_or_shadowed_result_cannot_suppress_a_new_env_requirement() {
        let target = hunk_lines(
            "fn token() -> String {\n    std::env::var(\"APP_TOKEN\").expect(\"token needed\")\n}\n",
        );
        for (name, body) in [
            (
                "member access",
                "fn optional(cfg: Config) -> String {\n    let value = std::env::var(\"APP_TOKEN\");\n    let _ = cfg.value.unwrap();\n    value.unwrap_or_default()\n}\n",
            ),
            (
                "qualified associated constant",
                "fn optional() -> String {\n    let value = std::env::var(\"APP_TOKEN\");\n    let _ = Config::value.unwrap();\n    value.unwrap_or_default()\n}\n",
            ),
            (
                "closure parameter",
                "fn optional() -> String {\n    let value = std::env::var(\"APP_TOKEN\");\n    let _ = Some(Some(1u8)).map(|value| value.unwrap());\n    value.unwrap_or_default()\n}\n",
            ),
            (
                "typed closure parameter with a block body",
                "fn optional() -> String {\n    let value = std::env::var(\"APP_TOKEN\");\n    let _ = |value: Option<u8>| {\n        value.unwrap()\n    };\n    value.unwrap_or_default()\n}\n",
            ),
            (
                "shadowed block",
                "fn optional() -> String {\n    let value = std::env::var(\"APP_TOKEN\");\n    { let value = Some(1u8); value.unwrap(); }\n    value.unwrap_or_default()\n}\n",
            ),
            (
                "local reassignment in a nested block",
                "fn optional() -> String {\n    let mut value = std::env::var(\"APP_TOKEN\");\n    { value = Ok(String::new()); }\n    value.unwrap()\n}\n",
            ),
            (
                "scope closes on the declaration line",
                "fn optional() {\n    let value = std::env::var(\"APP_TOKEN\"); }\nfn other(value: Option<u8>) {\n    value.unwrap();\n}\n",
            ),
        ] {
            let at_base = env_requirements_required_at_base([("src/config.rs", body)]);
            assert!(!at_base.code.contains("APP_TOKEN"), "{name}: {at_base:?}");
            assert!(
                env_vars(&analyze_rust_env_requirements(&[hunk_lines(body)])).is_empty(),
                "{name}"
            );
            let mut findings = analyze_rust_env_requirements(std::slice::from_ref(&target));
            drop_env_requirements_required_at_base(
                &mut findings,
                std::slice::from_ref(&target),
                &at_base,
            );
            assert_eq!(env_vars(&findings), vec!["APP_TOKEN"], "{name}");
        }
    }

    #[test]
    fn an_outer_env_result_can_still_be_unwrapped_after_an_inner_binding() {
        let target = hunk_lines(
            "fn token() -> String {\n    std::env::var(\"APP_TOKEN\").expect(\"token needed\")\n}\n",
        );
        for (name, body) in [
            (
                "member fallback",
                "fn required(cfg: Config) -> String {\n    let value = std::env::var(\"APP_TOKEN\");\n    let _ = cfg.value.unwrap_or_default();\n    value.expect(\"token needed\")\n}\n",
            ),
            (
                "closure fallback",
                "fn required() -> String {\n    let value = std::env::var(\"APP_TOKEN\");\n    let _ = Some(Some(1u8)).map(|value| value.unwrap_or_default());\n    value.expect(\"token needed\")\n}\n",
            ),
            (
                "shadowed block",
                "fn required() -> String {\n    let value = std::env::var(\"APP_TOKEN\");\n    { let value = Some(1u8); value.unwrap(); }\n    value.expect(\"token needed\")\n}\n",
            ),
            (
                "outer use in the shadow initializer",
                "fn required() -> String {\n    let value = std::env::var(\"APP_TOKEN\");\n    let value = { log(); value.expect(\"token needed\") };\n    value\n}\n",
            ),
            (
                "use on the declaration line",
                "fn required() -> String {\n    let value = std::env::var(\"APP_TOKEN\"); value.expect(\"token needed\")\n}\n",
            ),
        ] {
            assert_eq!(
                env_vars(&analyze_rust_env_requirements(&[hunk_lines(body)])),
                vec!["APP_TOKEN"],
                "{name}"
            );
            let at_base = env_requirements_required_at_base([("src/config.rs", body)]);
            assert!(at_base.code.contains("APP_TOKEN"), "{name}: {at_base:?}");
            let mut findings = analyze_rust_env_requirements(std::slice::from_ref(&target));
            drop_env_requirements_required_at_base(
                &mut findings,
                std::slice::from_ref(&target),
                &at_base,
            );
            assert!(findings.is_empty(), "{name}");
        }
    }

    /// Ordinary ways to read a required variable through a local `Result`,
    /// each with a construct a hand-made lexer gets wrong: shadowing, a
    /// non-ASCII char or comment, a brace or quote in a char literal, a `ref`
    /// pattern, a brace in a multi-line string.
    #[test]
    fn a_local_result_unwrapped_through_ordinary_code_is_required() {
        for (name, body) in [
            (
                "shadowed by its own expect",
                "pub fn token() -> String {\n    let token = std::env::var(\"API_TOKEN\");\n    let token = token.expect(\"API_TOKEN must be set\");\n    token\n}\n",
            ),
            (
                "shadowed by its own unwrap, mutable",
                "pub fn token() -> String {\n    let value = std::env::var(\"API_TOKEN\");\n    let mut value = value.unwrap();\n    value.push('x');\n    value\n}\n",
            ),
            (
                "plain unwrap",
                "pub fn token() -> String {\n    let value = std::env::var(\"API_TOKEN\");\n    let t = value.unwrap();\n    t\n}\n",
            ),
            (
                "non-ASCII char literal",
                "pub fn token() -> String {\n    let value = std::env::var(\"API_TOKEN\");\n    let sep = '\u{2192}';\n    format!(\"{sep}{}\", value.unwrap())\n}\n",
            ),
            (
                "non-ASCII block comment",
                "pub fn token() -> String {\n    let value = std::env::var(\"API_TOKEN\");\n    /* za\u{17c}\u{f3}\u{142}\u{107} */\n    value.unwrap()\n}\n",
            ),
            (
                "closing brace in a char literal",
                "pub fn token(c: char) -> String {\n    let value = std::env::var(\"API_TOKEN\");\n    if c == '}' {\n        return String::new();\n    }\n    value.expect(\"API_TOKEN must be set\")\n}\n",
            ),
            (
                "quote in a char literal",
                "pub fn token(c: char) -> String {\n    let value = std::env::var(\"API_TOKEN\");\n    if c == '\"' {\n        log();\n    }\n    value.expect(\"API_TOKEN must be set\")\n}\n",
            ),
            (
                "ref pattern before the unwrap",
                "pub fn token() -> String {\n    let value = std::env::var(\"API_TOKEN\");\n    if let Err(ref e) = value {\n        eprintln!(\"missing: {e}\");\n    }\n    value.unwrap()\n}\n",
            ),
            (
                "rebinding split after the equals sign",
                "pub fn token() -> String {\n    let token = std::env::var(\"API_TOKEN\");\n    let token =\n        token.expect(\"API_TOKEN must be set before the service can start\");\n    token\n}\n",
            ),
            (
                "rebinding split before the method",
                "pub fn token() -> String {\n    let token = std::env::var(\"API_TOKEN\");\n    let token = token\n        .expect(\"API_TOKEN must be set before the service can start\");\n    token\n}\n",
            ),
            (
                "tail expression split before the method",
                "pub fn token() -> String {\n    let value = std::env::var(\"API_TOKEN\");\n    value\n        .expect(\"API_TOKEN must be set before the service can start\")\n}\n",
            ),
            (
                "brace in a multi-line string",
                "pub fn token() -> String {\n    let value = std::env::var(\"API_TOKEN\");\n    let body = \"{\n}\";\n    value.expect(\"API_TOKEN must be set\") + body\n}\n",
            ),
        ] {
            let findings = analyze_rust_env_requirements(&[hunk_lines(body)]);
            assert_eq!(env_vars(&findings), vec!["API_TOKEN"], "{name}");
        }
    }

    #[test]
    fn a_base_that_required_the_variable_through_a_local_still_suppresses() {
        let target = hunk_lines(
            "pub fn token() -> String {\n    std::env::var(\"API_TOKEN\").expect(\"API_TOKEN must be set\")\n}\n",
        );
        for (name, base, expected) in [
            (
                "shadowed base",
                "pub fn token() -> String {\n    let token = std::env::var(\"API_TOKEN\");\n    let token = token.expect(\"API_TOKEN must be set\");\n    token\n}\n",
                Vec::<&str>::new(),
            ),
            (
                "non-ASCII base",
                "pub fn token() -> String {\n    let value = std::env::var(\"API_TOKEN\");\n    // ok\n    let arrow = '\u{2192}';\n    value.unwrap()\n}\n",
                Vec::new(),
            ),
            (
                "rebinding split after the equals sign",
                "pub fn token() -> String {\n    let token = std::env::var(\"API_TOKEN\");\n    let token =\n        token.expect(\"API_TOKEN must be set before the service can start\");\n    token\n}\n",
                Vec::new(),
            ),
            (
                "checked by reference, then expected",
                "pub fn token() -> String {\n    let value = std::env::var(\"API_TOKEN\");\n    if value.is_err() {\n        log(&value);\n    }\n    value.expect(\"x\")\n}\n",
                Vec::new(),
            ),
            (
                "optional, beside another function's unwrap",
                "pub fn optional() -> String {\n    let value = std::env::var(\"API_TOKEN\");\n    value.unwrap_or_default()\n}\npub fn unrelated(value: Option<u8>) -> u8 {\n    value.unwrap()\n}\n",
                vec!["API_TOKEN"],
            ),
        ] {
            let at_base = env_requirements_required_at_base([("src/config.rs", base)]);
            let mut findings = analyze_rust_env_requirements(std::slice::from_ref(&target));
            drop_env_requirements_required_at_base(
                &mut findings,
                std::slice::from_ref(&target),
                &at_base,
            );
            assert_eq!(env_vars(&findings), expected, "{name}");
        }
    }

    /// Every char-boundary prefix of non-ASCII Rust, as a hunk and as a base
    /// file: no scan may panic, whatever it cuts through.
    #[test]
    fn env_scans_survive_every_prefix_of_non_ascii_source() {
        let sample = "pub fn token(c: char) -> String {\n    let value = std::env::var(\"API_TOKEN\");\n    let sep = '\u{2192}'; /* za\u{17c}\u{f3}\u{142}\u{107} \" { */\n    let s = r#\"\u{142}\u{f3}d\u{17a} }\"#;\n    if c == '}' { log(&value); }\n    value.expect(\"brak \u{17c}etonu\")\n}\n";
        for (end, _) in sample.char_indices().chain([(sample.len(), ' ')]) {
            let prefix = &sample[..end];
            let _ = analyze_rust_env_requirements(&[hunk_lines(prefix)]);
            let _ = env_requirements_required_at_base([("src/config.rs", prefix)]);
        }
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

    #[test]
    fn python_unchanged_context_is_not_reported_as_new_env_requirement() {
        let p_ctx = "diff --git a/src/app.py b/src/app.py\n\
--- a/src/app.py\n\
+++ b/src/app.py\n\
@@ -1,2 +1,3 @@\n\
 secret = os.environ[\"EXISTING_VAR\"]\n\
+print(\"ok\")\n"
            .to_string();
        assert_zero_env_and_no_escalation(
            &analyze_non_js_non_rust_env_requirements(&[p_ctx]),
            "python unchanged context line above added print",
        );

        let p_multiline_ctx = "diff --git a/src/app.py b/src/app.py\n\
--- a/src/app.py\n\
+++ b/src/app.py\n\
@@ -1,3 +1,4 @@\n\
 cfg = {\n\
     \"k\": os.environ[\"EXISTING_DICT\"],\n\
+    \"b\": 1,\n\
 }\n"
        .to_string();
        assert_zero_env_and_no_escalation(
            &analyze_non_js_non_rust_env_requirements(&[p_multiline_ctx]),
            "python unchanged env inside multiline dict context",
        );

        let p_multiline_added = "diff --git a/src/app.py b/src/app.py\n\
--- a/src/app.py\n\
+++ b/src/app.py\n\
@@ -1,3 +1,4 @@\n\
 val = (\n\
     \"prefix\"\n\
+    + os.environ[\"ADDED_MULTILINE\"]\n\
 )\n"
        .to_string();
        assert_eq!(
            env_vars(&analyze_non_js_non_rust_env_requirements(&[
                p_multiline_added
            ])),
            vec!["ADDED_MULTILINE".to_string()]
        );
    }

    #[test]
    fn non_returning_if_does_not_suppress_subsequent_required_env_in_rust_and_jsts() {
        let p_ts_log = patch(
            "src/db.ts",
            &[
                "if (!process.env.DATABASE_URL) {",
                "  console.warn(\"missing\");",
                "}",
                "connect(process.env.DATABASE_URL);",
            ],
        );
        assert_eq!(
            env_vars(&analyze_js_ts_breaking_changes(&[p_ts_log])),
            vec!["DATABASE_URL".to_string()]
        );

        let p_ts_alias_log = patch(
            "src/db.ts",
            &[
                "const db = process.env.DATABASE_URL_ALIAS;",
                "if (!db) { console.warn(\"missing\"); }",
                "connect(db);",
            ],
        );
        assert_eq!(
            env_vars(&analyze_js_ts_breaking_changes(&[p_ts_alias_log])),
            vec!["DATABASE_URL_ALIAS".to_string()]
        );

        let p_rs_log = patch(
            "src/db.rs",
            &[
                r#"if std::env::var("API_KEY").is_err() {"#,
                r#"    warn!("missing");"#,
                "}",
                r#"let k = std::env::var("API_KEY").expect("req");"#,
            ],
        );
        assert_eq!(
            env_vars(&analyze_rust_env_requirements(&[p_rs_log])),
            vec!["API_KEY".to_string()]
        );

        // Returning guards remain optional.
        let p_ts_ret = patch(
            "src/db.ts",
            &[
                "if (!process.env.OPT_URL) { return; }",
                "connect(process.env.OPT_URL);",
            ],
        );
        assert_zero_env_and_no_escalation(
            &analyze_js_ts_breaking_changes(&[p_ts_ret]),
            "ts early return guard",
        );

        let p_rs_ret = patch(
            "src/db.rs",
            &[
                r#"if std::env::var("OPT_KEY").is_err() {"#,
                "    return Ok(());",
                "}",
                r#"let k = std::env::var("OPT_KEY").expect("checked");"#,
            ],
        );
        assert_zero_env_and_no_escalation(
            &analyze_rust_env_requirements(&[p_rs_ret]),
            "rust early return guard",
        );
    }

    #[test]
    fn rust_match_and_if_let_required_vs_optional_env() {
        let p_req = patch(
            "src/cfg.rs",
            &[
                r#"let x = match mode { A => std::env::var("REQ_ARM").expect("req"), _ => String::new() };"#,
                r#"let a = match std::env::var("REQ_RET_ERR") { Ok(v) => v, Err(e) => return Err(e.into()) };"#,
                r#"let b = match std::env::var("REQ_BAIL") {"#,
                r#"    Ok(v) => v,"#,
                r#"    Err(_) => {"#,
                r#"        bail!("missing REQ_BAIL");"#,
                r#"    }"#,
                r#"};"#,
                r#"let c = match std::env::var("REQ_EXIT") { Ok(v) => v, Err(_) => process::exit(1) };"#,
                r#"if let Err(_) = std::env::var("REQ_IF_LET_ERR_PANIC") { panic!("missing"); }"#,
                r#"if let Err(_) = std::env::var("REQ_IF_LET_ERR_BAIL") { bail!("missing"); }"#,
                r#"if let Ok(v) = std::env::var("REQ_IF_LET_OK_ELSE") {"#,
                r#"    use_it(v);"#,
                r#"} else {"#,
                r#"    return Err(anyhow!("missing"));"#,
                r#"}"#,
            ],
        );
        assert_eq!(
            env_vars(&analyze_rust_env_requirements(&[p_req])),
            vec![
                "REQ_ARM".to_string(),
                "REQ_RET_ERR".to_string(),
                "REQ_BAIL".to_string(),
                "REQ_EXIT".to_string(),
                "REQ_IF_LET_ERR_PANIC".to_string(),
                "REQ_IF_LET_ERR_BAIL".to_string(),
                "REQ_IF_LET_OK_ELSE".to_string(),
            ]
        );

        let p_opt = patch(
            "src/cfg.rs",
            &[
                r#"let a = match std::env::var("OPT_MATCH") {"#,
                r#"    Ok(v) => { if v.is_empty() { return Err("bad"); } v },"#,
                r#"    Err(_) => "default".to_string(),"#,
                r#"};"#,
                r#"if let Ok(v) = std::env::var("OPT_IF_LET_ELSE") {"#,
                r#"    use_it(v);"#,
                r#"} else {"#,
                r#"    use_default();"#,
                r#"}"#,
                r#"if let Err(_) = std::env::var("OPT_IF_LET_ERR_RET") {"#,
                r#"    return Ok(());"#,
                r#"}"#,
                r#"let _ = std::env::var("OPT_IF_LET_ERR_RET").expect("checked");"#,
            ],
        );
        assert_zero_env_and_no_escalation(
            &analyze_rust_env_requirements(&[p_opt]),
            "rust match and if-let optional controls",
        );
    }

    #[test]
    fn jsts_alias_disposition_typeof_length_and_literal_comparison() {
        let p_req = patch(
            "src/auth.ts",
            &[
                "const a = process.env.REQ_TYPEOF;",
                "if (typeof a !== \"string\") {",
                "  throw new Error(\"missing\");",
                "}",
                "const b = process.env.REQ_LEN_ZERO;",
                "if (b.length === 0) throw new Error(\"empty\");",
                "const c = process.env.REQ_NOT_LEN;",
                "if (!c.length) {",
                "  throw new Error(\"empty\");",
                "}",
                "const token = process.env.REQ_LEGACY;",
                "if (token === \"legacy\") {",
                "  migrate(token);",
                "}",
                "connect(token);",
                "const d = process.env.REQ_POS_ELSE;",
                "if (d) {",
                "  use(d);",
                "} else {",
                "  throw new Error(\"missing\");",
                "}",
            ],
        );
        assert_eq!(
            env_vars(&analyze_js_ts_breaking_changes(&[p_req])),
            vec![
                "REQ_TYPEOF".to_string(),
                "REQ_LEN_ZERO".to_string(),
                "REQ_NOT_LEN".to_string(),
                "REQ_LEGACY".to_string(),
                "REQ_POS_ELSE".to_string(),
            ]
        );

        let p_opt = patch(
            "src/auth.ts",
            &[
                "const a = process.env.OPT_TYPEOF;",
                "if (typeof a === \"string\") { use(a); }",
                "const b = process.env.OPT_LEN;",
                "if (b && b.length > 0) { use(b); }",
                "const c = process.env.OPT_TYPEOF_RET;",
                "if (typeof c !== \"string\") return;",
                "use(c);",
            ],
        );
        assert_zero_env_and_no_escalation(
            &analyze_js_ts_breaking_changes(&[p_opt]),
            "ts alias optional typeof/length controls",
        );
    }

    #[test]
    fn bounded_if_and_else_block_window_ignores_unrelated_later_failures() {
        let p_ts = patch(
            "src/ci.ts",
            &[
                "if (!process.env.GITHUB_STEP_SUMMARY) return;",
                "if (!isValid) {",
                "  throw new Error(\"unrelated\");",
                "}",
                "if (!process.env.OPT_BRACED) {",
                "  return;",
                "}",
                "throw new Error(\"also unrelated\");",
            ],
        );
        assert_zero_env_and_no_escalation(
            &analyze_js_ts_breaking_changes(&[p_ts]),
            "ts bounded if body ignores later throw",
        );

        let p_rs = patch(
            "src/ci.rs",
            &[
                r#"if std::env::var("OPT_RS_ERR").is_err() {"#,
                "    return Ok(());",
                "}",
                "if bad {",
                r#"    return Err(anyhow!("unrelated"));"#,
                "}",
                r#"let Ok(v) = std::env::var("OPT_LET_ELSE") else {"#,
                "    return Ok(());",
                "};",
                r#"return Err(anyhow!("unrelated"));"#,
            ],
        );
        assert_zero_env_and_no_escalation(
            &analyze_rust_env_requirements(&[p_rs]),
            "rust bounded block ignores later return Err",
        );
    }

    #[test]
    fn python_try_except_multiple_clauses_raise_and_else_scope() {
        let p_req = patch(
            "src/cfg.py",
            &[
                "try:",
                "    token = os.environ[\"REQ_RERAISE\"]",
                "except KeyError as exc:",
                "    raise RuntimeError(\"missing\") from exc",
                "try:",
                "    num = int(os.environ[\"REQ_SECOND_RAISE\"])",
                "except ValueError:",
                "    num = 0",
                "except KeyError:",
                "    raise",
                "if os.environ.get(\"REQ_IN_ELSE\"):",
                "    use(os.environ[\"REQ_IN_ELSE\"])",
                "else:",
                "    fallback = os.environ[\"REQ_IN_ELSE\"]",
            ],
        );
        assert_eq!(
            env_vars(&analyze_non_js_non_rust_env_requirements(&[p_req])),
            vec![
                "REQ_RERAISE".to_string(),
                "REQ_SECOND_RAISE".to_string(),
                "REQ_IN_ELSE".to_string(),
            ]
        );

        let p_opt = patch(
            "src/cfg.py",
            &[
                "try:",
                "    num = int(os.environ[\"OPT_SECOND_RECOVER\"])",
                "except ValueError:",
                "    raise RuntimeError(\"bad int\")",
                "except KeyError:",
                "    num = 0",
            ],
        );
        assert_zero_env_and_no_escalation(
            &analyze_non_js_non_rust_env_requirements(&[p_opt]),
            "python second except KeyError recovers",
        );
    }

    #[test]
    fn shell_short_circuit_test_requirement_and_oneline_if_scope() {
        let p_req = patch(
            "scripts/deploy.sh",
            &[
                r#"[ -n "${API_KEY:-}" ] || exit 1"#,
                r#"[[ -n "${API_KEY_DBL:-}" ]] || exit 1"#,
                r#"test -n "${API_KEY_TEST:-}" || die "missing""#,
                r#"if [ -n "${LEAK_CHECK:-}" ]; then echo "ok"; fi"#,
                r#": "${LEAK_CHECK:?required}""#,
            ],
        );
        assert_eq!(
            env_vars(&analyze_non_js_non_rust_env_requirements(&[p_req])),
            vec![
                "API_KEY".to_string(),
                "API_KEY_DBL".to_string(),
                "API_KEY_TEST".to_string(),
                "LEAK_CHECK".to_string(),
            ]
        );

        let p_opt = patch(
            "scripts/deploy.sh",
            &[
                r#"grep -z "$PATTERN_VAR" file.txt || exit 1"#,
                r#"[ -n "${OPT_SH:-}" ] || return 0"#,
                r#"if [ -z "${OPT_ONELINE:-}" ]; then return 0; fi"#,
                r#"other_cmd || exit 1"#,
            ],
        );
        assert_zero_env_and_no_escalation(
            &analyze_non_js_non_rust_env_requirements(&[p_opt]),
            "shell grep -z and optional short-circuit controls",
        );
    }

    #[test]
    fn jsts_aliased_destructuring_tracks_local_alias() {
        let p_opt = patch(
            "src/ci.ts",
            &[
                "const { GITHUB_STEP_SUMMARY: summary } = process.env;",
                "if (summary) {",
                "  fs.appendFileSync(summary, line);",
                "}",
            ],
        );
        assert_zero_env_and_no_escalation(
            &analyze_js_ts_breaking_changes(&[p_opt]),
            "ts aliased destructuring optional guard",
        );

        let p_req = patch(
            "src/ci.ts",
            &[
                "const { API_SECRET: secret, DB_URL: dbUrl } = process.env;",
                "if (!secret) {",
                "  throw new Error(\"missing secret\");",
                "}",
                "connect(dbUrl);",
            ],
        );
        assert_eq!(
            env_vars(&analyze_js_ts_breaking_changes(&[p_req])),
            vec!["API_SECRET".to_string(), "DB_URL".to_string()]
        );
    }

    #[test]
    fn unified_diff_triple_plus_inside_hunk_is_not_skipped_as_header() {
        let p = "diff --git a/src/counter.ts b/src/counter.ts\n\
--- a/src/counter.ts\n\
+++ b/src/counter.ts\n\
@@ -1,2 +1,3 @@\n\
 let counter = 0;\n\
+++counter; const v = process.env.TRIPLE_PLUS_REQ;\n"
            .to_string();
        assert_eq!(
            env_vars(&analyze_js_ts_breaking_changes(&[p])),
            vec!["TRIPLE_PLUS_REQ".to_string()]
        );
    }
}
