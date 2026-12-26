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
//! and a name-only hint is `Low`, and adds one more condition: naming a path
//! is not running it. A test that asserts a file exists or lists it in output
//! spells the path out too.
//!
//! - `Medium` needs evidence that the test runs or loads the script: the
//!   statement that spells the path (or a statement using the variable the
//!   path was assigned to) calls a process or module loader — `subprocess`,
//!   `os.system`, `exec*`, `spec_from_file_location`, `run_path`, … — or a
//!   helper defined in the same test file that does. In a shell test the path
//!   is the command word, or the script handed to an interpreter (`bash`,
//!   `python3`, `source`, …). The path must also have a directory component
//!   of its own (`ROOT / "hooks" / "notify.sh"`, `"$ROOT/hooks/notify.sh"`),
//!   except a bare file name loaded as a module by path (`base /
//!   "event-router.py"` inside `spec_from_file_location`).
//! - Any other path that resolves to the script is `Low`.
//!
//! Where a variable carries the path, it counts where it is used in the same
//! function, or anywhere for a module- or class-level constant; only the
//! command position counts (`subprocess.run(["git", "add", path])` runs git).
//! Not followed, so those pairs stay `Low`: a pytest fixture or parametrize
//! argument that carries the path, and a variable passed through more than one
//! helper parameter.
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
/// Names whose presence in a statement means it starts a process or loads a
/// module: the `subprocess` module and its calls, `os.system`/`exec*`/
/// `spawn*`, asyncio's process helpers, and the by-path loaders above.
const PYTHON_RUNNERS: &[&str] = &[
    "subprocess",
    "Popen",
    "check_output",
    "check_call",
    "system",
    "execv",
    "execve",
    "execvp",
    "execvpe",
    "execl",
    "execle",
    "execlp",
    "spawnv",
    "spawnl",
    "create_subprocess_exec",
    "create_subprocess_shell",
    "exec_module",
    "load_source",
    "spec_from_file_location",
    "run_path",
    "SourceFileLoader",
];
/// Shell words that run the script given to them.
const SHELL_INTERPRETERS: &[&str] = &[
    "bash", "sh", "zsh", "dash", "ksh", "python", "python3", "python2", "source", ".", "node",
    "perl", "ruby",
];
/// Words that run the command after them: bats `run`, `env`, `timeout` (after
/// its duration), `exec`, `uv run`, …. The command position moves on to the
/// next word.
const SHELL_PREFIXES: &[&str] = &[
    "run", "env", "timeout", "command", "time", "nice", "nohup", "exec", "uv",
];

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
    /// The test runs or loads what the path names (see the module docs).
    run: bool,
}

