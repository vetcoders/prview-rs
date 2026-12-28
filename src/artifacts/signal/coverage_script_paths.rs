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
//! (`run_path(path, run_name=…)` loads `path`). Module signatures are tied
//! to their receivers and imports. A local helper supplies evidence only for
//! the parameters that reach a runner, directly or through other helpers.
//! A list that is no runner's argument (`assert … == ["scripts/deploy.sh"]`)
//! runs nothing, and `subprocess.run(["git", "add", path])` runs git.
//!
//! A variable counts where a read that sees its binding is what a runner
//! executes: in the binding's own function the latest binding before the
//! read, in a nested function the enclosing function's, and for a function
//! reading a module-level name the module's last binding. A reassignment, a
//! parameter, a loop variable or a local of the same name stops the earlier
//! value. A shell variable likewise runs only through the assignment its read
//! sees. Not followed, so those pairs stay `Low`: a pytest fixture or
//! parametrize argument that carries the path, and dynamic forwarding through
//! arbitrary object attributes or computed parameter values.
//!
//! A string that is merely equal to a file name, with no path join at all, is
//! no evidence: tests assert on file names in output all the time.

use super::coverage::CoverageMatchTier;
use crate::git::FileChange;
use std::collections::{HashMap, HashSet};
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

/// Parsed script-test paths for one coverage computation. The full test set
/// is analyzed on the first script lookup only, and parsed literals are
/// reused while resolving each source independently.
pub(super) struct ScriptPathTestCache<'file, 'input> {
    test_files: &'input [&'file FileChange],
    test_contents: &'input HashMap<String, String>,
    parsed: Option<Vec<(&'file FileChange, Vec<PathLiteral>)>>,
}

impl<'file, 'input> ScriptPathTestCache<'file, 'input> {
    pub(super) fn new(
        test_files: &'input [&'file FileChange],
        test_contents: &'input HashMap<String, String>,
    ) -> Self {
        Self {
            test_files,
            test_contents,
            parsed: None,
        }
    }

    /// Find a changed test whose explicit path literals resolve to `source`.
    /// The strongest link wins; among equals, the first test in diff order.
    pub(super) fn find(
        &mut self,
        source: &FileChange,
    ) -> Option<(&'file FileChange, CoverageMatchTier)> {
        if !is_script_source(&source.path) {
            return None;
        }
        let test_files = self.test_files;
        let test_contents = self.test_contents;
        let parsed = self.parsed.get_or_insert_with(|| {
            let mut seen = HashSet::new();
            test_files
                .iter()
                .copied()
                .filter_map(|test| {
                    if !seen.insert(test.path.as_str()) {
                        return None;
                    }
                    let content = test_contents.get(&test.path)?;
                    let literals = if has_extension(&test.path, PYTHON_TEST_EXTENSIONS) {
                        python_path_literals(content)
                    } else if has_extension(&test.path, SHELL_TEST_EXTENSIONS) {
                        shell_path_literals(content)
                    } else {
                        return None;
                    };
                    // Empty results are resolved too, but have no candidates
                    // to retain or revisit for later sources.
                    (!literals.is_empty()).then_some((test, literals))
                })
                .collect()
        });
        let mut best: Option<(&'file FileChange, CoverageMatchTier)> = None;
        for (test, literals) in parsed.iter() {
            let tier = literals
                .iter()
                .filter(|literal| resolves_to(&test.path, &literal.path, &source.path))
                .filter_map(PathLiteral::tier)
                .min();
            if let Some(tier) = tier
                && best.is_none_or(|(_, current)| tier < current)
            {
                best = Some((*test, tier));
            }
        }
        best
    }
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
/// too — a path written there is prose, not something the test runs. Each
/// token comes with the 0-based source line it starts on.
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

/// The imported symbol determines the execution signature, even when it is
/// bound under a different name.
#[derive(Clone, Copy)]
enum PythonRunner {
    Process,
    Loader {
        position: usize,
        keyword: &'static str,
    },
}

fn named_runner(name: &str) -> Option<PythonRunner> {
    if let Some(&(_, position, keyword)) =
        PATH_LOADERS.iter().find(|(loader, _, _)| *loader == name)
    {
        return Some(PythonRunner::Loader { position, keyword });
    }
    (name != "subprocess" && PYTHON_RUNNERS.contains(&name)).then_some(PythonRunner::Process)
}

/// Imported constructors and symbols from other modules still bind their
/// local name, but they are not runners.
fn imported_runner(module: &str, name: &str) -> Option<PythonRunner> {
    match module {
        "subprocess" => SUBPROCESS_RUNNING_CALLS
            .contains(&name)
            .then_some(PythonRunner::Process),
        "os" if matches!(
            name,
            "system"
                | "execv"
                | "execve"
                | "execvp"
                | "execvpe"
                | "execl"
                | "execle"
                | "execlp"
                | "spawnv"
                | "spawnl"
        ) =>
        {
            named_runner(name)
        }
        "asyncio" if matches!(name, "create_subprocess_exec" | "create_subprocess_shell") => {
            named_runner(name)
        }
        "runpy" if name == "run_path" => named_runner(name),
        "importlib.util" if name == "spec_from_file_location" => named_runner(name),
        "importlib.machinery" if name == "SourceFileLoader" => named_runner(name),
        "imp" if name == "load_source" => named_runner(name),
        _ => None,
    }
}

/// Import identities are retained for both callable aliases and module
/// receivers. An unknown import still binds its local name.
struct ImportedName<'a> {
    name: &'a str,
    runner: Option<PythonRunner>,
    module: Option<String>,
}

fn known_module(name: &str) -> bool {
    matches!(
        name,
        "subprocess"
            | "os"
            | "asyncio"
            | "runpy"
            | "importlib"
            | "importlib.util"
            | "importlib.machinery"
            | "imp"
    )
}

fn dotted_name(tokens: &[Token]) -> String {
    tokens
        .iter()
        .filter_map(|token| match token {
            Token::Ident(name) => Some(name.as_str()),
            Token::Punct('.') => Some("."),
            _ => None,
        })
        .collect()
}

fn python_imports(statement: &[Token]) -> Vec<ImportedName<'_>> {
    let (module, import_at) = match statement.first() {
        Some(Token::Ident(word)) if word == "import" => (None, 0),
        Some(Token::Ident(word)) if word == "from" => {
            let Some(import_at) = statement
                .iter()
                .position(|token| matches!(token, Token::Ident(word) if word == "import"))
            else {
                return Vec::new();
            };
            (Some(dotted_name(&statement[1..import_at])), import_at)
        }
        _ => return Vec::new(),
    };
    let mut names = Vec::new();
    for item in statement[import_at + 1..].split(|token| *token == Token::Punct(',')) {
        let Some(name) = item.iter().find_map(|token| match token {
            Token::Ident(name) => Some(name.as_str()),
            _ => None,
        }) else {
            continue;
        };
        let alias_at = item
            .iter()
            .position(|token| matches!(token, Token::Ident(word) if word == "as"));
        let alias = alias_at.and_then(|at| match item.get(at + 1) {
            Some(Token::Ident(name)) => Some(name.as_str()),
            _ => None,
        });
        let bound = alias.unwrap_or(name);
        let (runner, imported_module) = match module.as_deref() {
            Some(module) => (imported_runner(module, name), format!("{module}.{name}")),
            None => {
                let module = if alias.is_some() {
                    dotted_name(&item[..alias_at.unwrap_or(item.len())])
                } else {
                    name.to_owned()
                };
                (None, module)
            }
        };
        let module = known_module(&imported_module).then_some(imported_module);
        names.push(ImportedName {
            name: bound,
            runner,
            module,
        });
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
    /// For each source line, the innermost class (by its `class` line) whose
    /// body holds it, through any methods: where `self.NAME` is looked up.
    class_of_line: Vec<Option<usize>>,
    /// For each source line directly in a class body, that class: an
    /// assignment there is a class attribute.
    class_body_of_line: Vec<Option<usize>>,
    /// Classes by name, for `ClassName.NAME`.
    class_names: HashMap<String, usize>,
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
        // (indent, header line, is a class)
        let mut stack: Vec<(usize, usize, bool)> = Vec::new();
        let innermost = |stack: &[(usize, usize, bool)], class: bool| {
            stack
                .iter()
                .rev()
                .find(|&&(_, _, is_class)| is_class == class)
                .map(|&(_, line, _)| line)
        };
        let mut of_line = Vec::new();
        let mut class_of_line = Vec::new();
        let mut class_body_of_line = Vec::new();
        let mut parent = HashMap::new();
        let mut class_names = HashMap::new();
        for (idx, line) in source.lines().enumerate() {
            let trimmed = line.trim_start();
            let opens_line =
                !(trimmed.is_empty() || trimmed.starts_with('#') || !logical_start[idx]);
            if opens_line {
                let indent = line.len() - trimmed.len();
                while stack
                    .last()
                    .is_some_and(|&(header_indent, _, _)| header_indent >= indent)
                {
                    stack.pop();
                }
            }
            of_line.push(innermost(&stack, false));
            class_of_line.push(innermost(&stack, true));
            class_body_of_line.push(
                stack
                    .last()
                    .filter(|&&(_, _, is_class)| is_class)
                    .map(|&(_, line, _)| line),
            );
            if !opens_line {
                continue;
            }
            let indent = line.len() - trimmed.len();
            if trimmed.starts_with("def ") || trimmed.starts_with("async def ") {
                parent.insert(idx, innermost(&stack, false));
                stack.push((indent, idx, false));
            } else if let Some(rest) = trimmed.strip_prefix("class ") {
                let name: String = rest
                    .chars()
                    .take_while(|c| c.is_alphanumeric() || *c == '_')
                    .collect();
                class_names.insert(name, idx);
                stack.push((indent, idx, true));
            }
        }
        Self {
            of_line,
            parent,
            class_of_line,
            class_body_of_line,
            class_names,
        }
    }

    fn of(&self, line: usize) -> Option<usize> {
        self.of_line.get(line).copied().flatten()
    }

    fn class_for_owner(&self, owner: &str, line: usize) -> Option<usize> {
        if matches!(owner, "self" | "cls") {
            self.class_of_line.get(line).copied().flatten()
        } else {
            self.class_names.get(owner).copied()
        }
    }

    /// The scopes a name read in `scope` is looked up in, innermost first,
    /// ending at module level (`None`).
    fn chain_from(&self, mut scope: Option<usize>) -> Vec<Option<usize>> {
        let mut chain = Vec::new();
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
    if arg_start > k {
        return false;
    }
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
    let mut program = "";
    for word in text.split_whitespace() {
        if word.starts_with('-') {
            if stops_execution(program, word) {
                return false;
            }
            continue;
        }
        let name = word.rsplit('/').next().unwrap_or(word);
        if !(SHELL_INTERPRETERS.contains(&name) || name == "env") {
            return false;
        }
        program = word;
    }
    true
}

/// The innermost bracket enclosing a token: where it opens, how many
/// top-level commas stand between the opener and the token, and where the
/// token's argument starts (after the last of those commas, past line
/// breaks).
#[derive(Debug, Clone, Copy)]
struct Enclosing {
    open: usize,
    commas: usize,
    arg_start: usize,
}

/// [`Enclosing`] for every token, in one pass: walking outward from a token
/// is then one step per bracket, not a rescan of the statement.
fn enclosing_brackets(tokens: &[Token]) -> Vec<Option<Enclosing>> {
    let mut stack: Vec<Enclosing> = Vec::new();
    let mut out = Vec::with_capacity(tokens.len());
    for (idx, token) in tokens.iter().enumerate() {
        out.push(stack.last().copied());
        match token {
            Token::Punct('(' | '[' | '{') => stack.push(Enclosing {
                open: idx,
                commas: 0,
                arg_start: idx + 1,
            }),
            Token::Punct(')' | ']' | '}') => {
                stack.pop();
            }
            Token::Punct(',') => {
                if let Some(top) = stack.last_mut() {
                    top.commas += 1;
                    top.arg_start = idx + 1;
                }
            }
            Token::Newline => {
                if let Some(top) = stack.last_mut()
                    && top.arg_start == idx
                {
                    top.arg_start = idx + 1;
                }
            }
            _ => {}
        }
    }
    out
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
    let mut first = tokens[open + 1..k]
        .iter()
        .filter(|token| **token != Token::Newline);
    let known = match first.next() {
        Some(Token::Str(Some(text))) => {
            let program = text.rsplit('/').next().unwrap_or(text);
            PYTHON_INTERPRETER_WORDS.contains(&program)
        }
        Some(Token::Ident(name)) if name == "sys" => {
            first.next() == Some(&Token::Punct('.'))
                && matches!(first.next(), Some(Token::Ident(name)) if name == "executable")
        }
        _ => false,
    };
    known && first.next() == Some(&Token::Punct(','))
}

