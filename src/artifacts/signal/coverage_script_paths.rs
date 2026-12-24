//! Script pairing through explicit paths in changed tests.
//!
//! A Python or shell test often drives a script it never imports: it runs a
//! hook (`REPO_ROOT / "hooks" / "notify.sh"`) or loads a hyphenated file by path
//! (`spec_from_file_location(…, Path(__file__).parents[1] / "event-router.py")`).
//! The only sound link is the path the test spells out, so that is all this
//! reads: string literals in code — never in a comment or a docstring — that
//! resolve to the changed script from the test's own directory, one of its
//! ancestors, or the repository root.
//!
//! Strength follows the JS/TS matcher's rule that a resolved link is `Medium`
//! and a name-only hint is `Low`:
//!
//! - a literal path with a directory component (`"hooks/notify.sh"`,
//!   `ROOT / "hooks" / "notify.sh"`, `os.path.join(ROOT, "hooks", "notify.sh")`,
//!   `"$ROOT/hooks/notify.sh"`) that resolves to the source is `Medium`;
//! - a bare file name joined onto a computed base (`base / "event-router.py"`) is
//!   `Medium` only when the same statement loads it as a module by path
//!   (`spec_from_file_location`, `run_path`, `SourceFileLoader`), and `Low`
//!   otherwise — the base is not resolved, so only the name is known.
//!
//! A string that is merely equal to a file name, with no path join at all, is
//! no evidence: tests assert on file names in output all the time.

use super::coverage::CoverageMatchTier;
use crate::git::FileChange;
use std::collections::HashMap;
use std::path::Path;

const SCRIPT_SOURCE_EXTENSIONS: &[&str] = &["py", "sh", "bash", "zsh"];
const PYTHON_TEST_EXTENSIONS: &[&str] = &["py"];
const SHELL_TEST_EXTENSIONS: &[&str] = &["sh", "bash", "zsh", "bats"];
/// Calls that load a Python file as a module from a path.
const PATH_LOADERS: &[&str] = &["spec_from_file_location", "run_path", "SourceFileLoader"];

fn extension(path: &str) -> Option<String> {
    Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
}

fn has_extension(path: &str, allowed: &[&str]) -> bool {
    extension(path).is_some_and(|ext| allowed.contains(&ext.as_str()))
}

/// Whether `source` is a script this matcher may pair.
pub(super) fn is_script_source(source: &str) -> bool {
    has_extension(source, SCRIPT_SOURCE_EXTENSIONS)
}

/// A path a test spells out, with how much of it is literal.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PathLiteral {
    path: String,
    /// The literal has a directory component of its own.
    has_dir: bool,
    /// The statement loads the file as a Python module by path.
    loaded: bool,
}

impl PathLiteral {
    fn tier(&self) -> Option<CoverageMatchTier> {
        if self.has_dir || self.loaded {
            Some(CoverageMatchTier::Medium)
        } else {
            Some(CoverageMatchTier::Low)
        }
    }
}

