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
//!   path (or a variable it was assigned to) is what a process or module
//!   loader call executes — `subprocess`, `os.system`, `exec*`,
//!   `spec_from_file_location`, `run_path`, … — or a helper defined in the
//!   same test file that does. In a shell test the path is the command word,
//!   or the script handed to an interpreter (`bash`, `python3`, `source`, …),
//!   outside a heredoc body. The path must also have a directory component of
//!   its own (`ROOT / "hooks" / "notify.sh"`, `"$ROOT/hooks/notify.sh"`),
//!   except a bare file name loaded as a module by path (`base /
//!   "event-router.py"` as the path argument of `spec_from_file_location`).
//! - Any other path that resolves to the script is `Low`.
//!
//! One rule (`reach`) decides what a Python runner executes, for a literal
//! and for a variable alike: its first positional argument or `args=`, with
//! nothing but an interpreter written before the path; inside an argv list or
//! tuple that argument holds, the first item or the script after an
//! interpreter; for a loader, its file-path argument only
//! (`run_path(path, run_name=…)` loads `path`). A list that is no runner's
//! argument (`assert … == ["scripts/deploy.sh"]`) runs nothing, and
//! `subprocess.run(["git", "add", path])` runs git.
//!
//! A variable counts where a read that sees its binding is what a runner
//! executes: in the binding's own function the latest binding before the
//! read, in a nested function the enclosing function's, and for a function
//! reading a module-level name the module's last binding. A reassignment, a
//! parameter, a loop variable or a local of the same name stops the earlier
//! value. A shell variable likewise runs only through the assignment its read
//! sees. Not followed, so those pairs stay `Low`: a pytest fixture or
//! parametrize argument that carries the path, and a variable passed through
//! more than one helper parameter.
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
/// Calls that load a Python file as a module from a path, with the argument
/// that carries the file path: its position and its keyword.
const PATH_LOADERS: &[(&str, usize, &str)] = &[
    ("spec_from_file_location", 1, "location"),
    ("SourceFileLoader", 1, "path"),
    ("load_source", 1, "pathname"),
    ("run_path", 0, "path_name"),
];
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
/// Only names that start a process or load a file count — `CompletedProcess`
/// comes from `subprocess` too, and constructing one runs nothing.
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
            let runs = PYTHON_RUNNERS.contains(&name)
                || (module == "subprocess" && SUBPROCESS_RUNNING_CALLS.contains(&name));
            if runs {
                names.push(bound.to_string());
            }
        }
    }
    names
}

/// The function scopes of a test file.
struct PythonScopes {
    /// For each source line, the line of the innermost function it belongs
    /// to; `None` at module or class level, where an assignment is a constant
    /// shared by tests.
    of_line: Vec<Option<usize>>,
    /// For each function (by its `def` line), the function it is nested in.
    parent: HashMap<usize, Option<usize>>,
}

impl PythonScopes {
    /// Scopes from indentation. Only a line that starts a logical line counts:
    /// a continuation inside brackets or a multi-line string may sit at any
    /// indent and closes no function.
    fn read(source: &str, tokens: &[Token], token_lines: &[usize]) -> Self {
        let line_count = source.lines().count();
        let mut logical_start = vec![false; line_count + 1];
        if let Some(first) = logical_start.first_mut() {
            *first = true;
        }
        let mut depth = 0i32;
        for (token, &line) in tokens.iter().zip(token_lines) {
            match token {
                Token::Punct('(' | '[' | '{') => depth += 1,
                Token::Punct(')' | ']' | '}') => depth -= 1,
                Token::Newline if depth <= 0 => {
                    if let Some(next) = logical_start.get_mut(line + 1) {
                        *next = true;
                    }
                }
                _ => {}
            }
        }
        let mut stack: Vec<(usize, usize)> = Vec::new();
        let mut of_line = Vec::new();
        let mut parent = HashMap::new();
        for (idx, line) in source.lines().enumerate() {
            let trimmed = line.trim_start();
            if trimmed.is_empty() || trimmed.starts_with('#') || !logical_start[idx] {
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
                parent.insert(idx, stack.last().map(|&(_, def)| def));
                stack.push((indent, idx));
            }
        }
        Self { of_line, parent }
    }

    fn of(&self, line: usize) -> Option<usize> {
        self.of_line.get(line).copied().flatten()
    }