/// A process call can select another program with `executable=`. Index
/// that keyword's owning call once, so every path and variable read agrees.
fn executable_overrides(tokens: &[Token], enclosing: &[Option<Enclosing>]) -> HashSet<usize> {
    let mut overrides = HashSet::new();
    for (idx, token) in tokens.iter().enumerate() {
        if !matches!(token, Token::Ident(name) if name == "executable")
            || keyword_of(tokens, idx) != Some("executable")
        {
            continue;
        }
        let Some(bracket) = enclosing[idx] else {
            continue;
        };
        if bracket.arg_start != idx || tokens[bracket.open] != Token::Punct('(') {
            continue;
        }
        let value = next_code_index(tokens, idx + 2);
        let default = value.is_some_and(|at| {
            matches!(&tokens[at], Token::Ident(name) if name == "None")
                && next_code_index(tokens, at + 1)
                    .is_some_and(|next| matches!(tokens[next], Token::Punct(',' | ')')))
        });
        if !default {
            overrides.insert(bracket.open);
        }
    }
    overrides
}

/// Where the expression at a token ends up, read outward through the brackets
/// enclosing it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reach {
    /// A runner executes it: the command a process call starts.
    Runs,
    /// A by-path loader loads it: the loader's file-path argument.
    Loads,
    /// The argument is passed to this helper parameter. Resolved by the
    /// parameter-flow graph before classifying script literals.
    Parameter(usize),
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
    enclosing: &[Option<Enclosing>],
    statement_start: usize,
    mut k: usize,
    argument_at: &dyn Fn(usize, usize, usize, usize) -> Option<Reach>,
) -> Reach {
    loop {
        count_work(1);
        let Some(Enclosing {
            open,
            commas,
            arg_start,
        }) = enclosing
            .get(k)
            .copied()
            .flatten()
            .filter(|bracket| bracket.open >= statement_start)
        else {
            return Reach::Value(k);
        };
        let Token::Punct(kind) = tokens[open] else {
            return Reach::Elsewhere;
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
                Some(name) => {
                    if let Some(place) = argument_at(open, arg_start, commas, k) {
                        return place;
                    }
                    if PATH_WRAPPERS.contains(&name) {
                        k = open - 1;
                        continue;
                    }
                    return Reach::Elsewhere;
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
            let command = match commas {
                0 => true,
                1 => first_item_runs_scripts(tokens, open, k),
                _ => false,
            };
            if !command || !command_text_runs_the_path(tokens, arg_start, k) {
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
    if PYTHON_KEYWORDS.contains(&name.as_str()) || name == "class" || name == "def" {
        return None;
    }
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

/// A direct write to an existing object's item or attribute can invalidate
/// an earlier path without rebinding the name: `CMD[0] = other` or
/// `self.SCRIPT = other`. Return its name and, for an attribute, its owner.
fn mutation_target(statement: &[Token]) -> Option<(&str, Option<&str>)> {
    let Token::Ident(first) = statement.first()? else {
        return None;
    };
    let (name, owner, mut end) = match statement.get(1..) {
        Some([Token::Punct('.'), Token::Ident(name), ..]) => {
            (name.as_str(), Some(first.as_str()), 3)
        }
        Some([Token::Punct('['), ..]) => (first.as_str(), None, 1),
        _ => return None,
    };
    if statement.get(end) == Some(&Token::Punct('[')) {
        let mut depth = 1;
        let close = statement[end + 1..].iter().position(|token| {
            match token {
                Token::Punct('[') => depth += 1,
                Token::Punct(']') => depth -= 1,
                _ => {}
            }
            depth == 0
        })?;
        end += close + 2;
    }
    // Also recognize augmented assignments. In particular, a comparison
    // against an item or attribute must not be mistaken for a write.
    let mut operator = end;
    while matches!(
        statement.get(operator),
        Some(Token::Punct(
            '+' | '-' | '*' | '/' | '%' | '@' | '&' | '|' | '^' | '<' | '>'
        ))
    ) {
        operator += 1;
    }
    let comparison =
        operator == end + 1 && matches!(statement.get(end), Some(Token::Punct('<' | '>')));
    let assigns = operator <= end + 2
        && !comparison
        && statement.get(operator) == Some(&Token::Punct('='))
        && statement.get(operator + 1) != Some(&Token::Punct('='));
    assigns.then_some((name, owner))
}

/// A name in a scope (a function's `def` line, `None` at module level).
type BindingKey<'a> = (&'a str, Option<usize>);

/// Name, owning class (if any), and lexical scope of a mutation.
type MutationKey<'a> = (&'a str, Option<usize>, Option<usize>);

/// A statement binding `name` in `scope` (a function's `def` line, or `None`
/// for module level).
struct Binding {
    name: String,
    scope: Option<usize>,
    /// The binding statement's token range.
    from: usize,
    to: usize,
    runner: Option<PythonRunner>,
    module: Option<String>,
    parameter: Option<usize>,
}

/// Every name binding in a test file: assignments, `for` targets, `as`
/// targets, `:=`, imported names, `def`/`class` names and function parameters.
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
        let imported = python_imports(statement);
        if !imported.is_empty() {
            bindings.extend(imported.into_iter().map(|import| Binding {
                name: import.name.to_owned(),
                scope,
                from,
                to,
                runner: import.runner,
                module: import.module,
                parameter: None,
            }));
            continue;
        }
        let mut bind = |name: &str, scope: Option<usize>, parameter: Option<usize>, end: usize| {
            bindings.push(Binding {
                name: name.to_string(),
                scope,
                from,
                to: end,
                runner: None,
                module: None,
                parameter,
            });
        };
        let header = match statement {
            [Token::Ident(kw), rest @ ..] if kw == "async" => rest,
            _ => statement,
        };
        match header {
            [Token::Ident(kw), Token::Ident(name), ..] if kw == "def" || kw == "class" => {
                bind(name, scope, None, to);
                if kw == "def" {
                    let end = def_header_end(statement).map_or(to, |colon| from + colon + 1);
                    for parameter in python_parameters(statement, from) {
                        bind(parameter.name, Some(line), Some(parameter.id), end);
                    }
                }
            }
            [Token::Ident(kw), rest @ ..] if kw == "for" => {
                for token in rest {
                    match token {
                        Token::Ident(word) if word == "in" => break,
                        Token::Ident(name) => bind(name, scope, None, to),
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
                    bind(name, scope, None, to);
                }
            }
        }
        for name in assignment_targets(statement) {
            bind(name, scope, None, to);
        }
    }
    bindings
}

// Counts analysis steps, so tests can bound the work a file costs without
// timing it. Compiled out of release code.
#[cfg(test)]
thread_local! {
    static WORK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static PARSE_COUNTS: std::cell::Cell<[usize; 2]> = const { std::cell::Cell::new([0; 2]) };
}

/// Count actual Python and shell analyses for one coverage computation.
#[cfg(test)]
pub(super) fn with_script_parse_counts<T>(run: impl FnOnce() -> T) -> (T, [usize; 2]) {
    let previous = PARSE_COUNTS.with(|counts| counts.replace([0; 2]));
    let result = run();
    let counts = PARSE_COUNTS.with(|counts| counts.replace(previous));
    (result, counts)
}

#[cfg(test)]
fn count_script_parse(language: usize) {
    PARSE_COUNTS.with(|counts| {
        let mut current = counts.get();
        current[language] += 1;
        counts.set(current);
    });
}

#[inline]
fn count_work(steps: usize) {
    #[cfg(test)]
    WORK.with(|work| work.set(work.get() + steps));
    #[cfg(not(test))]
    let _ = steps;
}

/// For a `def` statement, the index in it of the colon that ends the header:
/// what follows on the same line is the body of a one-line function.
fn def_header_end(statement: &[Token]) -> Option<usize> {
    let def_at = match statement {
        [Token::Ident(kw), ..] if kw == "def" => 0,
        [Token::Ident(kw), Token::Ident(def), ..] if kw == "async" && def == "def" => 1,
        _ => return None,
    };
    let mut depth = 0i32;
    for (pos, token) in statement.iter().enumerate().skip(def_at) {
        match token {
            Token::Punct('(' | '[' | '{') => depth += 1,
            Token::Punct(')' | ']' | '}') => depth -= 1,
            Token::Punct(':') if depth == 0 => return Some(pos),
            _ => {}
        }
    }
    None
}

/// A named parameter and the call positions that can supply it. The token
/// index is its identity, including when another function uses the same name.
struct Parameter<'a> {
    name: &'a str,
    id: usize,
    position: Option<usize>,
    keyword: bool,
}

fn python_parameters(statement: &[Token], from: usize) -> Vec<Parameter<'_>> {
    let Some(header_end) = def_header_end(statement) else {
        return Vec::new();
    };
    let Some(open) = statement[..header_end]
        .iter()
        .position(|token| *token == Token::Punct('('))
    else {
        return Vec::new();
    };
    let mut params: Vec<Parameter<'_>> = Vec::new();
    let mut depth = 0;
    let mut start = open + 1;
    let mut position = 0;
    let mut keyword_only = false;
    for (i, token) in statement.iter().enumerate().take(header_end).skip(start) {
        if depth == 0 && matches!(token, Token::Punct(',' | ')')) {
            let item = &statement[start..i];
            let mut first = item
                .iter()
                .enumerate()
                .filter(|(_, t)| **t != Token::Newline);
            let variadic = matches!(first.clone().next(), Some((_, Token::Punct('*'))));
            if variadic {
                keyword_only = true;
                first.next();
                if matches!(first.clone().next(), Some((_, Token::Punct('*')))) {
                    first.next();
                }
            }
            match first.next() {
                Some((_, Token::Punct('/'))) => {
                    for param in &mut params {
                        param.keyword = false;
                    }
                }
                Some((offset, Token::Ident(name))) => {
                    let positional = (!keyword_only).then_some(position);
                    if positional.is_some() {
                        position += 1;
                    }
                    params.push(Parameter {
                        name,
                        id: from + start + offset,
                        position: positional,
                        keyword: !variadic,
                    });
                }
                _ => {}
            }
            if *token == Token::Punct(')') {
                break;
            }
            start = i + 1;
        } else {
            match token {
                Token::Punct('(' | '[' | '{') => depth += 1,
                Token::Punct(')' | ']' | '}') => depth -= 1,
                _ => {}
            }
        }
    }
    params
}

/// Methods of a path that return the same file: `SCRIPT.resolve()` still
/// names the script.
const PATH_METHODS: &[&str] = &["resolve", "absolute", "as_posix", "expanduser"];

fn reads_path_value(tokens: &[Token], idx: usize) -> bool {
    let mut next = idx + 1;
    while tokens.get(next) == Some(&Token::Punct('.'))
        && matches!(tokens.get(next + 1), Some(Token::Ident(method)) if PATH_METHODS.contains(&method.as_str()))
        && tokens.get(next + 2) == Some(&Token::Punct('('))
        && tokens.get(next + 3) == Some(&Token::Punct(')'))
    {
        next += 4;
    }
    !matches!(tokens.get(next), Some(Token::Punct('.' | '[' | '(' | '=')))
}

/// Find the start of a bare or dotted callee. A receiver such as `get().os`
/// is not a module name, even if its final word looks like one.
fn callee_start(tokens: &[Token], open: usize) -> Option<usize> {
    let mut start = open.checked_sub(1)?;
    if !matches!(tokens.get(start), Some(Token::Ident(_))) {
        return None;
    }
    while start >= 2
        && tokens[start - 1] == Token::Punct('.')
        && matches!(tokens[start - 2], Token::Ident(_))
    {
        start -= 2;
    }
    if start > 0 && tokens[start - 1] == Token::Punct('.') {
        return None;
    }
    Some(start)
}