impl PathLiteral {
    fn tier(&self) -> Option<CoverageMatchTier> {
        if self.loaded || (self.has_dir && self.run) {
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
    /// The literal text of an f-string before the placeholder its path tail
    /// follows (`f"shellcheck {ROOT}/x.sh"` → `shellcheck `), emitted just
    /// before that string's [`Token::Str`] so a command-text check can see
    /// what program the path is handed to.
    FHead(String),
    Ident(String),
    Punct(char),
    Newline,
}

/// Tokenize just enough Python to find string literals in code: comments are
/// dropped, and triple-quoted strings (docstrings, embedded text) are dropped
/// too — a path written there is prose, not something the test runs.
fn python_tokens(source: &str) -> Vec<Token> {
    python_tokens_with_lines(source).0
}

/// Tokens and, for each, the 0-based source line it starts on.
fn python_tokens_with_lines(source: &str) -> (Vec<Token>, Vec<usize>) {
    let chars: Vec<char> = source.chars().collect();
    let mut tokens = Vec::new();
    let mut lines = Vec::new();
    let mut line = 0usize;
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
            lines.push(line);
            line += 1;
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
                    if chars[j] == '\n' {
                        line += 1;
                    }
                    if chars[j] == '\\' {
                        if chars.get(j + 1) == Some(&'\n') {
                            line += 1;
                        }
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
            if prefix.contains('f')
                && let Some(head) = f_string_head(&text)
            {
                tokens.push(Token::FHead(head));
                lines.push(line);
            }
            tokens.push(Token::Str(if prefix.contains('f') {
                f_string_literal_tail(&text)
            } else {
                Some(text)
            }));
            lines.push(line);
            continue;
        }
        if is_ident_char(Some(c)) {
            let mut j = i;
            while j < chars.len() && is_ident_char(Some(chars[j])) {
                j += 1;
            }
            tokens.push(Token::Ident(chars[i..j].iter().collect()));
            lines.push(line);
            i = j;
            continue;
        }
        tokens.push(Token::Punct(c));
        lines.push(line);
        i += 1;
    }
    (tokens, lines)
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

/// The literal text before the placeholder an f-string's path tail follows,
/// when there is any: `f"shellcheck {ROOT}/x.sh"` → `shellcheck `.
fn f_string_head(text: &str) -> Option<String> {
    let open = text.rfind('{')?;
    let head = &text[..open];
    (!head.trim().is_empty() && f_string_literal_tail(text).is_some()).then(|| head.to_string())
}

/// Functions defined in the test file whose body starts a process or loads a
/// module, directly or through another such helper.
fn python_runner_helpers(source: &str) -> Vec<String> {
    let lines: Vec<&str> = source.lines().collect();
    let mut bodies: Vec<(String, String)> = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        let indent = line.len() - line.trim_start().len();
        let trimmed = line.trim_start();
        let Some(rest) = trimmed
            .strip_prefix("def ")
            .or_else(|| trimmed.strip_prefix("async def "))
        else {
            continue;
        };
        let name: String = rest
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        let body = lines[idx + 1..]
            .iter()
            .take_while(|body| {
                body.trim().is_empty() || body.len() - body.trim_start().len() > indent
            })
            .copied()
            .collect::<Vec<_>>()
            .join("\n");
        bodies.push((name, body));
    }
    let mentions = |body: &str, names: &[String]| {
        python_tokens(body).iter().any(|token| {
            matches!(token, Token::Ident(ident)
                if PYTHON_RUNNERS.contains(&ident.as_str()) || names.contains(ident))
        })
    };
    let mut helpers: Vec<String> = Vec::new();
    // A helper that calls a helper: a few rounds reach a fixed point.
    for _ in 0..4 {
        let found: Vec<String> = bodies
            .iter()
            .filter(|(name, body)| !helpers.contains(name) && mentions(body, &helpers))
            .map(|(name, _)| name.clone())
            .collect();
        if found.is_empty() {
            break;
        }
        helpers.extend(found);
    }
    helpers
}

/// Names a test imports from a process or loader module, so a bare call to
/// them runs something: `from subprocess import run` makes `run(...)` a runner.
fn python_imported_runners(source: &str) -> Vec<String> {
    let mut names = Vec::new();
    for line in source.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix("from ") else {
            continue;
        };
        let Some((module, imported)) = rest.split_once(" import ") else {
            continue;
        };
        let module = module.trim();
        if !matches!(
            module,
            "subprocess" | "os" | "runpy" | "importlib.util" | "asyncio"
        ) {
            continue;
        }
        for item in imported.trim_matches(['(', ')', ' ']).split(',') {
            let mut parts = item.split_whitespace();
            let Some(name) = parts.next() else { continue };
            let bound = match (parts.next(), parts.next()) {
                (Some("as"), Some(alias)) => alias,
                _ => name,
            };
            // Everything `subprocess` exports runs a process; from the other
            // modules only the names already known to run or load count.
            if module == "subprocess" || PYTHON_RUNNERS.contains(&name) {
                names.push(bound.to_string());
            }
        }
    }
    names
}