    /// The scopes a name read on `line` is looked up in, innermost first,
    /// ending at module level (`None`).
    fn chain(&self, line: usize) -> Vec<Option<usize>> {
        let mut chain = Vec::new();
        let mut scope = self.of(line);
        while let Some(def) = scope {
            chain.push(Some(def));
            scope = self.parent.get(&def).copied().flatten();
        }
        chain.push(None);
        chain
    }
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
/// Calls that only convert or join a path; the argument stays where the call
/// stands.
const PATH_WRAPPERS: &[&str] = &[
    "str", "Path", "PurePath", "fspath", "abspath", "realpath", "join", "joinpath",
];
/// Keywords that can stand before a bracket without calling or indexing
/// anything, and that end a plain value.
const PYTHON_KEYWORDS: &[&str] = &[
    "and", "or", "not", "in", "is", "if", "elif", "else", "while", "return", "assert", "yield",
    "await", "lambda", "for", "with", "del",
];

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
    // An argument may start on the next line of a call split over lines.
    while start < k && tokens[start] == Token::Newline {
        start += 1;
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

/// Whether the argument starting at `start`, after `commas` top-level commas,
/// is positional argument `position` or the keyword argument `keyword`.
fn is_argument(
    tokens: &[Token],
    start: usize,
    commas: usize,
    position: usize,
    keyword: &str,
) -> bool {
    match keyword_of(tokens, start) {
        Some(name) => name == keyword,
        None => commas == position,
    }
}

/// Whether the first item of the list opened at `open` is a program that runs
/// the script after it: `["bash", script]`, `[sys.executable, script]`.
fn first_item_runs_scripts(tokens: &[Token], open: usize, k: usize) -> bool {
    tokens[open + 1..k]
        .iter()
        .take_while(|token| !matches!(token, Token::Punct(',')))
        .any(|token| match token {
            Token::Str(Some(text)) => {
                let program = text.rsplit('/').next().unwrap_or(text);
                PYTHON_INTERPRETER_WORDS.contains(&program)
            }
            Token::Ident(name) => name == "executable",
            _ => false,
        })
}

/// Where the expression at a token ends up, read outward through the brackets
/// enclosing it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reach {
    /// A runner executes it: the command a process call starts.
    Runs,
    /// A by-path loader loads it: the loader's file-path argument.
    Loads,
    /// No bracket encloses it: it is (part of) the statement's own value. The
    /// index is where that outermost expression starts.
    Value(usize),
    /// Anything else: another call's argument, a later argv item, data.
    Elsewhere,
}

/// What a runner executes, the one rule every way of naming a script goes
/// through — a literal, a variable, a list, a wrapper call. From the token at
/// `k`, walk out through each enclosing bracket:
///
/// - a path wrapper (`str(…)`, `Path(…)`, `os.path.join(…)`) or a plain
///   grouping parenthesis stands where the expression stands;
/// - a list or tuple passes it on only as an argv command: its first item, or
///   the script after an interpreter (`["bash", path]`);
/// - a by-path loader loads only its file-path argument
///   (`spec_from_file_location(name, location)`, `run_path(path_name)`);
/// - a runner call runs only its first positional argument or `args=`, with
///   no command text other than an interpreter written before the path;
/// - any other call, a subscript or a dict holds it as data.
///
/// `subprocess.run(["git", "add", "scripts/deploy.sh"])` runs git, not the
/// script, and `assert run(["git", "ls-files"]) == ["scripts/deploy.sh"]` runs
/// nothing at all: that list belongs to no runner.
fn reach(
    tokens: &[Token],
    statement_start: usize,
    mut k: usize,
    is_runner: &dyn Fn(&str) -> bool,
) -> Reach {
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
            return Reach::Value(k);
        };
        let before = open
            .checked_sub(1)
            .filter(|&p| p >= statement_start)
            .map(|p| &tokens[p]);
        let callee = match before {
            Some(Token::Ident(name)) if !PYTHON_KEYWORDS.contains(&name.as_str()) => {
                Some(name.as_str())
            }
            _ => None,
        };
        // A bracket right after a value calls or indexes that value.
        let after_value = callee.is_some()
            || matches!(
                before,
                Some(Token::Punct(')' | ']') | Token::Str(_) | Token::FHead(_))
            );
        let as_argv = match kind {
            '(' => match callee {
                Some(name) if PATH_WRAPPERS.contains(&name) => {
                    k = open - 1;
                    continue;
                }
                Some(name) => {
                    let start = argument_start(tokens, open, k);
                    if let Some(&(_, position, keyword)) =
                        PATH_LOADERS.iter().find(|(loader, _, _)| *loader == name)
                    {
                        return if is_argument(tokens, start, commas, position, keyword) {
                            Reach::Loads
                        } else {
                            Reach::Elsewhere
                        };
                    }
                    let runs = (is_runner(name) || is_subprocess_running_call(tokens, open))
                        && is_argument(tokens, start, commas, 0, "args")
                        && command_text_runs_the_path(tokens, start, k);
                    return if runs { Reach::Runs } else { Reach::Elsewhere };
                }
                None if after_value => return Reach::Elsewhere,
                // `(ROOT / "x.sh")` groups; `("bash", path)` is a tuple.
                None => commas > 0,
            },
            '[' if after_value => return Reach::Elsewhere,
            '[' => true,
            _ => return Reach::Elsewhere,
        };
        if as_argv {
            let item_start = argument_start(tokens, open, k);
            let command = match commas {
                0 => true,
                1 => first_item_runs_scripts(tokens, open, k),
                _ => false,
            };
            if !command || !command_text_runs_the_path(tokens, item_start, k) {
                return Reach::Elsewhere;
            }
        }
        k = open;
    }
}