/// A helper can pass its parameter to a runner or another helper parameter.
/// Propagate these facts backwards, visiting each edge at most twice (once
/// for running and once for the stronger by-path loading evidence).
fn propagate_parameter_execution(
    mut execution: HashMap<usize, Reach>,
    dependents: &HashMap<usize, Vec<usize>>,
) -> HashMap<usize, Reach> {
    let mut queue: std::collections::VecDeque<usize> = execution.keys().copied().collect();
    while let Some(parameter) = queue.pop_front() {
        let evidence = execution[&parameter];
        for &dependent in dependents.get(&parameter).into_iter().flatten() {
            count_work(1);
            if execution
                .get(&dependent)
                .is_none_or(|&existing| existing == Reach::Runs && evidence == Reach::Loads)
            {
                execution.insert(dependent, evidence);
                queue.push_back(dependent);
            }
        }
    }
    execution
}

fn python_path_literals(source: &str) -> Vec<PathLiteral> {
    #[cfg(test)]
    count_script_parse(0);
    let (tokens, token_lines) = python_tokens_with_lines(source);
    let scopes = PythonScopes::read(source, &tokens, &token_lines);
    let enclosing = enclosing_brackets(&tokens);
    let line_of = |token: usize| token_lines.get(token).copied().unwrap_or(0);
    let mut statements: Vec<(usize, usize)> = Vec::new();
    let mut start = 0;
    while start < tokens.len() {
        let end = statement_end(&tokens, start);
        statements.push((start, end.min(tokens.len())));
        start = end + 1;
    }
    let statement_of = |token: usize| {
        let at = statements.partition_point(|&(from, _)| from <= token);
        at.checked_sub(1)
            .map(|at| statements[at])
            .filter(|&(_, to)| token < to)
            .unwrap_or((token, token + 1))
    };
    // Each token's innermost function. A one-line function's body sits on
    // its `def` line, which indentation gives to the enclosing scope; the
    // tokens after its header colon belong to the function itself. Header
    // tokens (name, parameters) are marked: they read nothing.
    let mut scope_of: Vec<Option<usize>> = (0..tokens.len())
        .map(|token| scopes.of(line_of(token)))
        .collect();
    let mut in_header = vec![false; tokens.len()];
    let mut def_names: HashMap<usize, String> = HashMap::new();
    let mut positional_params: HashMap<(usize, usize), usize> = HashMap::new();
    let mut keyword_params: HashMap<(usize, &str), usize> = HashMap::new();
    let mut first_param: HashMap<usize, &str> = HashMap::new();
    for &(from, to) in &statements {
        let Some(colon) = def_header_end(&tokens[from..to]) else {
            continue;
        };
        let def_line = line_of(from);
        let name_at = if matches!(&tokens[from], Token::Ident(kw) if kw == "async") {
            from + 2
        } else {
            from + 1
        };
        if let Some(Token::Ident(name)) = tokens.get(name_at) {
            def_names.insert(def_line, name.clone());
        }
        for parameter in python_parameters(&tokens[from..to], from) {
            if let Some(position) = parameter.position {
                positional_params.insert((def_line, position), parameter.id);
                if position == 0 {
                    first_param.insert(def_line, parameter.name);
                }
            }
            if parameter.keyword {
                keyword_params.insert((def_line, parameter.name), parameter.id);
            }
        }
        for header in &mut in_header[from..=from + colon] {
            *header = true;
        }
        for scope in &mut scope_of[from + colon + 1..to] {
            *scope = Some(def_line);
        }
    }
    let bindings = python_bindings(&tokens, &statements, &token_lines, &scopes);
    // Bindings by (name, scope), in statement order, and class attributes:
    // the last binding of each name directly in each class body. A class
    // attribute is not a bare name to the functions around or inside it.
    let mut by_key: HashMap<BindingKey<'_>, Vec<&Binding>> = HashMap::new();
    let mut class_attributes: HashMap<(&str, usize), usize> = HashMap::new();
    for binding in &bindings {
        let line = line_of(binding.from);
        // A method's parameters belong to the method, not the class.
        let parameter = binding.parameter.is_some();
        let class_body = scopes
            .class_body_of_line
            .get(line)
            .copied()
            .flatten()
            .filter(|_| !parameter);
        match class_body {
            Some(class) => {
                class_attributes.insert((binding.name.as_str(), class), binding.from);
            }
            None => by_key
                .entry((binding.name.as_str(), binding.scope))
                .or_default()
                .push(binding),
        }
    }
    // The binding statement a read of `name` at `use_at` sees. In its own
    // function (or an enclosing one) that is the latest binding written
    // before the read; a function reading a module-level name runs after the
    // whole module body, so it sees the module's last binding. A function
    // that binds the name anywhere shadows every outer binding.
    // Distinguish an unbound local (which shadows an imported runner) from
    // a name with no known binding (where the conventional names still apply).
    let lookup = |name: &str, use_at: usize| -> Option<Option<&Binding>> {
        let chain = scopes.chain_from(scope_of[use_at]);
        let own = chain[0];
        for scope in chain {
            count_work(1);
            let Some(defs) = by_key.get(&(name, scope)) else {
                continue;
            };
            if scope.is_none() && own.is_some() {
                return Some(defs.last().copied());
            }
            let seen = defs.partition_point(|binding| binding.to <= use_at);
            return Some(seen.checked_sub(1).map(|at| defs[at]));
        }
        None
    };
    let overrides = executable_overrides(&tokens, &enclosing);
    // Resolve each call's receiver once. Canonical module names also work in
    // partial snippets without their import, unless a known binding shadows
    // that name. A random object's method does not inherit the API signature.
    let direct_runner = |open: usize, start: usize| {
        let Token::Ident(name) = &tokens[open - 1] else {
            return None;
        };
        let Token::Ident(root) = &tokens[start] else {
            return None;
        };
        let runner = if start == open - 1 {
            match lookup(name, start) {
                Some(binding) => binding.and_then(|binding| binding.runner),
                None => named_runner(name),
            }
        } else {
            let module = match lookup(root, start) {
                Some(binding) => binding.and_then(|binding| binding.module.as_deref())?,
                None if known_module(root) => root.as_str(),
                None => return None,
            };
            let module = format!("{module}{}", dotted_name(&tokens[start + 1..open - 2]));
            imported_runner(&module, name)
        };
        runner
            .filter(|runner| !matches!(runner, PythonRunner::Process) || !overrides.contains(&open))
    };
    // Local classes are resolved by the actual reaching definition. Simple
    // assignments such as `runner = Runner()` identify their instance type.
    let class_at = |name: &str, at: usize| {
        let binding = lookup(name, at).flatten()?;
        let line = line_of(binding.from);
        scopes
            .class_names
            .get(name)
            .copied()
            .filter(|&class| class == line)
    };
    let mut instances = HashMap::new();
    for &(from, to) in &statements {
        let Some((_, value_offset)) = simple_assignment(&tokens[from..to]) else {
            continue;
        };
        let start = from + value_offset;
        let Some(Token::Ident(name)) = tokens.get(start) else {
            continue;
        };
        if tokens.get(start + 1) == Some(&Token::Punct('('))
            && tokens.get(to.saturating_sub(1)) == Some(&Token::Punct(')'))
            && enclosing
                .get(to.saturating_sub(1))
                .copied()
                .flatten()
                .is_some_and(|bracket| bracket.open == start + 1)
            && let Some(class) = class_at(name, start)
        {
            instances.insert(from, class);
        }
    }
    // Methods have the identity of their own class's definition, not the
    // shared spelling of the method name in unrelated classes.
    let helper_at = |open: usize, start: usize| {
        let Token::Ident(name) = &tokens[open - 1] else {
            return None;
        };
        if start == open - 1 {
            let binding = lookup(name, start).flatten()?;
            let def = line_of(binding.from);
            return (def_names.get(&def) == Some(name)).then_some((def, 0));
        }
        if start + 3 != open {
            return None;
        }
        let Token::Ident(owner) = &tokens[start] else {
            return None;
        };
        let receiver = lookup(owner, start).flatten();
        let (class, bound_instance) = if matches!(owner.as_str(), "self" | "cls")
            && receiver.is_some_and(|binding| binding.parameter.is_some())
        {
            (scopes.class_for_owner(owner, line_of(start))?, true)
        } else if let Some(class) = class_at(owner, start) {
            (class, false)
        } else {
            (instances.get(&receiver?.from).copied()?, true)
        };
        let def = line_of(*class_attributes.get(&(name.as_str(), class))?);
        if def_names.get(&def) != Some(name) {
            return None;
        }
        let skip = usize::from(
            first_param
                .get(&def)
                .is_some_and(|&first| first == "cls" || (bound_instance && first == "self")),
        );
        Some((def, skip))
    };
    let mut direct_calls = HashMap::new();
    let mut helper_calls = HashMap::new();
    for (open, token) in tokens.iter().enumerate() {
        if *token != Token::Punct('(') || in_header[open] {
            continue;
        }
        let Some(start) = callee_start(&tokens, open) else {
            continue;
        };
        if let Some(runner) = direct_runner(open, start) {
            direct_calls.insert(open, runner);
        } else if let Some(helper) = helper_at(open, start) {
            // `executable` is an ordinary parameter name for a local helper.
            // Only the actual process API interprets it as a program override.
            helper_calls.insert(open, helper);
        }
    }
    // The same outward walk handles direct runner arguments and a helper's
    // individual parameters. During the first pass, the latter are graph
    // edges; after propagation they have proved (or failed to prove) reach.
    let argument_at = |open, arg_start, commas, k| {
        if let Some(runner) = direct_calls.get(&open) {
            let place = match *runner {
                PythonRunner::Loader { position, keyword }
                    if is_argument(&tokens, arg_start, commas, position, keyword) =>
                {
                    Reach::Loads
                }
                PythonRunner::Process
                    if is_argument(&tokens, arg_start, commas, 0, "args")
                        && command_text_runs_the_path(&tokens, arg_start, k) =>
                {
                    Reach::Runs
                }
                _ => Reach::Elsewhere,
            };
            return Some(place);
        }
        let &(def, skip) = helper_calls.get(&open)?;
        let parameter = match keyword_of(&tokens, arg_start) {
            Some(keyword) => keyword_params.get(&(def, keyword)),
            None => positional_params.get(&(def, commas + skip)),
        };
        Some(match parameter {
            Some(&parameter) if command_text_runs_the_path(&tokens, arg_start, k) => {
                Reach::Parameter(parameter)
            }
            _ => Reach::Elsewhere,
        })
    };
    // Index writes by name, optional owning class, and the scope where
    // the write occurs. They do not create Python locals the way `x = …`
    // does: mutating a module-level list from a test affects that list.
    let mut mutations: HashMap<MutationKey<'_>, Vec<usize>> = HashMap::new();
    for &(from, to) in &statements {
        // A one-line function can contain the same writes as a multi-line
        // body, with its simple statements separated by semicolons.
        let body = def_header_end(&tokens[from..to]).map_or(from, |colon| from + colon + 1);
        let mut part = body;
        let mut depth = 0i32;
        for end in body..=to {
            if end == to || (depth == 0 && tokens[end] == Token::Punct(';')) {
                let start = part;
                part = end + 1;
                let Some((name, owner)) = mutation_target(&tokens[start..end]) else {
                    continue;
                };
                let line = line_of(start);
                let scope = scope_of[start];
                let class = match owner {
                    Some(owner) => match scopes.class_for_owner(owner, line) {
                        Some(class) => Some(class),
                        None => continue,
                    },
                    // The body of a one-line method belongs to the method,
                    // although its source line is directly in the class.
                    None => scopes
                        .class_body_of_line
                        .get(line)
                        .copied()
                        .flatten()
                        .filter(|_| scope == scopes.of(line)),
                };
                mutations
                    .entry((name, class, scope))
                    .or_default()
                    .push(start);
            } else {
                match tokens[end] {
                    Token::Punct('(' | '[' | '{') => depth += 1,
                    Token::Punct(')' | ']' | '}') => depth -= 1,
                    _ => {}
                }
            }
        }
    }
    let unmodified = |name: &str,
                      class: Option<usize>,
                      binding: usize,
                      binding_scope: Option<usize>,
                      use_at: usize| {
        let own = scope_of[use_at];
        for scope in scopes.chain_from(own) {
            count_work(1);
            if let Some(writes) = mutations.get(&(name, class, scope)) {
                let from = if scope == binding_scope {
                    writes.partition_point(|&write| write <= binding)
                } else {
                    0
                };
                let limit = if scope.is_none() && own.is_some() {
                    usize::MAX
                } else {
                    use_at
                };
                if writes.get(from).is_some_and(|&write| write < limit) {
                    return false;
                }
            }
            if scope == binding_scope {
                break;
            }
        }
        true
    };
    let mut execution = HashMap::new();
    let mut dependents: HashMap<usize, Vec<usize>> = HashMap::new();
    for (idx, token) in tokens.iter().enumerate() {
        let Token::Ident(name) = token else { continue };
        if in_header[idx]
            || (idx > 0 && tokens[idx - 1] == Token::Punct('.'))
            || !reads_path_value(&tokens, idx)
        {
            continue;
        }
        let Some(binding) = lookup(name, idx).flatten() else {
            continue;
        };
        let Some(parameter) = binding.parameter.filter(|_| binding.scope == scope_of[idx]) else {
            continue;
        };
        if !unmodified(name, None, binding.from, binding.scope, idx) {
            continue;
        }
        let (from, _) = statement_of(idx);
        match reach(&tokens, &enclosing, from, idx, &argument_at) {
            evidence @ (Reach::Runs | Reach::Loads) => {
                if execution.get(&parameter) != Some(&Reach::Loads) {
                    execution.insert(parameter, evidence);
                }
            }
            Reach::Parameter(target) => dependents.entry(target).or_default().push(parameter),
            _ => {}
        }
    }
    let execution = propagate_parameter_execution(execution, &dependents);
    let resolved_argument = |open, arg_start, commas, k| {
        argument_at(open, arg_start, commas, k).map(|place| match place {
            Reach::Parameter(parameter) => execution
                .get(&parameter)
                .copied()
                .unwrap_or(Reach::Elsewhere),
            _ => place,
        })
    };
    // Every binding some read executes: a read that sees the binding is what
    // a runner runs or a loader loads. `self.NAME` / `cls.NAME` read a class
    // attribute, which a method sees as the class body left it. A path method
    // (`NAME.resolve()`) still names the file; any other attribute, index or
    // call of the name does not.
    let mut running_bindings: HashSet<usize> = HashSet::new();
    for (idx, token) in tokens.iter().enumerate() {
        let Token::Ident(name) = token else {
            continue;
        };
        if in_header[idx] {
            continue;
        }
        let attribute = idx >= 1 && tokens[idx - 1] == Token::Punct('.');
        // `self.NAME` / `cls.NAME` read the enclosing class's attribute,
        // `ClassName.NAME` that class's.
        let of_class = match (attribute, idx.checked_sub(2).map(|owner| &tokens[owner])) {
            (true, Some(Token::Ident(owner))) => scopes.class_for_owner(owner, line_of(idx)),
            _ => None,
        };
        if attribute && of_class.is_none() {
            continue;
        }
        if !reads_path_value(&tokens, idx) {
            continue;
        }
        let (from, _) = statement_of(idx);
        if !matches!(
            reach(&tokens, &enclosing, from, idx, &resolved_argument),
            Reach::Runs | Reach::Loads
        ) {
            continue;
        }
        let binding = match of_class {
            // A method runs after the class body: it sees the last binding.
            Some(class) => class_attributes
                .get(&(name.as_str(), class))
                .map(|&from| (from, scope_of[from])),
            None => lookup(name, idx)
                .flatten()
                .map(|binding| (binding.from, binding.scope)),
        };
        if let Some((from, scope)) = binding
            && unmodified(name, of_class, from, scope, idx)
        {
            running_bindings.insert(from);
        }
    }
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
                        let place = reach(&tokens, &enclosing, from, i, &resolved_argument);
                        // `NAME = <path>`: the path runs where NAME is read
                        // to run, as long as that read sees this binding.
                        // The path must be in the value, not the target or
                        // its annotation.
                        let run = match place {
                            Reach::Runs | Reach::Loads => true,
                            Reach::Value(top) => {
                                simple_assignment(statement).is_some_and(|(_, value_offset)| {
                                    let value_start = from + value_offset;
                                    value_start <= i
                                        && is_single_value(&tokens[value_start..to])
                                        && command_text_runs_the_path(&tokens, value_start, top)
                                        && running_bindings.contains(&from)
                                })
                            }
                            Reach::Elsewhere | Reach::Parameter(_) => false,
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

/// One piece of a shell file as the command scanner reads it.
struct ShellSegment {
    /// A whole command line — physical lines joined while a quote or a
    /// command substitution is open — or one heredoc body line.
    text: String,
    /// A heredoc body that is input to a program: nothing in it runs.
    data: bool,
}

/// What the pre-scan is inside of, carried across physical lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShellContext {
    Single,
    /// `$'…'`: like `'…'`, but `\'` is an escaped quote.
    AnsiC,
    Double,
    Backtick,
    /// `$( … )`, with its own unmatched `(` count.
    Substitution(usize),
    /// `$(( … ))` / `(( … ))`: `<<` is a shift here.
    Arithmetic,
}

/// A heredoc waiting for its body.
struct PendingHeredoc {
    delimiter: String,
    strip_tabs: bool,
    /// `bash <<EOF`: the body is a script the shell runs.
    feeds_shell: bool,
}

/// Shells that run a script read from standard input.
const STDIN_SHELLS: &[&str] = &["bash", "sh", "zsh", "dash", "ksh"];

/// Split a shell file into command lines and heredoc bodies with one scanner
/// whose quote, substitution and heredoc state carries across lines. A
/// multi-line `'…'` holding `1 << 2` opens no heredoc, a heredoc opened
/// inside `"$(cat <<EOF` does, and its body is data unless the heredoc feeds
/// a shell (`bash <<EOF`).
fn shell_segments(source: &str) -> Vec<ShellSegment> {
    let mut segments = Vec::new();
    let mut stack: Vec<ShellContext> = Vec::new();
    let mut logical = String::new();
    let mut heredocs: std::collections::VecDeque<PendingHeredoc> = Default::default();
    for line in source.lines() {
        if let Some(heredoc) = heredocs.front() {
            let body = if heredoc.strip_tabs {
                line.trim_start_matches('\t')
            } else {
                line
            };
            if body == heredoc.delimiter {
                heredocs.pop_front();
            } else {
                segments.push(ShellSegment {
                    text: body.to_string(),
                    data: !heredoc.feeds_shell,
                });
            }
            continue;
        }
        let mut kept = line.len();
        let mut chars = line.char_indices().peekable();
        let mut command_start = 0;
        while let Some((pos, ch)) = chars.next() {
            count_work(1);
            let next = chars.peek().map(|&(_, c)| c);
            match stack.last().copied() {
                Some(ShellContext::Single) => {
                    if ch == '\'' {
                        stack.pop();
                    }
                    continue;
                }
                Some(ShellContext::AnsiC) => {
                    match ch {
                        '\\' => {
                            chars.next();
                        }
                        '\'' => {
                            stack.pop();
                        }
                        _ => {}
                    }
                    continue;
                }
                Some(ShellContext::Double) => {
                    match ch {
                        '\\' => {
                            chars.next();
                        }
                        '"' => {
                            stack.pop();
                        }
                        '`' => stack.push(ShellContext::Backtick),
                        '$' if next == Some('(') => {
                            chars.next();
                            if chars.peek().map(|&(_, c)| c) == Some('(') {
                                chars.next();
                                stack.push(ShellContext::Arithmetic);
                            } else {
                                stack.push(ShellContext::Substitution(0));
                                command_start = pos + 2;
                            }
                        }
                        _ => {}
                    }
                    continue;
                }
                Some(ShellContext::Arithmetic) => {
                    if ch == ')' && next == Some(')') {
                        chars.next();
                        stack.pop();
                    }
                    continue;
                }
                _ => {}
            }
            // Top level, a backtick or a `$( … )`: shell syntax.
            match ch {
                '\\' => {
                    chars.next();
                }
                '\'' => stack.push(ShellContext::Single),
                '"' => stack.push(ShellContext::Double),
                '`' => {
                    if stack.last() == Some(&ShellContext::Backtick) {
                        stack.pop();
                    } else {
                        stack.push(ShellContext::Backtick);
                    }
                }
                '#' if pos == 0
                    || line[..pos].chars().next_back().is_some_and(|c| {
                        c.is_whitespace() || matches!(c, ';' | '&' | '|' | '(')
                    }) =>
                {
                    kept = pos;
                    break;
                }
                '$' if next == Some('\'') => {
                    chars.next();
                    stack.push(ShellContext::AnsiC);
                }
                '$' if next == Some('(') => {
                    chars.next();
                    if chars.peek().map(|&(_, c)| c) == Some('(') {
                        chars.next();
                        stack.push(ShellContext::Arithmetic);
                    } else {
                        stack.push(ShellContext::Substitution(0));
                        command_start = pos + 2;
                    }
                }
                // `(( … ))` wherever a command starts: `if (( 1 << 2 ))`.
                '(' if next == Some('(') => {
                    chars.next();
                    stack.push(ShellContext::Arithmetic);
                }
                '(' => {
                    if let Some(ShellContext::Substitution(depth)) = stack.last_mut() {
                        *depth += 1;
                    }
                    command_start = pos + 1;
                }
                ')' => match stack.last_mut() {
                    Some(ShellContext::Substitution(0)) => {
                        stack.pop();
                    }
                    Some(ShellContext::Substitution(depth)) => *depth -= 1,
                    _ => {}
                },
                ';' | '|' | '&' => command_start = pos + 1,
                '<' if next == Some('<')
                    && !line[pos + 2..].starts_with('<')
                    && !line[..pos].ends_with('<') =>
                {
                    let after = &line[pos + 2..];
                    let (strip_tabs, after) = match after.strip_prefix('-') {
                        Some(after) => (true, after),
                        None => (false, after),
                    };
                    let Some((delimiter, remainder)) =
                        super::coverage::parse_shell_word(after.trim_start_matches([' ', '\t']))
                    else {
                        chars.next();
                        continue;
                    };
                    let mut command = line[command_start.min(pos)..pos].split_whitespace();
                    // A shell may read a heredoc merely to check its syntax
                    // (`bash -n`), or take a command string with `-c` instead.
                    let feeds_shell = command.next().is_some_and(|program| {
                        STDIN_SHELLS.contains(&program.rsplit('/').next().unwrap_or(program))
                            && command.all(|word| {
                                word.starts_with('-')
                                    && !stops_execution(program, word)
                                    && !word.strip_prefix('-').is_some_and(|flags| {
                                        flags.chars().all(|c| c.is_ascii_alphabetic())
                                            && flags.contains('c')
                                    })
                            })
                    });
                    heredocs.push_back(PendingHeredoc {
                        delimiter,
                        strip_tabs,
                        feeds_shell,
                    });
                    let resume = line.len() - remainder.len();
                    while chars.peek().is_some_and(|&(at, _)| at < resume) {
                        chars.next();
                    }
                }
                _ => {}
            }
        }
        logical.push_str(&line[..kept]);
        if stack.is_empty() {
            segments.push(ShellSegment {
                text: std::mem::take(&mut logical),
                data: false,
            });
        } else {
            logical.push('\n');
        }
    }
    if !logical.is_empty() {
        segments.push(ShellSegment {
            text: logical,
            data: false,
        });
    }
    segments
}

/// An interpreter flag after which the next path is not run as a script:
/// for a shell, `-n` only parses it; for Python, `-c` runs a command string
/// and `-m` a module instead. Short flags combine (`-xn`). A shell's `-c`
/// runs its command string, which may be the script itself.
fn stops_execution(program: &str, flag: &str) -> bool {
    let program = program.rsplit('/').next().unwrap_or(program);
    let Some(cluster) = flag
        .strip_prefix('-')
        .filter(|cluster| !cluster.is_empty() && cluster.chars().all(|c| c.is_ascii_alphabetic()))
    else {
        return false;
    };
    if program.starts_with("python") {
        cluster.contains(['c', 'm'])
    } else if STDIN_SHELLS.contains(&program) {
        cluster.contains('n')
    } else {
        false
    }
}

/// Reserved words after which a command starts.
const SHELL_RESERVED: &[&str] = &["if", "then", "else", "elif", "do", "while", "until", "!"];

fn shell_path_literals(source: &str) -> Vec<PathLiteral> {
    #[cfg(test)]
    count_script_parse(1);
    // Each literal, with the assignment that bound it to a variable.
    let mut found: Vec<(PathLiteral, Option<usize>)> = Vec::new();
    // Every assignment in order, by variable; the latest one is what a later
    // read sees.
    let mut assigned: Vec<String> = Vec::new();
    let mut latest: HashMap<String, usize> = HashMap::new();
    // Assignments a read in run position (`"$X" args`, `bash "$X"`) saw, and
    // variables read before any assignment.
    let mut reached: HashSet<usize> = HashSet::new();
    let mut read_unassigned: HashSet<String> = HashSet::new();
    // Brace blocks open, each with the function it defines, and the
    // variables each function reads in run position. A function reads the
    // assignment its caller made: `run_deploy() { bash "$SCRIPT"; }` called
    // from two tests runs each test's `SCRIPT`.
    let mut blocks: Vec<Option<String>> = Vec::new();
    // Sets, so a function calling another twice does not double its reads.
    let mut function_reads: HashMap<String, HashSet<String>> = HashMap::new();
    let mut pending_function: Option<String> = None;
    for segment in shell_segments(source) {
        let data = segment.data;
        let mut rest = segment.text.trim_start();
        if rest.starts_with('#') {
            continue;
        }
        // Position inside the current simple command: assignments before the
        // command word do not count, an interpreter hands the run position on
        // to its first non-flag argument.
        let mut command_seen = false;
        let mut interpreter: Option<String> = None;
        let mut skip_duration = false;
        let mut function_keyword = false;
        while !rest.is_empty() {
            count_work(1);
            rest = rest.trim_start_matches([' ', '\t']);
            if rest.starts_with([';', '&', '|', '(', ')', '\n']) {
                command_seen = false;
                interpreter = None;
                skip_duration = false;
            }
            rest = rest.trim_start_matches([' ', '\t', '\n', ';', '&', '|', '(', ')', '<', '>']);
            if rest.is_empty() || rest.starts_with('#') {
                break;
            }
            let Some((word, remainder)) = super::coverage::parse_shell_word(rest) else {
                break;
            };
            rest = remainder;
            if !data && !command_seen {
                if function_keyword {
                    function_keyword = false;
                    let name = word.strip_suffix('(').unwrap_or(&word);
                    pending_function = Some(name.to_string());
                    rest = rest.trim_start();
                    rest = rest
                        .strip_prefix("()")
                        .or_else(|| rest.strip_prefix(')'))
                        .unwrap_or(rest);
                    continue;
                }
                if word == "function" {
                    function_keyword = true;
                    continue;
                }
                // `name() {` — the word reader stops at the `)`, keeping
                // the `(` on the name.
                if let Some(name) = word.strip_suffix('(').filter(|name| !name.is_empty())
                    && let Some(after) = rest.strip_prefix(')')
                {
                    pending_function = Some(name.to_string());
                    rest = after;
                    continue;
                }
                if let Some(after) = rest.trim_start().strip_prefix("()") {
                    pending_function = Some(word.clone());
                    rest = after;
                    continue;
                }
            }
            if !data && word == "{" {
                blocks.push(pending_function.take());
                command_seen = false;
                continue;
            }
            if !data && word == "}" && !command_seen {
                blocks.pop();
                continue;
            }
            if !data && !command_seen && SHELL_RESERVED.contains(&word.as_str()) {
                continue;
            }
            if word.starts_with('-') {
                if interpreter
                    .as_deref()
                    .is_some_and(|program| stops_execution(program, &word))
                {
                    interpreter = None;
                }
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
            let run_position = !data
                && assignment.is_none()
                && !prefix
                && (!command_seen || interpreter.is_some());
            let function = blocks.iter().rev().find_map(Option::as_ref).cloned();
            if run_position {
                // A variable read here, or the variables a called function
                // reads, see the assignments made so far.
                let mut reads: Vec<String> = Vec::new();
                if let Some(name) = shell_variable_use(value) {
                    reads.push(name.to_string());
                }
                if !command_seen && let Some(called) = function_reads.get(value) {
                    reads.extend(called.iter().cloned());
                }
                for name in reads {
                    match latest.get(&name) {
                        Some(&id) => {
                            reached.insert(id);
                        }
                        None => {
                            read_unassigned.insert(name.clone());
                        }
                    }
                    if let Some(function) = &function {
                        function_reads
                            .entry(function.clone())
                            .or_default()
                            .insert(name);
                    }
                }
            }
            if prefix {
                skip_duration = value == "timeout";
            } else if assignment.is_none() {
                if command_seen {
                    interpreter = None;
                } else {
                    command_seen = true;
                    interpreter = SHELL_INTERPRETERS
                        .contains(&value)
                        .then(|| value.to_string());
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
    }
    // A read made before any assignment (a function defined above the
    // variable, and never called after one) sees the variable's only
    // assignment, if it has just one; with several, which one is unknown.
    let mut assignments_of: HashMap<&str, usize> = HashMap::new();
    for name in &assigned {
        *assignments_of.entry(name.as_str()).or_default() += 1;
    }
    found
        .into_iter()
        .map(|(mut literal, binding)| {
            if let Some(id) = binding {
                let name = assigned[id].as_str();
                if reached.contains(&id)
                    || (read_unassigned.contains(name) && assignments_of.get(name) == Some(&1))
                {
                    literal.run = true;
                }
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
        ScriptPathTestCache::new(&tests, &contents)
            .find(&source)
            .map(|(_, tier)| tier)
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
    fn runner_signatures_require_the_actual_module_or_helper_receiver() {
        use CoverageMatchTier::{Low, Medium};
        for (test, tier) in [
            (
                "class Dummy:\n    def run_path(self, path):\n        return None\ndummy = Dummy()\ndummy.run_path('scripts/deploy.sh')\n",
                Low,
            ),
            (
                "import subprocess\nsubprocess = Dummy()\nsubprocess.run('scripts/deploy.sh')\n",
                Low,
            ),
            (
                "import runpy\ndef test_data(runpy):\n    runpy.run_path('scripts/deploy.sh')\n",
                Low,
            ),
            (
                "import subprocess as sp\nsp.run(['bash', 'scripts/deploy.sh'])\n",
                Medium,
            ),
            (
                "import runpy as rp\nrp.run_path(path_name='scripts/deploy.sh')\n",
                Medium,
            ),
            (
                "from importlib import util as u\nu.spec_from_file_location('module', 'scripts/deploy.sh')\n",
                Medium,
            ),
            (
                "import subprocess\nclass Real:\n    def invoke(self, path):\n        subprocess.run([path])\nclass Other:\n    def invoke(self, path):\n        return None\n    def test_data(self):\n        self.invoke('scripts/deploy.sh')\n",
                Low,
            ),
            (
                "import subprocess\nclass Real:\n    def run_path(self, path):\n        subprocess.run([path])\nreal = Real()\nreal.run_path('scripts/deploy.sh')\n",
                Medium,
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
    fn helpers_only_execute_arguments_reaching_a_command_position() {
        use CoverageMatchTier::{Low, Medium};
        for (test, tier) in [
            (
                "import subprocess\ndef lint(path):\n    subprocess.run(['shellcheck', path])\nlint('scripts/deploy.sh')\n",
                Low,
            ),
            (
                "import subprocess\ndef ignore(path):\n    subprocess.run(['true'])\nignore('scripts/deploy.sh')\n",
                Low,
            ),
            (
                "import subprocess\ndef launch(label, path):\n    subprocess.run(['bash', path])\nlaunch('scripts/deploy.sh', 'other.sh')\n",
                Low,
            ),
            (
                "import subprocess\ndef launch(label, path):\n    subprocess.run(['bash', path])\nlaunch('test', 'scripts/deploy.sh')\n",
                Medium,
            ),
            (
                "import subprocess\ndef launch(label, *, path):\n    subprocess.run(['bash', path])\nlaunch('test', path='scripts/deploy.sh')\n",
                Medium,
            ),
            (
                "import subprocess\ndef launch(path):\n    path = 'other.sh'\n    subprocess.run([path])\nlaunch('scripts/deploy.sh')\n",
                Low,
            ),
            (
                "import subprocess\ndef invoke(path):\n    subprocess.run([path])\ndef launch(label, path):\n    invoke(path)\nlaunch('test', 'scripts/deploy.sh')\n",
                Medium,
            ),
            (
                "import subprocess\ndef invoke(path):\n    subprocess.run([path])\ndef launch(path):\n    invoke('other.sh')\nlaunch('scripts/deploy.sh')\n",
                Low,
            ),
            (
                "import subprocess\ndef launch(path): return subprocess.run(['bash', path])\nlaunch('scripts/deploy.sh')\n",
                Medium,
            ),
            (
                "import runpy\ndef load(name, path):\n    return runpy.run_path(path, run_name=name)\nload('scripts/deploy.sh', 'other.sh')\n",
                Low,
            ),
            (
                "import runpy\ndef load(name, path):\n    return runpy.run_path(path, run_name=name)\nload('test', 'scripts/deploy.sh')\n",
                Medium,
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
    fn python_helper_parameter_chains_cost_work_linear_in_their_length() {
        let measure = |levels: usize| {
            let mut source =
                String::from("import subprocess\ndef hop0(path):\n    subprocess.run([path])\n");
            for level in 1..levels {
                source.push_str(&format!(
                    "def hop{level}(path):\n    hop{p}(path)\n    hop{p}(path)\n",
                    p = level - 1
                ));
            }
            source.push_str(&format!("hop{}('scripts/deploy.sh')\n", levels - 1));
            work_of(|| {
                assert_eq!(
                    pair("scripts/deploy.sh", "tests/test_deploy.py", &source),
                    Some(CoverageMatchTier::Medium)
                );
            })
        };
        let short = measure(20);
        let long = measure(80);
        assert!(
            long <= short * 5,
            "{short} steps for 20 levels, {long} for 80"
        );
    }

    #[test]
    fn imported_runner_aliases_respect_the_imported_symbol_and_binding() {
        use CoverageMatchTier::{Low, Medium};
        for (test, tier) in [
            (
                "from subprocess import CompletedProcess as Popen\ndef test_data():\n    Popen('scripts/deploy.sh', 0)\n",
                Low,
            ),
            (
                "from subprocess import run as rp\ndef test_data():\n    rp = lambda cmd: None\n    rp(['scripts/deploy.sh'])\n",
                Low,
            ),
            (
                "from subprocess import run as rp\ndef test_deploy():\n    rp(['scripts/deploy.sh'])\n",
                Medium,
            ),
            (
                "def helper():\n    from subprocess import run as rp\ndef test_data(rp):\n    rp(['scripts/deploy.sh'])\n",
                Low,
            ),
            (
                "from subprocess import run as rp\ndef helper(cmd):\n    rp = lambda arg: None\n    return rp(cmd)\ndef test_data():\n    helper(['scripts/deploy.sh'])\n",
                Low,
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
    fn loader_aliases_keep_the_filesystem_argument_signature() {
        let test = "from importlib.util import spec_from_file_location as load\nload('scripts/deploy.py', 'scripts/driver.py')\n";
        assert_eq!(
            pair("scripts/deploy.py", "tests/test_driver.py", test),
            Some(CoverageMatchTier::Low)
        );
        assert_eq!(
            pair("scripts/driver.py", "tests/test_driver.py", test),
            Some(CoverageMatchTier::Medium)
        );
        let test = "from runpy import run_path as rp\nrp(path_name='scripts/deploy.py')\n";
        assert_eq!(
            pair("scripts/deploy.py", "tests/test_driver.py", test),
            Some(CoverageMatchTier::Medium)
        );
    }

    #[test]
    fn executable_keyword_is_specific_to_process_runner_signatures() {
        use CoverageMatchTier::{Low, Medium};
        for (test, tier) in [
            (
                "import subprocess\ndef launch(executable): subprocess.run([executable])\nlaunch(executable='scripts/deploy.sh')\n",
                Medium,
            ),
            (
                "import subprocess\ndef launch(*, executable):\n    subprocess.run([executable])\nlaunch(executable='scripts/deploy.sh')\n",
                Medium,
            ),
            (
                "import subprocess\ndef launch(command, executable):\n    subprocess.run(command)\nlaunch(['scripts/deploy.sh'], executable='metadata')\n",
                Medium,
            ),
            (
                "import subprocess\nsubprocess.run(['bash', 'scripts/deploy.sh'], executable='/bin/echo')\n",
                Low,
            ),
            (
                "from subprocess import run as rp\nrp(['bash', 'scripts/deploy.sh'], executable='/bin/echo')\n",
                Low,
            ),
            (
                "import subprocess\ndef launch(command, executable):\n    subprocess.run(command, executable=executable)\nlaunch(['bash', 'scripts/deploy.sh'], executable='/bin/echo')\n",
                Low,
            ),
            (
                "import subprocess\ndef launch(command):\n    subprocess.run(command, executable=None)\nlaunch(['scripts/deploy.sh'])\n",
                Medium,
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
    fn helper_parameter_item_writes_invalidate_only_earlier_values() {
        use CoverageMatchTier::{Low, Medium};
        for (test, tier) in [
            (
                "import subprocess\ndef invoke(cmd):\n    cmd[0] = 'true'\n    subprocess.run(cmd)\ninvoke(['scripts/deploy.sh'])\n",
                Low,
            ),
            (
                "import subprocess\ndef invoke(cmd): cmd[0] = 'true'; subprocess.run(cmd)\ninvoke(['scripts/deploy.sh'])\n",
                Low,
            ),
            (
                "import subprocess\ndef invoke(cmd):\n    subprocess.run(cmd)\ninvoke(['scripts/deploy.sh'])\n",
                Medium,
            ),
            (
                "import subprocess\ndef invoke(cmd):\n    subprocess.run(cmd)\n    cmd[0] = 'true'\ninvoke(['scripts/deploy.sh'])\n",
                Medium,
            ),
            (
                "import subprocess\ndef invoke(cmd): subprocess.run(cmd); cmd[0] = 'true'\ninvoke(['scripts/deploy.sh'])\n",
                Medium,
            ),
            (
                "import subprocess\ndef invoke(cmd):\n    subprocess.run(cmd)\ndef relay(cmd):\n    cmd[0] = 'true'\n    invoke(cmd)\nrelay(['scripts/deploy.sh'])\n",
                Low,
            ),
            (
                "import subprocess\ndef invoke(cmd):\n    subprocess.run(cmd)\ndef relay(cmd):\n    invoke(cmd)\n    cmd[0] = 'true'\nrelay(['scripts/deploy.sh'])\n",
                Medium,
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
    fn argv_execution_requires_a_known_program_without_an_override() {
        use CoverageMatchTier::{Low, Medium};
        for (test, tier) in [
            (
                "import subprocess\nsubprocess.run(['bash' if False else 'echo', 'scripts/deploy.sh'])\n",
                Low,
            ),
            (
                "import subprocess\nsubprocess.run(['bash', 'scripts/deploy.sh'], executable='/bin/echo')\n",
                Low,
            ),
            (
                "from subprocess import run as rp\nCMD = ['bash', 'scripts/deploy.sh']\nrp(args=CMD, executable='/bin/echo')\n",
                Low,
            ),
            (
                "import subprocess\nsubprocess.run(['bash', 'scripts/deploy.sh'], executable=None)\n",
                Medium,
            ),
            (
                "import subprocess\nsubprocess.run(['bash', 'scripts/deploy.sh'])\n",
                Medium,
            ),
            (
                "import subprocess, sys\nsubprocess.run([sys.executable, 'scripts/deploy.sh'])\n",
                Medium,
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
    fn writes_to_command_items_and_class_attributes_invalidate_older_paths() {
        use CoverageMatchTier::{Low, Medium};
        for (test, tier) in [
            (
                "import subprocess\nclass TestDeploy:\n    SCRIPT = 'scripts/deploy.sh'\n    def test_other(self):\n        self.SCRIPT = 'fixtures/other.sh'\n        subprocess.run([self.SCRIPT])\n",
                Low,
            ),
            (
                "import subprocess\nclass TestDeploy:\n    SCRIPT = 'scripts/deploy.sh'\n    def test_deploy(self):\n        subprocess.run([self.SCRIPT])\n        self.SCRIPT = 'fixtures/other.sh'\n",
                Medium,
            ),
            (
                "import subprocess\nCMD = ['scripts/deploy.sh']\nCMD[0] = 'fixtures/other.sh'\nsubprocess.run(CMD)\n",
                Low,
            ),
            (
                "import subprocess\nCMD = ['scripts/deploy.sh']\ndef test_other():\n    CMD[0] = 'fixtures/other.sh'\n    subprocess.run(CMD)\n",
                Low,
            ),
            (
                "import subprocess\nCMD = ['scripts/deploy.sh']\nsubprocess.run(CMD)\nCMD[0] = 'fixtures/other.sh'\n",
                Medium,
            ),
            (
                "import subprocess\nCMD = ['scripts/deploy.sh']\nsubprocess.run(CMD)\n",
                Medium,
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
    fn shell_heredocs_only_count_when_the_shell_executes_the_body() {
        use CoverageMatchTier::{Low, Medium};
        for (test, tier) in [
            ("bash -n <<'EOF'\nbash scripts/deploy.sh\nEOF\n", Low),
            ("bash -xn <<'EOF'\nbash scripts/deploy.sh\nEOF\n", Low),
            ("bash <<'EOF'\nbash scripts/deploy.sh\nEOF\n", Medium),
            ("bash -x <<'EOF'\nbash scripts/deploy.sh\nEOF\n", Medium),
        ] {
            assert_eq!(
                pair("scripts/deploy.sh", "tests/deploy.bats", test),
                Some(tier),
                "{test}"
            );
        }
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

    /// Every case is checked and every mismatch is reported together, so a
    /// run on an older revision lists exactly which cases it got wrong.
    fn check_tiers(source: &str, test: &str, cases: &[(&str, &str, Option<CoverageMatchTier>)]) {
        let wrong: Vec<String> = cases
            .iter()
            .filter_map(|(name, content, expected)| {
                let got = pair(source, test, content);
                (got != *expected).then(|| format!("{name}: expected {expected:?}, got {got:?}"))
            })
            .collect();
        assert!(
            wrong.is_empty(),
            "{} wrong:\n{}",
            wrong.len(),
            wrong.join("\n")
        );
    }

    const PY_HEAD: &str = "import subprocess\nimport os\nimport sys\nfrom pathlib import Path\n\nROOT = Path(__file__).resolve().parents[1]\n";

    const TWO_CLASSES: &str = "import subprocess\nfrom pathlib import Path\n\nROOT = Path(__file__).resolve().parents[1]\n\n\nclass TestDeploy:\n    SCRIPT = ROOT / \"scripts\" / \"deploy.sh\"\n\n    def test_runs(self):\n        subprocess.run([str(self.SCRIPT)], check=True)\n\n\nclass TestLint:\n    SCRIPT = ROOT / \"scripts\" / \"lint.sh\"\n\n    def test_lint(self):\n        subprocess.run([\"shellcheck\", str(self.SCRIPT)], check=True)\n";

    /// The review probes for Python: reads through class attributes, path
    /// methods and one-line functions run the script; parameters, syntax
    /// checks and result constructors do not.
    #[test]
    fn python_probe_cases_get_their_tier() {
        use CoverageMatchTier::{Low, Medium};
        let cases: Vec<(&str, String, Option<CoverageMatchTier>)> = vec![
            ("P01 class attribute via self", format!("{PY_HEAD}\n\nclass TestDeploy:\n    SCRIPT = ROOT / \"scripts\" / \"deploy.sh\"\n\n    def test_runs(self):\n        result = subprocess.run([str(self.SCRIPT)], capture_output=True)\n        assert result.returncode == 0\n"), Some(Medium)),
            ("P02 as_posix", format!("{PY_HEAD}\nSCRIPT = ROOT / \"scripts\" / \"deploy.sh\"\n\n\ndef test_runs():\n    subprocess.run([SCRIPT.as_posix()], check=True)\n"), Some(Medium)),
            ("P03 str of resolve", format!("{PY_HEAD}\nSCRIPT = ROOT / \"scripts\" / \"deploy.sh\"\n\n\ndef test_runs():\n    subprocess.run([\"bash\", str(SCRIPT.resolve())], check=True)\n"), Some(Medium)),
            ("P04 multi-line helper", format!("{PY_HEAD}\nSCRIPT = ROOT / \"scripts\" / \"deploy.sh\"\n\n\ndef run_script(*args, env=None):\n    return subprocess.run(\n        [\n            \"bash\",\n            str(SCRIPT),\n            *args,\n        ],\n        capture_output=True,\n        text=True,\n        env=env,\n    )\n\n\ndef test_dry_run():\n    result = run_script(\"--dry-run\")\n    assert result.returncode == 0\n"), Some(Medium)),
            ("P05 with and try", format!("{PY_HEAD}\n\ndef test_x(tmp_path):\n    script = ROOT / \"scripts\" / \"deploy.sh\"\n    with open(tmp_path / \"out\", \"w\") as out:\n        try:\n            subprocess.run([script], stdout=out, check=True)\n        except subprocess.CalledProcessError as exc:\n            raise AssertionError(exc)\n"), Some(Medium)),
            ("P06 fixture", format!("{PY_HEAD}\nimport pytest\n\n@pytest.fixture\ndef script():\n    return ROOT / \"scripts\" / \"deploy.sh\"\n\n\ndef test_x(script):\n    subprocess.run([script], check=True)\n"), Some(Low)),
            ("P07 f-string command", format!("{PY_HEAD}\n\ndef test_x():\n    subprocess.run(f\"bash {{ROOT}}/scripts/deploy.sh\", shell=True, check=True)\n"), Some(Medium)),
            ("P08 f-string argv", format!("{PY_HEAD}\n\ndef test_x():\n    subprocess.run([f\"{{ROOT}}/scripts/deploy.sh\"], check=True)\n"), Some(Medium)),
            ("P09 run_name", "import runpy\n\ndef test_x():\n    runpy.run_path(\"scripts/driver.py\", run_name=\"scripts/deploy.sh\")\n".to_string(), Some(Low)),
            ("P10 CompletedProcess import", "from subprocess import CompletedProcess\n\ndef test_x():\n    r = CompletedProcess(\"scripts/deploy.sh\", 0)\n    assert r.returncode == 0\n".to_string(), Some(Low)),
            ("P11 expected list", "import subprocess\n\ndef test_x():\n    assert subprocess.run(\n        [\"git\", \"ls-files\"], capture_output=True, text=True\n    ).stdout.splitlines() == [\"scripts/deploy.sh\"]\n".to_string(), Some(Low)),
            ("P12 reassigned", format!("{PY_HEAD}\n\ndef test_x():\n    script = ROOT / \"scripts\" / \"deploy.sh\"\n    script = ROOT / \"fixtures\" / \"other.sh\"\n    subprocess.run([script])\n"), Some(Low)),
            ("P13 result-building helper", format!("{PY_HEAD}\n\ndef fake_result(cmd):\n    return subprocess.CompletedProcess(cmd, 0, stdout=\"\")\n\n\ndef test_x():\n    res = fake_result([str(ROOT / \"scripts\" / \"deploy.sh\")])\n    assert res.returncode == 0\n"), Some(Low)),
            ("P14 bash -n syntax check", format!("{PY_HEAD}\nSCRIPT = ROOT / \"scripts\" / \"deploy.sh\"\n\n\ndef test_syntax():\n    subprocess.run(\"bash -n \" + str(SCRIPT), shell=True, check=True)\n"), Some(Low)),
            ("P15 loader through a variable", "import importlib.util\nfrom pathlib import Path\n\nHOOK = Path(__file__).resolve().parents[1] / \"scripts\" / \"deploy.sh\"\nspec = importlib.util.spec_from_file_location(\"deploy\", HOOK)\n".to_string(), Some(Medium)),
            ("P16 one-line function", format!("{PY_HEAD}\nSCRIPT = ROOT / \"scripts\" / \"deploy.sh\"\n\ndef run(): return subprocess.run([str(SCRIPT)])\n\n\ndef test_x():\n    assert run().returncode == 0\n"), Some(Medium)),
            ("P17 cls attribute", format!("{PY_HEAD}\n\nclass TestDeploy:\n    script = ROOT / \"scripts\" / \"deploy.sh\"\n\n    @classmethod\n    def run(cls, *args):\n        return subprocess.run([cls.script, *args], check=False)\n\n    def test_x(self):\n        assert self.run(\"--help\").returncode == 0\n"), Some(Medium)),
            ("P18 module constant in a method", format!("{PY_HEAD}\nSCRIPT = ROOT / \"scripts\" / \"deploy.sh\"\n\n\nclass TestDeploy:\n    def test_x(self):\n        subprocess.run([sys.executable, SCRIPT])\n        subprocess.run([\"bash\", SCRIPT], check=True)\n"), Some(Medium)),
            ("P19 multi-line parameter shadows", format!("{PY_HEAD}\nscript = ROOT / \"scripts\" / \"deploy.sh\"\n\n\ndef run(\n    script,\n):\n    return subprocess.run([script])\n\n\ndef test_x():\n    run(ROOT / \"fixtures\" / \"other.sh\")\n"), Some(Low)),
            ("P19b one-line parameter shadows", format!("{PY_HEAD}\nscript = ROOT / \"scripts\" / \"deploy.sh\"\n\ndef run(script): return subprocess.run([script])\n\n\ndef test_x():\n    run(ROOT / \"fixtures\" / \"other.sh\")\n"), Some(Low)),
            ("P20 docstring at column 0", format!("{PY_HEAD}\n\ndef test_x():\n    script = ROOT / \"scripts\" / \"deploy.sh\"\n    doc = \"\"\"\nnot code\n\"\"\"\n    subprocess.run([script], check=True)\n"), Some(Medium)),
            ("P30 helper method through self", format!("{PY_HEAD}\nSCRIPT = ROOT / \"scripts\" / \"deploy.sh\"\n\n\nclass TestDeploy:\n    def _invoke(self, cmd):\n        return subprocess.run(cmd, capture_output=True)\n\n    def run_script(self, path):\n        return self._invoke([str(path)])\n\n    def test_x(self):\n        assert self.run_script(SCRIPT).returncode == 0\n"), Some(Medium)),
            ("P31 attribute through the class name", format!("{PY_HEAD}\n\nclass TestDeploy:\n    SCRIPT = ROOT / \"scripts\" / \"deploy.sh\"\n\n    def test_x(self):\n        subprocess.run([str(TestDeploy.SCRIPT)], check=True)\n"), Some(Medium)),
            ("P32 instance attribute is not the module constant", format!("{PY_HEAD}\nSCRIPT = ROOT / \"scripts\" / \"deploy.sh\"\n\n\nclass TestOther:\n    def setup_method(self):\n        self.SCRIPT = ROOT / \"fixtures\" / \"other.sh\"\n\n    def test_x(self):\n        subprocess.run([str(self.SCRIPT)], check=True)\n"), Some(Low)),
            ("P33a attribute of its own class", TWO_CLASSES.to_string(), Some(Medium)),
            ("P21 python -m takes a module", format!("{PY_HEAD}\nSCRIPT = ROOT / \"scripts\" / \"deploy.sh\"\n\ndef test_x():\n    subprocess.run(\"python3 -m \" + str(SCRIPT), shell=True)\n"), Some(Low)),
            ("P22 bash -c runs its command", format!("{PY_HEAD}\nSCRIPT = ROOT / \"scripts\" / \"deploy.sh\"\n\ndef test_x():\n    subprocess.run(\"bash -c \" + str(SCRIPT), shell=True)\n"), Some(Medium)),
        ];
        let cases: Vec<(&str, &str, Option<CoverageMatchTier>)> = cases
            .iter()
            .map(|(name, content, tier)| (*name, content.as_str(), *tier))
            .collect();
        check_tiers("scripts/deploy.sh", "tests/test_deploy.py", &cases);
        // The other class's same-named attribute is only shellchecked.
        assert_eq!(
            pair("scripts/lint.sh", "tests/test_deploy.py", TWO_CLASSES),
            Some(Low)
        );
    }

    /// Paths written where no value is assigned must not break the reader.
    #[test]
    fn a_path_in_an_annotation_or_after_a_keyword_is_not_a_value() {
        for test in [
            "ROUTE: \"scripts/deploy.sh\" = 1\n",
            "else: (\"scripts/deploy.sh\"); x = 1\n",
        ] {
            assert_eq!(
                pair("scripts/deploy.sh", "tests/test_deploy.py", test),
                Some(CoverageMatchTier::Low),
                "{test}"
            );
        }
    }

    /// The review probes for shell tests.
    #[test]
    fn shell_probe_cases_get_their_tier() {
        use CoverageMatchTier::{Low, Medium};
        check_tiers(
            "scripts/deploy.sh",
            "tests/deploy.bats",
            &[
                (
                    "S01 quoted heredoc",
                    "@test \"x\" {\n  cat > \"$BATS_TMPDIR/doc\" <<'EOF'\nbash scripts/deploy.sh\nEOF\n  [ -f \"$BATS_TMPDIR/doc\" ]\n}\n",
                    Some(Low),
                ),
                (
                    "S02 heredoc in a quoted substitution",
                    "@test \"x\" {\n  doc=\"$(cat <<EOF\nbash scripts/deploy.sh\nEOF\n)\"\n  [ -n \"$doc\" ]\n}\n",
                    Some(Low),
                ),
                (
                    "S03 helper above two assigning tests",
                    "run_deploy() {\n  bash \"$SCRIPT\" \"$@\"\n}\n\n@test \"a\" {\n  SCRIPT=\"$BATS_TEST_DIRNAME/../scripts/deploy.sh\"\n  run run_deploy\n}\n\n@test \"b\" {\n  SCRIPT=\"$BATS_TEST_DIRNAME/../scripts/deploy.sh\"\n  run run_deploy --flag\n}\n",
                    Some(Medium),
                ),
                (
                    "S03b one-line helper",
                    "run_deploy() { bash \"$SCRIPT\" \"$@\"; }\n\n@test \"a\" {\n  SCRIPT=\"$BATS_TEST_DIRNAME/../scripts/deploy.sh\"\n  run run_deploy\n}\n\n@test \"b\" {\n  SCRIPT=\"$BATS_TEST_DIRNAME/../scripts/deploy.sh\"\n  run run_deploy\n}\n",
                    Some(Medium),
                ),
                (
                    "S04 direct",
                    "@test \"x\" {\n  run bash \"$BATS_TEST_DIRNAME/../scripts/deploy.sh\" --dry-run\n}\n",
                    Some(Medium),
                ),
                (
                    "S05 heredoc fed to bash",
                    "@test \"x\" {\n  bash <<EOF\n$BATS_TEST_DIRNAME/../scripts/deploy.sh\nEOF\n}\n",
                    Some(Medium),
                ),
                (
                    "S06 backslash delimiter",
                    "@test \"x\" {\n  cat > out <<\\EOF\nbash scripts/deploy.sh\nEOF\n}\n",
                    Some(Low),
                ),
                (
                    "S07 multi-line quote holding a shift",
                    "@test \"x\" {\n  run python3 -c '\nx = 1 << 2\nprint(x)\n'\n  run \"$BATS_TEST_DIRNAME/../scripts/deploy.sh\"\n  [ \"$status\" -eq 0 ]\n}\n",
                    Some(Medium),
                ),
                (
                    "S08 arithmetic shift",
                    "@test \"x\" {\n  n=$(( 1 << 2 ))\n  run \"$BATS_TEST_DIRNAME/../scripts/deploy.sh\" \"$n\"\n}\n",
                    Some(Medium),
                ),
                (
                    "S08b quoted arithmetic shift",
                    "@test \"x\" {\n  n=\"$(( 1 << 2 ))\"\n  run \"$BATS_TEST_DIRNAME/../scripts/deploy.sh\" \"$n\"\n}\n",
                    Some(Medium),
                ),
                (
                    "S09 setup variable",
                    "setup() {\n  SCRIPT=\"$BATS_TEST_DIRNAME/../scripts/deploy.sh\"\n}\n\n@test \"a\" {\n  run \"$SCRIPT\"\n}\n",
                    Some(Medium),
                ),
                (
                    "S10 tab-stripped heredoc",
                    "@test \"x\" {\n\tcat > out <<-EOF\n\tbash scripts/deploy.sh\n\tEOF\n\trun \"$BATS_TEST_DIRNAME/../scripts/deploy.sh\"\n}\n",
                    Some(Medium),
                ),
                (
                    "S13 ANSI-C quote with an escaped apostrophe",
                    "@test \"x\" {\n  printf $'don\\'t\\n'\n  run \"$BATS_TEST_DIRNAME/../scripts/deploy.sh\"\n}\n",
                    Some(Medium),
                ),
                (
                    "S14 arithmetic shift in an if",
                    "@test \"x\" {\n  if (( 1 << 2 )); then\n    run \"$BATS_TEST_DIRNAME/../scripts/deploy.sh\"\n  fi\n}\n",
                    Some(Medium),
                ),
                (
                    "S11 bash -n only parses",
                    "@test \"x\" {\n  run bash -n \"$BATS_TEST_DIRNAME/../scripts/deploy.sh\"\n}\n",
                    Some(Low),
                ),
                (
                    "S12 bash -c runs its command",
                    "@test \"x\" {\n  run bash -c \"$BATS_TEST_DIRNAME/../scripts/deploy.sh\"\n}\n",
                    Some(Medium),
                ),
            ],
        );
    }

    /// Ordinary tests that drive a script, the way projects write them. Run
    /// against the previous revision, none of these may lose its tier.
    #[test]
    fn ordinary_script_tests_keep_their_tier() {
        use CoverageMatchTier::{Low, Medium};
        let py: Vec<(&str, String, Option<CoverageMatchTier>)> = vec![
            ("pytest argv with bash", format!("{PY_HEAD}\ndef test_deploy():\n    subprocess.run([\"bash\", str(ROOT / \"scripts\" / \"deploy.sh\")], check=True)\n"), Some(Medium)),
            ("pytest check_output on a constant", format!("{PY_HEAD}\nSCRIPT = ROOT / \"scripts\" / \"deploy.sh\"\n\ndef test_version():\n    out = subprocess.check_output([SCRIPT, \"--version\"], text=True)\n    assert out\n"), Some(Medium)),
            ("pytest instance attribute (not followed)", format!("{PY_HEAD}\nclass TestDeploy:\n    def setup_method(self):\n        self.script = ROOT / \"scripts\" / \"deploy.sh\"\n\n    def test_runs(self):\n        subprocess.run([self.script], check=True)\n"), Some(Low)),
            ("pytest fixture (not followed)", format!("{PY_HEAD}\nimport pytest\n\n@pytest.fixture\ndef deploy():\n    return ROOT / \"scripts\" / \"deploy.sh\"\n\ndef test_x(deploy):\n    subprocess.run([deploy], check=True)\n"), Some(Low)),
            ("pytest parametrize (not followed)", format!("{PY_HEAD}\nimport pytest\n\n@pytest.mark.parametrize(\"script\", [ROOT / \"scripts\" / \"deploy.sh\"])\ndef test_x(script):\n    subprocess.run([script], check=True)\n"), Some(Low)),
            ("pytest async create_subprocess_exec", format!("{PY_HEAD}\nimport asyncio\nSCRIPT = ROOT / \"scripts\" / \"deploy.sh\"\n\nasync def test_async():\n    proc = await asyncio.create_subprocess_exec(str(SCRIPT), stdout=asyncio.subprocess.PIPE)\n    await proc.wait()\n"), Some(Medium)),
            ("unittest class attribute", format!("{PY_HEAD}\nimport unittest\n\nclass DeployTest(unittest.TestCase):\n    SCRIPT = ROOT / \"scripts\" / \"deploy.sh\"\n\n    def test_runs(self):\n        proc = subprocess.run([\"bash\", str(self.SCRIPT)], capture_output=True)\n        self.assertEqual(proc.returncode, 0)\n"), Some(Medium)),
            ("unittest module constant", format!("{PY_HEAD}\nimport unittest\nSCRIPT = ROOT / \"scripts\" / \"deploy.sh\"\n\nclass DeployTest(unittest.TestCase):\n    def test_runs(self):\n        self.assertEqual(subprocess.call([str(SCRIPT)]), 0)\n"), Some(Medium)),
            ("tox-like run helper with sys.executable", format!("{PY_HEAD}\nSCRIPT = ROOT / \"scripts\" / \"deploy.sh\"\n\ndef run_script(*args):\n    return subprocess.run([sys.executable, str(SCRIPT), *args], capture_output=True, text=True)\n\ndef test_help():\n    assert run_script(\"--help\").returncode == 0\n"), Some(Medium)),
            ("argv in a local, run by Popen", format!("{PY_HEAD}\ndef test_popen():\n    cmd = [\"bash\", str(ROOT / \"scripts\" / \"deploy.sh\")]\n    with subprocess.Popen(cmd, stdout=subprocess.PIPE) as proc:\n        proc.wait()\n"), Some(Medium)),
            ("Popen context manager", format!("{PY_HEAD}\nSCRIPT = ROOT / \"scripts\" / \"deploy.sh\"\n\ndef test_popen():\n    with subprocess.Popen([SCRIPT], stdout=subprocess.PIPE) as proc:\n        assert proc.wait() == 0\n"), Some(Medium)),
            ("shell=True command line with arguments", format!("{PY_HEAD}\ndef test_shell():\n    subprocess.run(f\"{{ROOT}}/scripts/deploy.sh --dry-run\", shell=True, check=True)\n"), None),
            ("shell=True command line", format!("{PY_HEAD}\ndef test_shell():\n    subprocess.run(f\"{{ROOT}}/scripts/deploy.sh\", shell=True, check=True)\n"), Some(Medium)),
            ("os.system with bash", format!("{PY_HEAD}\nSCRIPT = ROOT / \"scripts\" / \"deploy.sh\"\n\ndef test_system():\n    assert os.system(\"bash \" + str(SCRIPT)) == 0\n"), Some(Medium)),
            ("os.path.join into a local", "import os, subprocess\nROOT = os.path.dirname(os.path.dirname(__file__))\n\ndef test_join():\n    path = os.path.join(ROOT, \"scripts\", \"deploy.sh\")\n    subprocess.call([path])\n".to_string(), Some(Medium)),
            ("sh -c with an f-string", format!("{PY_HEAD}\ndef test_sh():\n    subprocess.run([\"sh\", \"-c\", f\"{{ROOT}}/scripts/deploy.sh\"])\n"), Some(Low)),
            ("exists check only", format!("{PY_HEAD}\ndef test_exists():\n    assert (ROOT / \"scripts\" / \"deploy.sh\").exists()\n"), Some(Low)),
            ("executable bit only", format!("{PY_HEAD}\nSCRIPT = ROOT / \"scripts\" / \"deploy.sh\"\n\ndef test_mode():\n    assert os.access(SCRIPT, os.X_OK)\n"), Some(Low)),
            ("passed in env only", format!("{PY_HEAD}\nSCRIPT = ROOT / \"scripts\" / \"deploy.sh\"\n\ndef test_env():\n    subprocess.run([\"true\"], env={{\"SCRIPT\": str(SCRIPT)}})\n"), Some(Low)),
            ("read as text only", format!("{PY_HEAD}\nSCRIPT = ROOT / \"scripts\" / \"deploy.sh\"\n\ndef test_text():\n    assert \"set -e\" in SCRIPT.read_text()\n"), Some(Low)),
            ("nested helper call", format!("{PY_HEAD}\nSCRIPT = ROOT / \"scripts\" / \"deploy.sh\"\n\ndef _run(cmd):\n    return subprocess.run(cmd, capture_output=True)\n\ndef run_deploy():\n    return _run([str(SCRIPT)])\n\ndef test_x():\n    assert run_deploy().returncode == 0\n"), Some(Medium)),
            ("run_path of a script", format!("{PY_HEAD}\nimport runpy\n\ndef test_main():\n    runpy.run_path(str(ROOT / \"scripts\" / \"deploy.sh\"), run_name=\"__main__\")\n"), Some(Medium)),
            ("monkeypatched path only", format!("{PY_HEAD}\ndef test_patch(monkeypatch):\n    monkeypatch.setattr(\"deploy.SCRIPT\", ROOT / \"scripts\" / \"deploy.sh\")\n"), Some(Low)),
        ];
        let py: Vec<(&str, &str, Option<CoverageMatchTier>)> = py
            .iter()
            .map(|(name, content, tier)| (*name, content.as_str(), *tier))
            .collect();
        check_tiers("scripts/deploy.sh", "tests/test_deploy.py", &py);
        check_tiers(
            "scripts/deploy.sh",
            "tests/deploy.bats",
            &[
                (
                    "bats run with options",
                    "@test \"help\" {\n  run \"$BATS_TEST_DIRNAME/../scripts/deploy.sh\" --help\n  [ \"$status\" -eq 0 ]\n}\n",
                    Some(Medium),
                ),
                (
                    "bats setup variable",
                    "setup() {\n  SCRIPT=\"$BATS_TEST_DIRNAME/../scripts/deploy.sh\"\n}\n\n@test \"runs\" {\n  run \"$SCRIPT\" --dry-run\n  [ \"$status\" -eq 0 ]\n}\n",
                    Some(Medium),
                ),
                (
                    "bats source",
                    "setup() {\n  source \"$BATS_TEST_DIRNAME/../scripts/deploy.sh\"\n}\n",
                    Some(Medium),
                ),
                (
                    "bats timeout",
                    "@test \"t\" {\n  run timeout 30 \"$BATS_TEST_DIRNAME/../scripts/deploy.sh\"\n}\n",
                    Some(Medium),
                ),
                (
                    "bats pipeline in a command string",
                    "@test \"t\" {\n  run bash -c \"echo y | $BATS_TEST_DIRNAME/../scripts/deploy.sh\"\n}\n",
                    None,
                ),
                (
                    "bats if guard",
                    "@test \"t\" {\n  if bash \"$BATS_TEST_DIRNAME/../scripts/deploy.sh\"; then\n    true\n  fi\n}\n",
                    Some(Medium),
                ),
                (
                    "bats chmod only",
                    "@test \"t\" {\n  chmod +x \"$BATS_TEST_DIRNAME/../scripts/deploy.sh\"\n}\n",
                    Some(Low),
                ),
                (
                    "bats copy only",
                    "@test \"t\" {\n  cp \"$BATS_TEST_DIRNAME/../scripts/deploy.sh\" \"$BATS_TMPDIR/\"\n}\n",
                    Some(Low),
                ),
                (
                    "bats executable check",
                    "@test \"t\" {\n  [ -x \"$BATS_TEST_DIRNAME/../scripts/deploy.sh\" ]\n}\n",
                    Some(Low),
                ),
                (
                    "bats run with a comment",
                    "@test \"t\" {\n  # runs the deploy script\n  run \"$BATS_TEST_DIRNAME/../scripts/deploy.sh\" # dry run\n}\n",
                    Some(Medium),
                ),
            ],
        );
        check_tiers(
            "scripts/deploy.sh",
            "tests/deploy-test.sh",
            &[
                (
                    "plain sh run",
                    "#!/bin/sh\nset -eu\nROOT=$(cd \"$(dirname \"$0\")/..\" && pwd)\nsh \"$ROOT/scripts/deploy.sh\" >/dev/null\n",
                    Some(Medium),
                ),
                (
                    "plain sh dot-source",
                    "#!/bin/sh\n. \"$ROOT/scripts/deploy.sh\"\n",
                    Some(Medium),
                ),
                (
                    "plain sh env prefix",
                    "#!/bin/sh\nenv -i PATH=\"$PATH\" \"$ROOT/scripts/deploy.sh\"\n",
                    Some(Medium),
                ),
                (
                    "plain sh piped into the script",
                    "#!/bin/sh\necho yes | \"$ROOT/scripts/deploy.sh\"\n",
                    Some(Medium),
                ),
                (
                    "plain sh variable",
                    "#!/bin/sh\nDEPLOY=\"$ROOT/scripts/deploy.sh\"\n\"$DEPLOY\" --check\n",
                    Some(Medium),
                ),
                (
                    "plain sh function",
                    "#!/bin/sh\nrun_it() {\n  \"$DEPLOY\" \"$@\"\n}\nDEPLOY=\"$ROOT/scripts/deploy.sh\"\nrun_it --check\n",
                    Some(Medium),
                ),
            ],
        );
    }

    /// A chain of helpers where each calls the previous one twice reads one
    /// variable, not one per path through the chain.
    #[test]
    fn a_helper_chain_costs_work_linear_in_its_length() {
        let chain = |levels: usize| {
            let mut source = String::from("f0() {\n  bash \"$SCRIPT\"\n}\n");
            for level in 1..levels {
                source.push_str(&format!(
                    "f{level}() {{\n  f{p}\n  f{p}\n}}\n",
                    p = level - 1
                ));
            }
            source.push_str(&format!(
                "@test \"x\" {{\n  SCRIPT=\"$BATS_TEST_DIRNAME/../scripts/deploy.sh\"\n  run f{}\n}}\n",
                levels - 1
            ));
            source
        };
        let measure = |levels: usize| {
            let source = chain(levels);
            work_of(|| {
                let literals = shell_path_literals(&source);
                assert!(literals.iter().all(|literal| literal.run), "{levels}");
            })
        };
        let short = measure(12);
        let long = measure(24);
        assert!(
            long <= short * 3,
            "{short} steps for 12 levels, {long} for 24"
        );
    }

    /// Every char-boundary prefix of non-ASCII Python and shell tests: no
    /// scanner may panic, whatever it cuts through.
    #[test]
    fn scanners_survive_every_prefix_of_non_ascii_tests() {
        let samples = [
            "import subprocess\n# żółw → ścieżka\nŚCIEŻKA = ROOT / \"skrypty\" / \"żółw.sh\"\nROUTE: \"scripts/deploy.sh\" = 1\nclass T:\n    def test_ą(self, x=\"ę\"): return subprocess.run([str(self.ŚCIEŻKA)], text=\"\"\"łódź\n\"\"\")\n",
            "@test \"zażółć\" {\n  out=\"$(cat <<'KONIEC'\nbash \"$ROOT/skrypty/gęś.sh\" ← ✓\nKONIEC\n)\"\n  run python3 -c '\nx = 1 << 2  # ą\n'\n  f() { bash \"$Ś\" \"$@\"; }\n  run f\n}\n",
        ];
        for sample in samples {
            for (end, _) in sample.char_indices().chain([(sample.len(), ' ')]) {
                let prefix = &sample[..end];
                let _ = python_path_literals(prefix);
                let _ = shell_path_literals(prefix);
            }
        }
    }

    fn work_of(run: impl FnOnce()) -> usize {
        WORK.with(|work| work.set(0));
        run();
        WORK.with(|work| work.get())
    }

    /// The analysis does a bounded amount of work per test: four times the
    /// tests may cost about four times the steps, never the sixteen times a
    /// rescan per read would.
    #[test]
    fn reading_a_test_file_costs_work_linear_in_its_size() {
        let local_vars = |n: usize| {
            let mut source = String::from(
                "import subprocess\nfrom pathlib import Path\nROOT = Path(__file__).parent\n\n",
            );
            for i in 0..n {
                source.push_str(&format!("def test_{i}():\n    script = ROOT / \"scripts\" / \"t{i}.sh\"\n    subprocess.run([script], check=True)\n\n"));
            }
            source
        };
        let big_list = |n: usize| {
            let mut source = String::from("import subprocess\nPATHS = [\n");
            for i in 0..n {
                source.push_str(&format!("    \"scripts/x{i}.sh\",\n"));
            }
            source + "]\n"
        };
        let bats = |n: usize| {
            let mut source = String::from("run_it() { bash \"$SCRIPT\"; }\n");
            for i in 0..n {
                source.push_str(&format!("@test \"t{i}\" {{\n  SCRIPT=\"$BATS_TEST_DIRNAME/../scripts/t{i}.sh\"\n  run run_it\n}}\n"));
            }
            source
        };
        for (name, build, python) in [
            (
                "local variables",
                &local_vars as &dyn Fn(usize) -> String,
                true,
            ),
            ("one long list", &big_list, true),
            ("bats helper", &bats, false),
        ] {
            let measure = |n: usize| {
                let source = build(n);
                work_of(|| {
                    let literals = if python {
                        python_path_literals(&source)
                    } else {
                        shell_path_literals(&source)
                    };
                    assert_eq!(literals.len(), n, "{name}");
                    if name != "one long list" {
                        assert!(literals.iter().all(|literal| literal.run), "{name}");
                    }
                })
            };
            let small = measure(250);
            let large = measure(1000);
            assert!(
                large <= small * 5,
                "{name}: {small} steps for 250 tests, {large} for 1000"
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