/// For each source line, the line of the function it belongs to; `None` at
/// module or class level, where an assignment is a constant shared by tests.
fn python_function_of_lines(source: &str) -> Vec<Option<usize>> {
    let mut stack: Vec<(usize, usize)> = Vec::new();
    let mut of_line = Vec::new();
    for (idx, line) in source.lines().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            of_line.push(stack.last().map(|&(_, def)| def));
            continue;
        }
        let indent = line.len() - trimmed.len();
        while stack
            .last()
            .is_some_and(|&(def_indent, _)| def_indent >= indent)
        {
            stack.pop();
        }
        of_line.push(stack.last().map(|&(_, def)| def));
        if trimmed.starts_with("def ") || trimmed.starts_with("async def ") {
            stack.push((indent, idx));
        }
    }
    of_line
}

/// `subprocess` functions that run their first argument (an argv list, a
/// program, or a shell command line). Called as `subprocess.<name>(…)`, the
/// callee token is the bare attribute, which alone does not name a runner.
const SUBPROCESS_RUNNING_CALLS: &[&str] = &[
    "run",
    "call",
    "check_call",
    "check_output",
    "Popen",
    "getoutput",
    "getstatusoutput",
];

/// Whether the call opened at `open` is `subprocess.<running call>(`.
fn is_subprocess_running_call(tokens: &[Token], open: usize) -> bool {
    open >= 3
        && matches!(&tokens[open - 1], Token::Ident(name) if SUBPROCESS_RUNNING_CALLS.contains(&name.as_str()))
        && tokens[open - 2] == Token::Punct('.')
        && matches!(&tokens[open - 3], Token::Ident(module) if module == "subprocess")
}

/// Programs that run the script handed to them as their first argument.
const PYTHON_INTERPRETER_WORDS: &[&str] = &["bash", "sh", "zsh", "python", "python3", "python2"];
/// Calls that only convert a path; the argument stays where the call stands.
const PATH_WRAPPERS: &[&str] = &["str", "Path", "PurePath", "fspath", "abspath", "realpath"];

/// Whether the command text written before the path inside one argument
/// (`"bash " + str(HOOK)`, `f"bash {ROOT}/x.sh"`) still leaves the path as the
/// script that runs: nothing, or only a known interpreter with its flags.
/// `"shellcheck " + str(HOOK)` hands the script to another program as data.
fn command_text_runs_the_path(tokens: &[Token], arg_start: usize, k: usize) -> bool {
    let mut text = String::new();
    for token in &tokens[arg_start..k] {
        match token {
            Token::Str(Some(literal)) | Token::FHead(literal) => {
                text.push_str(literal);
                text.push(' ');
            }
            // A placeholder or call result of unknown text before the path.
            Token::Str(None) => return false,
            _ => {}
        }
    }
    text.split_whitespace()
        .filter(|word| !word.starts_with('-'))
        .all(|word| {
            let program = word.rsplit('/').next().unwrap_or(word);
            SHELL_INTERPRETERS.contains(&program) || program == "env"
        })
}

/// Index of the first token of the argument containing `k` inside the
/// bracket opened at `open`: after the last top-level comma before `k`.
fn argument_start(tokens: &[Token], open: usize, k: usize) -> usize {
    let mut depth = 0usize;
    let mut start = open + 1;
    for (idx, token) in tokens.iter().enumerate().take(k).skip(open + 1) {
        match token {
            Token::Punct('(' | '[' | '{') => depth += 1,
            Token::Punct(')' | ']' | '}') => depth = depth.saturating_sub(1),
            Token::Punct(',') if depth == 0 => start = idx + 1,
            _ => {}
        }
    }
    start
}

/// The keyword of a `name=value` argument starting at `start`, if it is one.
fn keyword_of(tokens: &[Token], start: usize) -> Option<&str> {
    match (
        tokens.get(start),
        tokens.get(start + 1),
        tokens.get(start + 2),
    ) {
        (Some(Token::Ident(name)), Some(Token::Punct('=')), next)
            if next != Some(&Token::Punct('=')) =>
        {
            Some(name.as_str())
        }
        _ => None,
    }
}