/// `NAME = …` or `NAME: annotation = …` at the start of a statement: the
/// name and the offset where the value starts.
fn simple_assignment(statement: &[Token]) -> Option<(&str, usize)> {
    let Some(Token::Ident(name)) = statement.first() else {
        return None;
    };
    match statement.get(1) {
        Some(Token::Punct('=')) if statement.get(2) != Some(&Token::Punct('=')) => Some((name, 2)),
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
                        return Some((name, idx + 1));
                    }
                    _ => {}
                }
            }
            None
        }
        _ => None,
    }
}

/// Whether an assigned value is one path expression — joins, concatenation,
/// attribute access and calls — rather than a comparison, a condition or a
/// tuple that merely contains the path.
fn is_single_value(value: &[Token]) -> bool {
    let mut depth = 0i32;
    for token in value {
        match token {
            Token::Punct('(' | '[' | '{') => depth += 1,
            Token::Punct(')' | ']' | '}') => depth -= 1,
            _ if depth > 0 => {}
            Token::Punct(c) if !matches!(c, '/' | '+' | '.') => return false,
            Token::Ident(word) if PYTHON_KEYWORDS.contains(&word.as_str()) => return false,
            _ => {}
        }
    }
    true
}

/// Top-level assignment targets of a statement: `a = …`, `a, b = …`,
/// `a = b = …`, `a += …`. An attribute or item assignment (`x.a = …`,
/// `x[i] = …`) binds no name.
fn assignment_targets(statement: &[Token]) -> Vec<&str> {
    let mut depth = 0i32;
    let mut last_eq = None;
    for (pos, token) in statement.iter().enumerate() {
        match token {
            Token::Punct('(' | '[' | '{') => depth += 1,
            Token::Punct(')' | ']' | '}') => depth -= 1,
            Token::Punct('=') if depth == 0 => {
                let prev = pos.checked_sub(1).map(|p| &statement[p]);
                let comparison = statement.get(pos + 1) == Some(&Token::Punct('='))
                    || matches!(prev, Some(Token::Punct('=' | '!' | '<' | '>' | ':')));
                if !comparison {
                    last_eq = Some(pos);
                }
            }
            _ => {}
        }
    }
    let Some(last_eq) = last_eq else {
        return Vec::new();
    };
    let mut targets = Vec::new();
    let mut depth = 0i32;
    let mut in_annotation = false;
    for (pos, token) in statement[..last_eq].iter().enumerate() {
        match token {
            Token::Punct('(' | '[' | '{') => depth += 1,
            Token::Punct(')' | ']' | '}') => depth -= 1,
            Token::Punct(':') if depth == 0 => in_annotation = true,
            Token::Punct('=') if depth == 0 => in_annotation = false,
            Token::Ident(name)
                if depth == 0
                    && !in_annotation
                    && !PYTHON_KEYWORDS.contains(&name.as_str())
                    && (pos == 0 || statement[pos - 1] != Token::Punct('.'))
                    && !matches!(statement.get(pos + 1), Some(Token::Punct('.' | '[' | '('))) =>
            {
                targets.push(name.as_str());
            }
            _ => {}
        }
    }
    targets
}