/// Find a changed test whose explicit path literals resolve to `source`.
/// The strongest link wins; among equals, the first test in diff order.
pub(super) fn find_script_path_test<'a>(
    source: &FileChange,
    test_files: &[&'a FileChange],
    test_contents: &HashMap<String, String>,
) -> Option<(&'a FileChange, CoverageMatchTier)> {
    if !is_script_source(&source.path) {
        return None;
    }
    let mut best: Option<(&'a FileChange, CoverageMatchTier)> = None;
    for test in test_files {
        let Some(content) = test_contents.get(&test.path) else {
            continue;
        };
        let literals = if has_extension(&test.path, PYTHON_TEST_EXTENSIONS) {
            python_path_literals(content)
        } else if has_extension(&test.path, SHELL_TEST_EXTENSIONS) {
            shell_path_literals(content)
        } else {
            continue;
        };
        let tier = literals
            .iter()
            .filter(|literal| resolves_to(&test.path, &literal.path, &source.path))
            .filter_map(PathLiteral::tier)
            .min();
        if let Some(tier) = tier
            && best.is_none_or(|(_, current)| tier < current)
        {
            best = Some((test, tier));
        }
    }
    best
}

/// Whether `literal`, read from `test_path`, names `source_path`: joined onto
/// the test's directory, one of its ancestors, or the repository root.
fn resolves_to(test_path: &str, literal: &str, source_path: &str) -> bool {
    if literal.starts_with('/') || literal.is_empty() {
        return false;
    }
    let mut anchor: Vec<&str> = test_path.split('/').collect();
    anchor.pop();
    loop {
        if normalize(&anchor, literal).as_deref() == Some(source_path) {
            return true;
        }
        if anchor.pop().is_none() {
            return false;
        }
    }
}

fn normalize(anchor: &[&str], literal: &str) -> Option<String> {
    let mut parts: Vec<&str> = anchor.to_vec();
    for part in literal.split('/') {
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

// ── Python ───────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
enum Token {
    /// A single-line string literal's text; `None` for an f-string whose
    /// literal part cannot be isolated.
    Str(Option<String>),
    Ident(String),
    Punct(char),
    Newline,
}

/// Tokenize just enough Python to find string literals in code: comments are
/// dropped, and triple-quoted strings (docstrings, embedded text) are dropped
/// too — a path written there is prose, not something the test runs.
fn python_tokens(source: &str) -> Vec<Token> {
    let chars: Vec<char> = source.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '#' {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if c == '\n' {
            tokens.push(Token::Newline);
            i += 1;
            continue;
        }
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        // String prefix: up to two of r/b/u/f, then a quote.
        let mut prefix_end = i;
        while prefix_end < chars.len()
            && prefix_end - i < 2
            && matches!(
                chars[prefix_end].to_ascii_lowercase(),
                'r' | 'b' | 'u' | 'f'
            )
        {
            prefix_end += 1;
        }
        let starts_string = prefix_end < chars.len()
            && matches!(chars[prefix_end], '"' | '\'')
            && (prefix_end == i || !is_ident_char(chars.get(i.wrapping_sub(1)).copied()));
        if starts_string {
            let prefix: String = chars[i..prefix_end]
                .iter()
                .collect::<String>()
                .to_lowercase();
            let quote = chars[prefix_end];
            let triple = chars.get(prefix_end + 1) == Some(&quote)
                && chars.get(prefix_end + 2) == Some(&quote);
            if triple {
                let mut j = prefix_end + 3;
                while j < chars.len() {
                    if chars[j] == '\\' {
                        j += 2;
                        continue;
                    }
                    if chars[j] == quote
                        && chars.get(j + 1) == Some(&quote)
                        && chars.get(j + 2) == Some(&quote)
                    {
                        j += 3;
                        break;
                    }
                    j += 1;
                }
                i = j;
                continue;
            }
            let raw = prefix.contains('r');
            let mut text = String::new();
            let mut j = prefix_end + 1;
            let mut closed = false;
            while j < chars.len() && chars[j] != '\n' {
                if chars[j] == '\\' && !raw {
                    if let Some(&next) = chars.get(j + 1) {
                        text.push(next);
                    }
                    j += 2;
                    continue;
                }
                if chars[j] == quote {
                    closed = true;
                    j += 1;
                    break;
                }
                text.push(chars[j]);
                j += 1;
            }
            i = j;
            if !closed {
                continue;
            }
            tokens.push(Token::Str(if prefix.contains('f') {
                f_string_literal_tail(&text)
            } else {
                Some(text)
            }));
            continue;
        }
        if is_ident_char(Some(c)) {
            let mut j = i;
            while j < chars.len() && is_ident_char(Some(chars[j])) {
                j += 1;
            }
            tokens.push(Token::Ident(chars[i..j].iter().collect()));
            i = j;
            continue;
        }
        tokens.push(Token::Punct(c));
        i += 1;
    }
    tokens
}

fn is_ident_char(c: Option<char>) -> bool {
    c.is_some_and(|c| c.is_alphanumeric() || c == '_')
}

/// The literal path after an f-string's last placeholder, `f"{ROOT}/hooks/x.sh"`
/// → `hooks/x.sh`. Text before a placeholder is not a usable path.
fn f_string_literal_tail(text: &str) -> Option<String> {
    if !text.contains('{') {
        return Some(text.to_string());
    }
    let tail = &text[text.rfind('}')? + 1..];
    tail.strip_prefix('/').map(str::to_string)
}

fn python_path_literals(source: &str) -> Vec<PathLiteral> {
    let tokens = python_tokens(source);
    let mut literals = Vec::new();
    // Callee of each open parenthesis, so arguments of `os.path.join(…)` can
    // be chained like `/` joins.
    let mut calls: Vec<Option<String>> = Vec::new();
    // Logical line boundaries for the loader check: a newline outside brackets.
    let mut statement_start = 0;
    let mut i = 0;
    while i < tokens.len() {
        match &tokens[i] {
            Token::Punct('(') | Token::Punct('[') | Token::Punct('{') => {
                let callee = match (i.checked_sub(1).map(|p| &tokens[p]), &tokens[i]) {
                    (Some(Token::Ident(name)), Token::Punct('(')) => Some(name.clone()),
                    _ => None,
                };
                calls.push(callee);
            }
            Token::Punct(')') | Token::Punct(']') | Token::Punct('}') => {
                calls.pop();
            }
            Token::Newline if calls.is_empty() => statement_start = i + 1,
            Token::Str(_) => {
                let in_join = calls
                    .last()
                    .is_some_and(|callee| callee.as_deref() == Some("join"));
                let preceded_by_join = previous_code_token(&tokens, i).is_some_and(|token| {
                    matches!(token, Token::Punct('/'))
                        || (in_join && matches!(token, Token::Punct(',')))
                });
                let mut parts: Vec<Option<String>> = Vec::new();
                let mut j = i;
                loop {
                    let Token::Str(text) = &tokens[j] else { break };
                    parts.push(text.clone());
                    let next = next_code_index(&tokens, j + 1);
                    let separator = next.map(|n| &tokens[n]);
                    let continues = matches!(separator, Some(Token::Punct('/')))
                        || (in_join && matches!(separator, Some(Token::Punct(','))));
                    let after = next.and_then(|n| next_code_index(&tokens, n + 1));
                    match (continues, after) {
                        (true, Some(a)) if matches!(tokens[a], Token::Str(_)) => j = a,
                        _ => break,
                    }
                }
                let consumed_until = j;
                if parts.iter().all(Option::is_some) {
                    let path = parts.into_iter().flatten().collect::<Vec<_>>().join("/");
                    let has_dir = path.trim_matches('/').contains('/');
                    if has_dir || preceded_by_join {
                        let statement_end = statement_end(&tokens, i);
                        let loaded = tokens[statement_start..statement_end].iter().any(|token| {
                            matches!(token, Token::Ident(name) if PATH_LOADERS.contains(&name.as_str()))
                        });
                        literals.push(PathLiteral {
                            path,
                            has_dir,
                            loaded,
                        });
                    }
                }
                i = consumed_until + 1;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    literals
}

fn previous_code_token(tokens: &[Token], index: usize) -> Option<&Token> {
    tokens[..index]
        .iter()
        .rev()
        .find(|token| !matches!(token, Token::Newline))
}

fn next_code_index(tokens: &[Token], from: usize) -> Option<usize> {
    (from..tokens.len()).find(|&idx| !matches!(tokens[idx], Token::Newline))
}

/// End of the logical statement containing `index`: the first newline at
/// bracket depth zero relative to the statement.
fn statement_end(tokens: &[Token], index: usize) -> usize {
    let mut depth = 0i32;
    for (offset, token) in tokens[index..].iter().enumerate() {
        match token {
            Token::Punct('(') | Token::Punct('[') | Token::Punct('{') => depth += 1,
            Token::Punct(')') | Token::Punct(']') | Token::Punct('}') => depth -= 1,
            Token::Newline if depth <= 0 => return index + offset,
            _ => {}
        }
    }
    tokens.len()
}

// ── Shell ────────────────────────────────────────────────────────────

fn shell_path_literals(source: &str) -> Vec<PathLiteral> {
    let mut literals = Vec::new();
    for line in source.lines() {
        let mut rest = line.trim_start();
        if rest.starts_with('#') {
            continue;
        }
        while !rest.is_empty() {
            rest = rest.trim_start_matches([' ', '\t', ';', '&', '|', '(', ')', '<', '>']);
            if rest.starts_with('#') {
                break;
            }
            let Some((word, remainder)) = super::coverage::parse_shell_word(rest) else {
                break;
            };
            rest = remainder;
            if word.starts_with('-') {
                continue;
            }
            let (expanded_base, literal) = strip_shell_expansion_prefix(&word);
            let literal = literal.trim_start_matches("./");
            if literal.contains('$') || literal.contains('`') || literal.is_empty() {
                continue;
            }
            let has_dir = literal.trim_matches('/').contains('/');
            if has_dir || expanded_base {
                literals.push(PathLiteral {
                    path: literal.to_string(),
                    has_dir,
                    loaded: false,
                });
            }
        }
    }
    literals
}

/// `$ROOT/hooks/x.sh`, `${ROOT}/x.sh`, `$(dirname "$0")/x.sh` → the literal part
/// after the leading expansion, and whether there was one.
fn strip_shell_expansion_prefix(word: &str) -> (bool, &str) {
    let Some(after_dollar) = word.strip_prefix('$') else {
        return (false, word);
    };
    let end = if let Some(inner) = after_dollar.strip_prefix('{') {
        inner.find('}').map(|idx| 1 + idx + 1)
    } else if after_dollar.starts_with('(') {
        let mut depth = 0usize;
        after_dollar
            .char_indices()
            .find(|&(_, c)| {
                match c {
                    '(' => depth += 1,
                    ')' => depth = depth.saturating_sub(1),
                    _ => {}
                }
                c == ')' && depth == 0
            })
            .map(|(idx, _)| idx + 1)
    } else {
        Some(
            after_dollar
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(after_dollar.len()),
        )
    };
    match end.and_then(|end| after_dollar[end..].strip_prefix('/')) {
        Some(literal) => (true, literal),
        None => (false, ""),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(path: &str) -> FileChange {
        FileChange {
            path: path.to_string(),
            status: crate::git::FileStatus::Modified,
            additions: 1,
            deletions: 0,
        }
    }

    fn pair(source: &str, test: &str, content: &str) -> Option<CoverageMatchTier> {
        let source = change(source);
        let test = change(test);
        let tests = [&test];
        let contents = HashMap::from([(test.path.clone(), content.to_string())]);
        find_script_path_test(&source, &tests, &contents).map(|(_, tier)| tier)
    }

    #[test]
    fn a_pathlib_join_from_the_repo_root_pairs_the_hook() {
        let test = "from pathlib import Path\nREPO = Path(__file__).resolve().parents[1]\nNOTIFY = REPO / \"hooks\" / \"notify.sh\"\n";
        assert_eq!(
            pair("hooks/notify.sh", "tests/test_hooks.py", test),
            Some(CoverageMatchTier::Medium)
        );
        // The literal names a different file: no pair.
        assert_eq!(pair("hooks/other.sh", "tests/test_hooks.py", test), None);
    }

    #[test]
    fn a_file_loaded_as_a_module_by_path_pairs_at_medium() {
        let test = "SPEC = importlib.util.spec_from_file_location(\"router\", Path(__file__).resolve().parents[1] / \"event-router.py\")\n";
        assert_eq!(
            pair(
                "scripts/event-router.py",
                "scripts/tests/test_router.py",
                test
            ),
            Some(CoverageMatchTier::Medium)
        );
        // Joined onto a computed base without loading it: a name-only hint.
        let named = "TARGET = BASE / \"event-router.py\"\n";
        assert_eq!(
            pair(
                "scripts/event-router.py",
                "scripts/tests/test_router.py",
                named
            ),
            Some(CoverageMatchTier::Low)
        );
    }

    #[test]
    fn comments_docstrings_and_bare_names_are_not_evidence() {
        let test = "\"\"\"Drives hooks/notify.sh end to end.\"\"\"\n# ROOT / \"hooks\" / \"notify.sh\"\nassert \"notify.sh\" in out\nassert name == \"hooks\"\n";
        assert_eq!(pair("hooks/notify.sh", "tests/test_hooks.py", test), None);
    }

    #[test]
    fn a_literal_resolves_only_from_the_test_dir_its_ancestors_or_the_root() {
        // `fixtures/notify.sh` under the test directory is not hooks/notify.sh.
        let test = "P = HERE / \"fixtures\" / \"notify.sh\"\n";
        assert_eq!(pair("hooks/notify.sh", "tests/test_hooks.py", test), None);
        assert_eq!(
            pair("tests/fixtures/notify.sh", "tests/test_hooks.py", test),
            Some(CoverageMatchTier::Medium)
        );
        // Parent traversal resolves too; escaping the repository does not.
        assert_eq!(
            pair(
                "hooks/notify.sh",
                "tests/test_hooks.py",
                "P = HERE / \"../hooks/notify.sh\"\n"
            ),
            Some(CoverageMatchTier::Medium)
        );
        assert_eq!(
            pair(
                "hooks/notify.sh",
                "test_hooks.py",
                "P = \"../../hooks/notify.sh\"\n"
            ),
            None
        );
    }

    #[test]
    fn os_path_join_and_f_strings_spell_paths_too() {
        assert_eq!(
            pair(
                "hooks/notify.sh",
                "tests/test_hooks.py",
                "P = os.path.join(ROOT, \"hooks\", \"notify.sh\")\n"
            ),
            Some(CoverageMatchTier::Medium)
        );
        assert_eq!(
            pair(
                "hooks/notify.sh",
                "tests/test_hooks.py",
                "subprocess.run([\"bash\", f\"{ROOT}/hooks/notify.sh\"])\n"
            ),
            Some(CoverageMatchTier::Medium)
        );
        // An f-string whose path sits before a placeholder is unknown.
        assert_eq!(
            pair(
                "hooks/notify.sh",
                "tests/test_hooks.py",
                "P = f\"hooks/{name}\"\n"
            ),
            None
        );
    }

    #[test]
    fn shell_tests_pair_through_expanded_and_literal_paths() {
        let test = "#!/bin/sh\n# runs ../router.py\nROOT=$(cd \"$(dirname \"$0\")/..\" && pwd)\npython3 \"$ROOT/scripts/router.py\" --check\n";
        assert_eq!(
            pair("scripts/router.py", "scripts/tests/router-test.sh", test),
            Some(CoverageMatchTier::Medium)
        );
        // A bare name after an unresolved base is a name-only hint, the same
        // as `BASE / "router.py"` in Python; braces make no difference.
        for word in ["\"$HERE/router.py\"", "\"${SCRIPTS}/router.py\""] {
            assert_eq!(
                pair(
                    "scripts/router.py",
                    "scripts/tests/router-test.sh",
                    &format!("python3 {word}\n")
                ),
                Some(CoverageMatchTier::Low),
                "{word}"
            );
        }
        assert_eq!(
            pair(
                "scripts/router.py",
                "scripts/tests/router-test.sh",
                "python3 \"$HERE/other.py\"\n"
            ),
            None
        );
        assert_eq!(
            pair(
                "scripts/router.py",
                "scripts/tests/router-test.sh",
                "# \"$ROOT/scripts/router.py\"\n"
            ),
            None
        );
    }

    #[test]
    fn only_scripts_are_paired() {
        assert_eq!(
            pair(
                "src/lib.rs",
                "tests/test_x.py",
                "P = ROOT / \"src\" / \"lib.rs\"\n"
            ),
            None
        );
    }
}