/// Whether the token at `k` is what a runner call executes: the first item of
/// an argv list, the script after an interpreter in that list, the first
/// argument of a runner call, or any argument of a by-path module loader.
/// `subprocess.run(["git", "add", "scripts/deploy.sh"])` runs git, not the
/// script.
fn in_command_position(
    tokens: &[Token],
    statement_start: usize,
    mut k: usize,
    is_runner: &dyn Fn(&str) -> bool,
) -> bool {
    loop {
        let mut depth = 0usize;
        let mut commas = 0usize;
        let mut opener = None;
        for idx in (statement_start..k).rev() {
            match &tokens[idx] {
                Token::Punct(')' | ']' | '}') => depth += 1,
                Token::Punct(c @ ('(' | '[' | '{')) => {
                    if depth == 0 {
                        opener = Some((idx, *c));
                        break;
                    }
                    depth -= 1;
                }
                Token::Punct(',') if depth == 0 => commas += 1,
                _ => {}
            }
        }
        let Some((open, kind)) = opener else {
            return false;
        };
        let callee = match open.checked_sub(1).map(|p| &tokens[p]) {
            Some(Token::Ident(name)) if kind == '(' => Some(name.as_str()),
            _ => None,
        };
        match (kind, callee) {
            ('(', Some(name)) if PATH_WRAPPERS.contains(&name) => {
                // `str(HOOK)` stands where the call stands.
                k = open - 1;
            }
            ('(', Some(name)) if PATH_LOADERS.contains(&name) => return true,
            ('(', Some(name)) if is_runner(name) || is_subprocess_running_call(tokens, open) => {
                // `subprocess.run(HOOK)`, `subprocess.run(str(HOOK), shell=True)`,
                // `args=HOOK`; a keyword such as `cwd=` is never the command.
                let start = argument_start(tokens, open, k);
                let positional_first = match keyword_of(tokens, start) {
                    Some(keyword) => keyword == "args",
                    None => commas == 0,
                };
                return positional_first && command_text_runs_the_path(tokens, start, k);
            }
            ('[', _) => {
                if commas == 0 {
                    return command_text_runs_the_path(tokens, open + 1, k);
                }
                if commas != 1 {
                    return false;
                }
                // `["bash", script]`, `[sys.executable, script]`.
                let first: Vec<&Token> = tokens[open + 1..k]
                    .iter()
                    .take_while(|token| !matches!(token, Token::Punct(',')))
                    .collect();
                return first.iter().any(|token| match token {
                    Token::Str(Some(text)) => {
                        let program = text.rsplit('/').next().unwrap_or(text);
                        PYTHON_INTERPRETER_WORDS.contains(&program)
                    }
                    Token::Ident(name) => name == "executable",
                    _ => false,
                });
            }
            _ => return false,
        }
    }
}

/// `NAME = …` or `NAME: annotation = …` at the start of a statement.
fn assigned_name(statement: &[Token]) -> Option<&str> {
    let Some(Token::Ident(name)) = statement.first() else {
        return None;
    };
    match statement.get(1) {
        Some(Token::Punct('=')) if statement.get(2) != Some(&Token::Punct('=')) => Some(name),
        Some(Token::Punct(':')) => {
            let mut depth = 0i32;
            for (idx, token) in statement.iter().enumerate().skip(2) {
                match token {
                    Token::Punct('(' | '[' | '{') => depth += 1,
                    Token::Punct(')' | ']' | '}') => depth -= 1,
                    Token::Punct('=')
                        if depth == 0
                            && statement.get(idx + 1) != Some(&Token::Punct('='))
                            && !matches!(
                                statement.get(idx - 1),
                                Some(Token::Punct('!' | '<' | '>' | '='))
                            ) =>
                    {
                        return Some(name);
                    }
                    _ => {}
                }
            }
            None
        }
        _ => None,
    }
}