/// A statement binding `name` in `scope` (a function's `def` line, or `None`
/// for module level).
struct Binding {
    name: String,
    scope: Option<usize>,
    /// The binding statement's token range.
    from: usize,
    to: usize,
}

/// Every name binding in a test file: assignments, `for` targets, `as`
/// targets, `:=`, `def`/`class` names and function parameters.
fn python_bindings(
    tokens: &[Token],
    statements: &[(usize, usize)],
    token_lines: &[usize],
    scopes: &PythonScopes,
) -> Vec<Binding> {
    let mut bindings = Vec::new();
    for &(from, to) in statements {
        let statement = &tokens[from..to];
        let line = token_lines.get(from).copied().unwrap_or(0);
        let scope = scopes.of(line);
        let mut bind = |name: &str, scope: Option<usize>| {
            bindings.push(Binding {
                name: name.to_string(),
                scope,
                from,
                to,
            });
        };
        let header = match statement {
            [Token::Ident(kw), rest @ ..] if kw == "async" => rest,
            _ => statement,
        };
        match header {
            [Token::Ident(kw), Token::Ident(name), rest @ ..] if kw == "def" || kw == "class" => {
                bind(name, scope);
                if kw == "def" {
                    let mut depth = 0i32;
                    let mut prev: Option<&Token> = None;
                    for token in rest {
                        match token {
                            Token::Punct('(' | '[' | '{') => depth += 1,
                            Token::Punct(')' | ']' | '}') => depth -= 1,
                            Token::Ident(param)
                                if depth == 1
                                    && matches!(prev, Some(Token::Punct('(' | ',' | '*'))) =>
                            {
                                bind(param, Some(line));
                            }
                            _ => {}
                        }
                        prev = Some(token);
                    }
                }
            }
            [Token::Ident(kw), rest @ ..] if kw == "for" => {
                for token in rest {
                    match token {
                        Token::Ident(word) if word == "in" => break,
                        Token::Ident(name) => bind(name, scope),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        for (pos, token) in statement.iter().enumerate() {
            if let Token::Ident(name) = token {
                let after_as =
                    pos > 0 && matches!(&statement[pos - 1], Token::Ident(kw) if kw == "as");
                let walrus = statement.get(pos + 1) == Some(&Token::Punct(':'))
                    && statement.get(pos + 2) == Some(&Token::Punct('='));
                if after_as || walrus {
                    bind(name, scope);
                }
            }
        }
        for name in assignment_targets(statement) {
            bind(name, scope);
        }
    }
    bindings
}

fn python_path_literals(source: &str) -> Vec<PathLiteral> {
    let (tokens, token_lines) = python_tokens_with_lines(source);
    let helpers = python_runner_helpers(source);
    let imported = python_imported_runners(source);
    let scopes = PythonScopes::read(source, &tokens, &token_lines);
    let line_of = |token: usize| token_lines.get(token).copied().unwrap_or(0);
    let is_runner = |name: &str| {
        PYTHON_RUNNERS.contains(&name)
            || helpers.iter().any(|helper| helper == name)
            || imported.iter().any(|bound| bound == name)
    };
    let mut statements: Vec<(usize, usize)> = Vec::new();
    let mut start = 0;
    while start < tokens.len() {
        let end = statement_end(&tokens, start);
        statements.push((start, end.min(tokens.len())));
        start = end + 1;
    }
    let statement_of = |token: usize| {
        statements
            .iter()
            .copied()
            .find(|&(from, to)| from <= token && token < to)
            .unwrap_or((token, token + 1))
    };
    let bindings = python_bindings(&tokens, &statements, &token_lines, &scopes);
    // The binding statement a read of `name` at `use_at` sees. In its own
    // function (or an enclosing one) that is the latest binding written
    // before the read; a function reading a module-level name runs after the
    // whole module body, so it sees the module's last binding. A function
    // that binds the name anywhere shadows every outer binding.
    let reaching = |name: &str, use_at: usize| -> Option<usize> {
        let chain = scopes.chain(line_of(use_at));
        let own = chain[0];
        for scope in chain {
            let mut defs = bindings
                .iter()
                .filter(|binding| binding.name == name && binding.scope == scope)
                .peekable();
            if defs.peek().is_none() {
                continue;
            }
            return if scope.is_none() && own.is_some() {
                defs.map(|binding| binding.from).max()
            } else {
                defs.filter(|binding| binding.to <= use_at)
                    .map(|binding| binding.from)
                    .max()
            };
        }
        None
    };
    // The variable bound by the statement at `def_from` runs where a read
    // that sees that binding is what a runner executes or a loader loads.
    let variable_runs = |name: &str, def_from: usize| {
        statements.iter().any(|&(from, to)| {
            // A `def` header names its parameters; it reads nothing.
            let header = matches!(
                tokens.get(from),
                Some(Token::Ident(kw)) if matches!(kw.as_str(), "def" | "async" | "class")
            );
            !header
                && (from..to).any(|idx| {
                    matches!(&tokens[idx], Token::Ident(used) if used == name)
                        && (idx == 0 || tokens[idx - 1] != Token::Punct('.'))
                        && !matches!(
                            tokens.get(idx + 1),
                            Some(Token::Punct('.' | '[' | '(' | '='))
                        )
                        && matches!(
                            reach(&tokens, from, idx, &is_runner),
                            Reach::Runs | Reach::Loads
                        )
                        && reaching(name, idx) == Some(def_from)
                })
        })
    };
    let mut literals = Vec::new();
    // Callee of each open parenthesis, so arguments of `os.path.join(…)` can
    // be chained like `/` joins.
    let mut calls: Vec<Option<String>> = Vec::new();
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
                        let (from, to) = statement_of(i);
                        let statement = &tokens[from..to];
                        let place = reach(&tokens, from, i, &is_runner);
                        // `NAME = <path>`: the path runs where NAME is read
                        // to run, as long as that read sees this binding.
                        let run = match place {
                            Reach::Runs | Reach::Loads => true,
                            Reach::Value(top) => {
                                simple_assignment(statement).is_some_and(|(name, value_offset)| {
                                    let value_start = from + value_offset;
                                    is_single_value(&tokens[value_start..to])
                                        && command_text_runs_the_path(&tokens, value_start, top)
                                        && variable_runs(name, from)
                                })
                            }
                            Reach::Elsewhere => false,
                        };
                        literals.push(PathLiteral {
                            path,
                            has_dir,
                            loaded: place == Reach::Loads,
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
    // Each literal, with the assignment that bound it to a variable.
    let mut found: Vec<(PathLiteral, Option<usize>)> = Vec::new();
    // Every assignment in order, by variable; the latest one is what a later
    // read sees.
    let mut assigned: Vec<String> = Vec::new();
    let mut latest: HashMap<String, usize> = HashMap::new();
    // Reads in run position (`"$X" args`, `bash "$X"`) and the assignment
    // each one sees, `None` before any.
    let mut run_reads: Vec<(String, Option<usize>)> = Vec::new();
    // Heredocs opened and not yet closed, in order: (delimiter, `<<-`).
    let mut heredocs: std::collections::VecDeque<(String, bool)> = Default::default();
    for line in source.lines() {
        // A heredoc body is input to a command, not a command: what it spells
        // is data, so nothing in it runs.
        let data = if let Some((delimiter, strip_tabs)) = heredocs.front() {
            let body_line = if *strip_tabs {
                line.trim_start_matches('\t')
            } else {
                line
            };
            if body_line == delimiter {
                heredocs.pop_front();
                continue;
            }
            true
        } else {
            false
        };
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
            let assignment = (!data && !command_seen)
                .then(|| shell_assignment(&word))
                .flatten();
            let (value, binding) = match &assignment {
                Some((name, value)) => {
                    let id = assigned.len();
                    assigned.push(name.clone());
                    latest.insert(name.clone(), id);
                    (value.as_str(), Some(id))
                }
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
            let run_position =
                !data && assignment.is_none() && !prefix && (!command_seen || interpreter);
            if run_position && let Some(name) = shell_variable_use(value) {
                run_reads.push((name.to_string(), latest.get(name).copied()));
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
                    binding,
                ));
            }
        }
        if !data {
            heredocs.extend(heredoc_delimiters(line));
        }
    }
    // A read seen before any assignment (a function defined above the
    // variable) sees the variable's only assignment, if it has just one;
    // with several, which one it sees is unknown.
    let sees = |name: &str, seen: Option<usize>, id: usize| match seen {
        Some(seen) => seen == id,
        None => assigned.iter().filter(|bound| *bound == name).count() == 1,
    };
    found
        .into_iter()
        .map(|(mut literal, binding)| {
            if let Some(id) = binding
                && run_reads
                    .iter()
                    .any(|(name, seen)| *name == assigned[id] && sees(name, *seen, id))
            {
                literal.run = true;
            }
            literal
        })
        .collect()
}

/// The heredocs a shell line opens, in order: each delimiter word (quotes
/// removed) and whether it is `<<-` (leading tabs stripped from the body).
/// `<<<` is a here-string, and `<<` inside `(( … ))` is a shift.
fn heredoc_delimiters(line: &str) -> Vec<(String, bool)> {
    let bytes = line.as_bytes();
    let mut delimiters = Vec::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut arithmetic = 0usize;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            in_single = b != b'\'';
            i += 1;
            continue;
        }
        if in_double {
            match b {
                b'\\' => i += 1,
                b'"' => in_double = false,
                _ => {}
            }
            i += 1;
            continue;
        }
        match b {
            b'\\' => i += 1,
            b'\'' => in_single = true,
            b'"' => in_double = true,
            b'#' if i == 0 || bytes[i - 1].is_ascii_whitespace() => break,
            b'(' if bytes.get(i + 1) == Some(&b'(') => {
                arithmetic += 1;
                i += 1;
            }
            b')' if bytes.get(i + 1) == Some(&b')') && arithmetic > 0 => {
                arithmetic -= 1;
                i += 1;
            }
            b'<' if arithmetic == 0
                && bytes.get(i + 1) == Some(&b'<')
                && bytes.get(i + 2) != Some(&b'<')
                && (i == 0 || bytes[i - 1] != b'<') =>
            {
                let after = &line[i + 2..];
                let (strip_tabs, after) = match after.strip_prefix('-') {
                    Some(after) => (true, after),
                    None => (false, after),
                };
                if let Some((word, remainder)) =
                    super::coverage::parse_shell_word(after.trim_start_matches([' ', '\t']))
                {
                    delimiters.push((word, strip_tabs));
                    i = line.len() - remainder.len();
                    continue;
                }
                i += 1;
            }
            _ => {}
        }
        i += 1;
    }
    delimiters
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
    fn only_imported_names_that_start_a_process_are_runners() {
        // `CompletedProcess` comes from `subprocess` but only holds a result.
        assert_eq!(
            pair(
                "scripts/deploy.sh",
                "tests/test_manifest.py",
                "from subprocess import CompletedProcess\n\ndef test_result():\n    result = CompletedProcess(\"scripts/deploy.sh\", 0)\n    assert result.returncode == 0\n"
            ),
            Some(CoverageMatchTier::Low)
        );
        assert_eq!(
            pair(
                "scripts/deploy.sh",
                "tests/test_manifest.py",
                "from subprocess import run as run_process\n\ndef test_deploy():\n    run_process([\"bash\", \"scripts/deploy.sh\"], check=True)\n"
            ),
            Some(CoverageMatchTier::Medium)
        );
    }

    #[test]
    fn a_loader_loads_only_its_file_path_argument() {
        let test = "import runpy\n\ndef test_driver():\n    runpy.run_path(\"scripts/driver.py\", run_name=\"scripts/deploy.py\")\n";
        assert_eq!(
            pair("scripts/deploy.py", "tests/test_driver.py", test),
            Some(CoverageMatchTier::Low)
        );
        assert_eq!(
            pair("scripts/driver.py", "tests/test_driver.py", test),
            Some(CoverageMatchTier::Medium)
        );
        // The module name of `spec_from_file_location` is not its file.
        assert_eq!(
            pair(
                "scripts/deploy.py",
                "tests/test_driver.py",
                "SPEC = importlib.util.spec_from_file_location(\"scripts/deploy.py\", OTHER)\n"
            ),
            Some(CoverageMatchTier::Low)
        );
        // By keyword, a bare file name on a computed base still loads.
        assert_eq!(
            pair(
                "scripts/event-router.py",
                "scripts/tests/test_router.py",
                "SPEC = importlib.util.spec_from_file_location(name=\"router\", location=BASE / \"event-router.py\")\n"
            ),
            Some(CoverageMatchTier::Medium)
        );
    }

    #[test]
    fn a_list_runs_only_as_a_runners_command_argument() {
        // Expected data compared with a runner's output is not an argv.
        let expected = "import subprocess\n\ndef test_listed():\n    assert subprocess.run(\n        [\"git\", \"ls-files\"], capture_output=True, text=True\n    ).stdout.splitlines() == [\"scripts/deploy.sh\"]\n";
        assert_eq!(
            pair("scripts/deploy.sh", "tests/test_manifest.py", expected),
            Some(CoverageMatchTier::Low)
        );
        for (test, tier) in [
            // An argv built first and run through the variable.
            (
                "import subprocess\nCMD = [\"bash\", \"scripts/deploy.sh\"]\nsubprocess.run(CMD, check=True)\n",
                CoverageMatchTier::Medium,
            ),
            (
                "import subprocess\nCMD = [\"git\", \"add\", \"scripts/deploy.sh\"]\nsubprocess.run(CMD, check=True)\n",
                CoverageMatchTier::Low,
            ),
            // A tuple argv, a one-item argv with arguments after the script,
            // and the argv as `args=`.
            (
                "import subprocess\nsubprocess.run((\"bash\", \"scripts/deploy.sh\"))\n",
                CoverageMatchTier::Medium,
            ),
            (
                "import subprocess\nsubprocess.run([\"scripts/deploy.sh\", \"--dry-run\"])\n",
                CoverageMatchTier::Medium,
            ),
            (
                "import subprocess\nsubprocess.run(args=[\"bash\", \"scripts/deploy.sh\"])\n",
                CoverageMatchTier::Medium,
            ),
            // A list inside another call, or indexed, is not the argv.
            (
                "import subprocess\nsubprocess.run(sorted([\"scripts/deploy.sh\"]))\n",
                CoverageMatchTier::Low,
            ),
            (
                "import subprocess\nsubprocess.run(PATHS[\"scripts/deploy.sh\"])\n",
                CoverageMatchTier::Low,
            ),
            // An interpreter that takes the path as data after its own flag.
            (
                "import subprocess\nsubprocess.run([\"python3\", \"-m\", \"scripts/deploy.sh\"])\n",
                CoverageMatchTier::Low,
            ),
        ] {
            assert_eq!(
                pair("scripts/deploy.sh", "tests/test_manifest.py", test),
                Some(tier),
                "{test}"
            );
        }
    }

    #[test]
    fn a_variable_runs_only_with_the_binding_that_reaches_the_runner() {
        for (test, tier) in [
            // Reassigned before the run: the test runs the other file.
            (
                "import subprocess\n\ndef test_a():\n    script = ROOT / \"scripts\" / \"deploy.sh\"\n    script = ROOT / \"fixtures\" / \"other.sh\"\n    subprocess.run([script])\n",
                CoverageMatchTier::Low,
            ),
            // Reassigned only after the run.
            (
                "import subprocess\n\ndef test_a():\n    script = ROOT / \"scripts\" / \"deploy.sh\"\n    subprocess.run([script])\n    script = ROOT / \"fixtures\" / \"other.sh\"\n",
                CoverageMatchTier::Medium,
            ),
            // A module constant shadowed by a local of the same name.
            (
                "import subprocess\nSCRIPT = ROOT / \"scripts\" / \"deploy.sh\"\n\ndef test_a():\n    SCRIPT = make_script()\n    subprocess.run([SCRIPT])\n",
                CoverageMatchTier::Low,
            ),
            // ... or by a parameter, or a loop variable.
            (
                "import subprocess\nscript = ROOT / \"scripts\" / \"deploy.sh\"\n\ndef test_a(script):\n    subprocess.run([script])\n",
                CoverageMatchTier::Low,
            ),
            (
                "import subprocess\nscript = ROOT / \"scripts\" / \"deploy.sh\"\n\ndef test_a():\n    for script in fixtures():\n        subprocess.run([script])\n",
                CoverageMatchTier::Low,
            ),
            // A module constant re-bound later in the module: functions run
            // after the module body and see the last binding.
            (
                "import subprocess\nSCRIPT = ROOT / \"scripts\" / \"deploy.sh\"\n\ndef test_a():\n    subprocess.run([SCRIPT])\n\nSCRIPT = ROOT / \"fixtures\" / \"other.sh\"\n",
                CoverageMatchTier::Low,
            ),
            // A nested function reads its enclosing function's variable.
            (
                "import subprocess\n\ndef test_a():\n    script = ROOT / \"scripts\" / \"deploy.sh\"\n    def go():\n        subprocess.run([script])\n    go()\n",
                CoverageMatchTier::Medium,
            ),
            (
                "import subprocess\n\ndef test_a():\n    script = ROOT / \"scripts\" / \"deploy.sh\"\n    def go():\n        script = make_script()\n        subprocess.run([script])\n    go()\n",
                CoverageMatchTier::Low,
            ),
            // A dedented continuation line does not end the function.
            (
                "import subprocess\n\ndef test_a():\n    script = ROOT / \"scripts\" / \"deploy.sh\"\n    out = check(\n\"x\",\n)\n    subprocess.run([script])\n",
                CoverageMatchTier::Medium,
            ),
            // A path that is only part of the value is not what runs.
            (
                "import subprocess\n\ndef test_a():\n    script = ROOT / \"scripts\" / \"deploy.sh\" if FAST else other\n    subprocess.run([script])\n",
                CoverageMatchTier::Low,
            ),
        ] {
            assert_eq!(
                pair("scripts/deploy.sh", "tests/test_deploy.py", test),
                Some(tier),
                "{test}"
            );
        }
    }

    #[test]
    fn a_heredoc_body_is_data_not_a_command() {
        for (test, tier) in [
            (
                "@test \"writes a script\" {\n  cat > \"$BATS_TMPDIR/x\" <<'EOF'\nbash scripts/deploy.sh\nEOF\n}\n",
                CoverageMatchTier::Low,
            ),
            (
                "f() {\n\tcat <<-EOF\n\tbash scripts/deploy.sh\n\tEOF\n}\nf\n",
                CoverageMatchTier::Low,
            ),
            // Two heredocs on one line: both bodies are data.
            (
                "cat <<A; cat <<'B'\nfirst\nA\nbash scripts/deploy.sh\nB\n",
                CoverageMatchTier::Low,
            ),
            // Opened inside a command substitution.
            (
                "OUT=$(cat <<EOF\nbash scripts/deploy.sh\nEOF\n)\n",
                CoverageMatchTier::Low,
            ),
            // After the delimiter, lines are commands again.
            (
                "cat <<EOF\nnotes\nEOF\nbash scripts/deploy.sh\n",
                CoverageMatchTier::Medium,
            ),
            // A shift and a here-string open no heredoc.
            (
                "N=$((1 << 2))\nbash scripts/deploy.sh\n",
                CoverageMatchTier::Medium,
            ),
            (
                "grep x <<< \"$IN\"\nbash scripts/deploy.sh\n",
                CoverageMatchTier::Medium,
            ),
        ] {
            assert_eq!(
                pair("scripts/deploy.sh", "tests/deploy.bats", test),
                Some(tier),
                "{test}"
            );
        }
    }

    #[test]
    fn a_shell_variable_runs_only_with_the_assignment_it_sees() {
        for (test, tier) in [
            (
                "DEPLOY=\"$ROOT/scripts/deploy.sh\"\nDEPLOY=\"$ROOT/fixtures/other.sh\"\nbash \"$DEPLOY\"\n",
                CoverageMatchTier::Low,
            ),
            (
                "DEPLOY=\"$ROOT/scripts/deploy.sh\"\nbash \"$DEPLOY\"\nDEPLOY=\"$ROOT/fixtures/other.sh\"\n",
                CoverageMatchTier::Medium,
            ),
            // A function defined above its only assignment.
            (
                "go() {\n  bash \"$DEPLOY\"\n}\nDEPLOY=\"$ROOT/scripts/deploy.sh\"\ngo\n",
                CoverageMatchTier::Medium,
            ),
        ] {
            assert_eq!(
                pair("scripts/deploy.sh", "tests/deploy-test.sh", test),
                Some(tier),
                "{test}"
            );
        }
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