fn python_path_literals(source: &str) -> Vec<PathLiteral> {
    let (tokens, token_lines) = python_tokens_with_lines(source);
    let helpers = python_runner_helpers(source);
    let imported = python_imported_runners(source);
    let function_of_line = python_function_of_lines(source);
    let scope_of = |token: usize| -> Option<usize> {
        token_lines
            .get(token)
            .and_then(|line| function_of_line.get(*line).copied().flatten())
    };
    let is_runner = |name: &str| {
        PYTHON_RUNNERS.contains(&name)
            || helpers.iter().any(|helper| helper == name)
            || imported.iter().any(|bound| bound == name)
    };
    let runs = |range: &[Token]| {
        range
            .iter()
            .any(|token| matches!(token, Token::Ident(name) if is_runner(name)))
    };
    let mut statements: Vec<(usize, usize)> = Vec::new();
    let mut start = 0;
    while start < tokens.len() {
        let end = statement_end(&tokens, start);
        statements.push((start, end.min(tokens.len())));
        start = end + 1;
    }
    // A variable runs where a running statement in the same function (or
    // anywhere, for a module- or class-level constant) puts it in command
    // position.
    let variable_runs = |name: &str, scope: Option<usize>| {
        statements.iter().any(|&(from, to)| {
            runs(&tokens[from..to])
                && (from..to).any(|idx| {
                    matches!(&tokens[idx], Token::Ident(used) if used == name)
                        && (scope.is_none() || scope_of(idx) == scope)
                        && in_command_position(&tokens, from, idx, &is_runner)
                })
        })
    };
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
                while let Token::Str(text) = &tokens[j] {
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
                        let statement = &tokens[statement_start..statement_end];
                        let loaded = statement.iter().any(|token| {
                            matches!(token, Token::Ident(name) if PATH_LOADERS.contains(&name.as_str()))
                        });
                        // `NAME = <path>`: the path runs where NAME is used to run.
                        let run = (runs(statement)
                            && in_command_position(&tokens, statement_start, i, &is_runner))
                            || assigned_name(statement)
                                .is_some_and(|name| variable_runs(name, scope_of(i)));
                        literals.push(PathLiteral {
                            path,
                            has_dir,
                            loaded,
                            run,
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
    // (literal, run, assigned variable)
    let mut found: Vec<(PathLiteral, Option<String>)> = Vec::new();
    // Variables used where a script is run: `"$X" args`, `bash "$X"`.
    let mut run_variables: Vec<String> = Vec::new();
    for line in source.lines() {
        let mut rest = line.trim_start();
        if rest.starts_with('#') {
            continue;
        }
        // Position inside the current simple command: assignments before the
        // command word do not count, an interpreter hands the run position on
        // to its first non-flag argument.
        let mut command_seen = false;
        let mut interpreter = false;
        let mut skip_duration = false;
        while !rest.is_empty() {
            rest = rest.trim_start_matches([' ', '\t']);
            if rest.starts_with([';', '&', '|', '(', ')']) {
                command_seen = false;
                interpreter = false;
                skip_duration = false;
            }
            rest = rest.trim_start_matches([' ', '\t', ';', '&', '|', '(', ')', '<', '>']);
            if rest.is_empty() || rest.starts_with('#') {
                break;
            }
            let Some((word, remainder)) = super::coverage::parse_shell_word(rest) else {
                break;
            };
            rest = remainder;
            if word.starts_with('-') {
                continue;
            }
            let assignment = (!command_seen).then(|| shell_assignment(&word)).flatten();
            let (value, assigned) = match &assignment {
                Some((name, value)) => (value.as_str(), Some(name.clone())),
                None => (word.as_str(), None),
            };
            // `timeout 10 bash x.sh`: the duration is not the command.
            if skip_duration {
                skip_duration = false;
                if value.starts_with(|c: char| c.is_ascii_digit()) {
                    continue;
                }
            }
            let prefix = !command_seen && assignment.is_none() && SHELL_PREFIXES.contains(&value);
            let run_position = assignment.is_none() && !prefix && (!command_seen || interpreter);
            if run_position && let Some(name) = shell_variable_use(value) {
                run_variables.push(name.to_string());
            }
            if prefix {
                skip_duration = value == "timeout";
            } else if assignment.is_none() {
                if command_seen {
                    interpreter = false;
                } else {
                    command_seen = true;
                    interpreter = SHELL_INTERPRETERS.contains(&value);
                }
            }
            let (expanded_base, literal) = strip_shell_expansion_prefix(value);
            let literal = literal.trim_start_matches("./");
            if literal.contains('$') || literal.contains('`') || literal.is_empty() {
                continue;
            }
            let has_dir = literal.trim_matches('/').contains('/');
            if has_dir || expanded_base {
                found.push((
                    PathLiteral {
                        path: literal.to_string(),
                        has_dir,
                        loaded: false,
                        run: run_position,
                    },
                    assigned,
                ));
            }
        }
    }
    found
        .into_iter()
        .map(|(mut literal, assigned)| {
            if assigned.is_some_and(|name| run_variables.contains(&name)) {
                literal.run = true;
            }
            literal
        })
        .collect()
}

/// `NAME=value` → (`NAME`, `value`).
fn shell_assignment(word: &str) -> Option<(String, String)> {
    let (name, value) = word.split_once('=')?;
    let valid = !name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    valid.then(|| (name.to_string(), value.to_string()))
}

/// `$NAME` or `${NAME}` as a whole word → `NAME`.
fn shell_variable_use(word: &str) -> Option<&str> {
    let name = word.strip_prefix('$')?;
    let name = name
        .strip_prefix('{')
        .and_then(|inner| inner.strip_suffix('}'))
        .unwrap_or(name);
    (!name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
        .then_some(name)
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
        // The path goes into a variable, and a helper defined in the test
        // runs it through subprocess.
        let test = "import subprocess\nfrom pathlib import Path\nREPO = Path(__file__).resolve().parents[1]\nNOTIFY = REPO / \"hooks\" / \"notify.sh\"\n\ndef _run_hook(hook, payload):\n    return subprocess.run(\n        [\"bash\", str(hook)], input=payload, text=True\n    )\n\ndef test_notify():\n    proc = _run_hook(\n        NOTIFY,\n        \"{}\",\n    )\n    assert proc.returncode == 0\n";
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
    fn a_path_the_test_only_names_or_checks_is_a_weak_match() {
        for test in [
            "def test_listing(listed):\n    assert \"scripts/deploy.sh\" in listed\n",
            "def test_exists(tmp_path):\n    assert (tmp_path / \"scripts\" / \"deploy.sh\").exists()\n",
            // Assigned, but the variable is never run.
            "import subprocess\nDEPLOY = ROOT / \"scripts\" / \"deploy.sh\"\nassert DEPLOY.exists()\nsubprocess.run([\"true\"])\n",
        ] {
            assert_eq!(
                pair("scripts/deploy.sh", "tests/test_deploy.py", test),
                Some(CoverageMatchTier::Low),
                "{test}"
            );
        }
        // Shell: a path that is only tested for, not run.
        assert_eq!(
            pair(
                "scripts/deploy.sh",
                "tests/deploy-test.sh",
                "[ -x \"$ROOT/scripts/deploy.sh\" ] || exit 1\n"
            ),
            Some(CoverageMatchTier::Low)
        );
        // Shell: assigned, then run through the variable.
        assert_eq!(
            pair(
                "scripts/deploy.sh",
                "tests/deploy-test.sh",
                "DEPLOY=\"$ROOT/scripts/deploy.sh\"\nbash \"$DEPLOY\" --dry-run\n"
            ),
            Some(CoverageMatchTier::Medium)
        );
    }

    #[test]
    fn a_variable_runs_only_in_its_own_function_or_as_a_constant() {
        // test_b runs its own `script`; test_a only asserts on the path.
        let test = "import subprocess\n\ndef test_a():\n    script = ROOT / \"scripts\" / \"deploy.sh\"\n    assert script.exists()\n\ndef test_b():\n    script = make_script()\n    subprocess.run([script], check=True)\n";
        assert_eq!(
            pair("scripts/deploy.sh", "tests/test_deploy.py", test),
            Some(CoverageMatchTier::Low)
        );
        // The same path as a module constant, run in a test: Medium.
        let constant = "import subprocess\nSCRIPT = ROOT / \"scripts\" / \"deploy.sh\"\n\ndef test_b():\n    subprocess.run([SCRIPT], check=True)\n";
        assert_eq!(
            pair("scripts/deploy.sh", "tests/test_deploy.py", constant),
            Some(CoverageMatchTier::Medium)
        );
        // Assigned and run inside the same function: Medium.
        let local = "import subprocess\n\ndef test_a():\n    script = ROOT / \"scripts\" / \"deploy.sh\"\n    subprocess.run([\"bash\", str(script)], check=True)\n";
        assert_eq!(
            pair("scripts/deploy.sh", "tests/test_deploy.py", local),
            Some(CoverageMatchTier::Medium)
        );
    }

    #[test]
    fn a_path_handed_to_another_program_is_not_run() {
        assert_eq!(
            pair(
                "scripts/deploy.sh",
                "tests/test_deploy.py",
                "subprocess.run([\"git\", \"add\", \"scripts/deploy.sh\"], check=True)\n"
            ),
            Some(CoverageMatchTier::Low)
        );
        assert_eq!(
            pair(
                "scripts/deploy.sh",
                "tests/test_deploy.py",
                "subprocess.run([\"bash\", \"scripts/deploy.sh\"], check=True)\n"
            ),
            Some(CoverageMatchTier::Medium)
        );
        assert_eq!(
            pair(
                "scripts/deploy.py",
                "tests/test_deploy.py",
                "subprocess.run([sys.executable, \"scripts/deploy.py\"], check=True)\n"
            ),
            Some(CoverageMatchTier::Medium)
        );
    }

    #[test]
    fn a_path_passed_directly_to_a_subprocess_call_is_run() {
        for call in [
            "subprocess.run(HOOK)",
            "subprocess.run(str(HOOK), shell=True)",
            "subprocess.call(HOOK)",
            "subprocess.check_call(str(HOOK))",
        ] {
            let test = format!(
                "import subprocess\nHOOK = ROOT / \"hooks\" / \"notify.sh\"\n\ndef test_hook():\n    {call}\n"
            );
            assert_eq!(
                pair("hooks/notify.sh", "tests/test_hooks.py", &test),
                Some(CoverageMatchTier::Medium),
                "{call}"
            );
        }
        // The literal itself as the command line.
        assert_eq!(
            pair(
                "scripts/deploy.sh",
                "tests/test_deploy.py",
                "subprocess.call(\"scripts/deploy.sh\")\n"
            ),
            Some(CoverageMatchTier::Medium)
        );
        // Not the command: another program's argument, or a later argument.
        assert_eq!(
            pair(
                "scripts/deploy.sh",
                "tests/test_deploy.py",
                "subprocess.run([\"git\", \"add\", \"scripts/deploy.sh\"])\n"
            ),
            Some(CoverageMatchTier::Low)
        );
        assert_eq!(
            pair(
                "scripts/deploy.sh",
                "tests/test_deploy.py",
                "subprocess.run(\"true\", cwd=\"scripts/deploy.sh\")\n"
            ),
            Some(CoverageMatchTier::Low)
        );
    }

    #[test]
    fn a_script_handed_to_another_program_as_data_is_not_run() {
        let hook = "import subprocess, os\nHOOK = ROOT / \"hooks\" / \"notify.sh\"\n\ndef test_hook():\n    ";
        for (call, tier) in [
            (
                "subprocess.run(\"shellcheck \" + str(HOOK), shell=True)",
                CoverageMatchTier::Low,
            ),
            (
                "os.system(\"shellcheck \" + str(HOOK))",
                CoverageMatchTier::Low,
            ),
            (
                "subprocess.run(\"bash \" + str(HOOK), shell=True)",
                CoverageMatchTier::Medium,
            ),
            (
                "subprocess.run(\"bash -eu \" + str(HOOK), shell=True)",
                CoverageMatchTier::Medium,
            ),
            ("subprocess.run(args=HOOK)", CoverageMatchTier::Medium),
        ] {
            let test = format!("{hook}{call}\n");
            assert_eq!(
                pair("hooks/notify.sh", "tests/test_hooks.py", &test),
                Some(tier),
                "{call}"
            );
        }
        for (call, tier) in [
            (
                "subprocess.run(f\"shellcheck {ROOT}/scripts/deploy.sh\", shell=True)",
                CoverageMatchTier::Low,
            ),
            (
                "os.system(f\"shellcheck {ROOT}/scripts/deploy.sh\")",
                CoverageMatchTier::Low,
            ),
            (
                "subprocess.run(f\"bash {ROOT}/scripts/deploy.sh\", shell=True)",
                CoverageMatchTier::Medium,
            ),
            (
                "subprocess.run(f\"{ROOT}/scripts/deploy.sh\", shell=True)",
                CoverageMatchTier::Medium,
            ),
            (
                "subprocess.run(cwd=\"scripts/deploy.sh\", args=[\"true\"])",
                CoverageMatchTier::Low,
            ),
        ] {
            let test = format!("import subprocess, os\n{call}\n");
            assert_eq!(
                pair("scripts/deploy.sh", "tests/test_deploy.py", &test),
                Some(tier),
                "{call}"
            );
        }
    }

    #[test]
    fn imported_runners_and_annotated_constants_count() {
        let imported = "from subprocess import run\nHOOK = ROOT / \"hooks\" / \"notify.sh\"\n\ndef test_hook():\n    run([str(HOOK)], check=True)\n";
        assert_eq!(
            pair("hooks/notify.sh", "tests/test_hooks.py", imported),
            Some(CoverageMatchTier::Medium)
        );
        let annotated = "import subprocess\nfrom pathlib import Path\nHOOK: Path = ROOT / \"hooks\" / \"notify.sh\"\n\ndef test_hook():\n    subprocess.run([HOOK], check=True)\n";
        assert_eq!(
            pair("hooks/notify.sh", "tests/test_hooks.py", annotated),
            Some(CoverageMatchTier::Medium)
        );
        // Documented limit: a pytest fixture or parametrize argument that
        // carries the path is not followed, so the pair stays Low.
        let fixture = "import subprocess, pytest\n\n@pytest.fixture\ndef hook():\n    return ROOT / \"hooks\" / \"notify.sh\"\n\ndef test_hook(hook):\n    subprocess.run([hook], check=True)\n";
        assert_eq!(
            pair("hooks/notify.sh", "tests/test_hooks.py", fixture),
            Some(CoverageMatchTier::Low)
        );
    }

    #[test]
    fn shell_prefixes_keep_the_command_position() {
        for line in [
            "run bash \"$ROOT/scripts/deploy.sh\"\n",
            "env MODE=dry \"$ROOT/scripts/deploy.sh\"\n",
            "timeout 10 \"$ROOT/scripts/deploy.sh\" --check\n",
            "uv run \"$ROOT/scripts/deploy.sh\"\n",
        ] {
            assert_eq!(
                pair("scripts/deploy.sh", "tests/deploy.bats", line),
                Some(CoverageMatchTier::Medium),
                "{line}"
            );
        }
        assert_eq!(
            pair(
                "scripts/deploy.sh",
                "tests/deploy.bats",
                "run git add \"$ROOT/scripts/deploy.sh\"\n"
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
        let test = "subprocess.run([HERE / \"fixtures\" / \"notify.sh\"])\n";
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
                "subprocess.run([HERE / \"../hooks/notify.sh\"])\n"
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
                "P = os.path.join(ROOT, \"hooks\", \"notify.sh\")\nos.system(P)\n"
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
