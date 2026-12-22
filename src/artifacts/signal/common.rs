//! Shared types and helpers used across signal modules.

use crate::regression::tests::{
    is_code_file as regression_is_code_file, is_config_like as regression_is_config_like,
    is_test_file,
};
use std::path::Path;

/// Churn threshold above which a file is considered a hotspot.
pub const HOTSPOT_THRESHOLD: usize = 80;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReviewFileCategory {
    Code,
    Test,
    Config,
    Asset,
    I18n,
    NonCode,
}

pub(crate) fn classify_review_file(path: &str) -> ReviewFileCategory {
    let lower = path.to_lowercase();
    let fname = Path::new(&lower)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");

    // Image assets
    if lower.ends_with(".webp")
        || lower.ends_with(".png")
        || lower.ends_with(".jpg")
        || lower.ends_with(".jpeg")
        || lower.ends_with(".gif")
        || lower.ends_with(".svg")
        || lower.ends_with(".ico")
        || lower.ends_with(".bmp")
        || lower.ends_with(".avif")
    {
        return ReviewFileCategory::Asset;
    }

    // i18n / locale files
    if (lower.contains("/locales/") || lower.contains("/i18n/") || lower.contains("/translations/"))
        && lower.ends_with(".json")
    {
        return ReviewFileCategory::I18n;
    }

    if is_test_file(path) {
        return ReviewFileCategory::Test;
    }

    if regression_is_code_file(path) && !regression_is_config_like(path) {
        return ReviewFileCategory::Code;
    }

    if regression_is_config_like(path)
        || lower.ends_with(".lock")
        || lower == "package-lock.json"
        || lower == "pnpm-lock.yaml"
        || lower == "yarn.lock"
        || lower.ends_with(".yaml")
        || lower.ends_with(".yml")
        || lower.ends_with(".toml")
        || lower.ends_with(".config.js")
        || lower.ends_with(".config.ts")
        || lower.ends_with(".config.mjs")
        || matches!(
            fname,
            "package.json"
                | "tsconfig.json"
                | ".eslintrc.json"
                | ".prettierrc"
                | ".prettierrc.json"
                | ".editorconfig"
                | "babel.config.js"
                | "jest.config.js"
                | "jest.config.ts"
                | "vitest.config.ts"
                | "vite.config.ts"
                | "webpack.config.js"
                | "rollup.config.js"
                | "tailwind.config.js"
                | "postcss.config.js"
                | ".gitignore"
                | ".dockerignore"
                | "dockerfile"
                | "docker-compose.yml"
                | "docker-compose.yaml"
                | "makefile"
                | ".env.example"
        )
    {
        return ReviewFileCategory::Config;
    }

    ReviewFileCategory::NonCode
}

/// Whether a path can carry a legacy public-API declaration.
///
/// The regression classifier intentionally treats `index.ts`-style barrel
/// files as config-like because coverage does not require a matching test for a
/// re-export-only barrel. That distinction must not erase their exports from
/// the diff-only public API signal: a barrel is one of the most likely places
/// for an externally callable TypeScript function to live.
pub(crate) fn is_public_api_candidate(path: &str) -> bool {
    match classify_review_file(path) {
        ReviewFileCategory::Code => true,
        // `is_config_like` labels only these four TypeScript/JavaScript barrel
        // names as Config. Keep that coverage-specific decision, but admit
        // their public exports here. Test paths retain their Test category even
        // when they have an `index.*` basename and must not cross this boundary.
        ReviewFileCategory::Config => is_js_ts_path(path) && is_js_ts_barrel_entry_point(path),
        ReviewFileCategory::Test
        | ReviewFileCategory::Asset
        | ReviewFileCategory::I18n
        | ReviewFileCategory::NonCode => false,
    }
}

fn is_js_ts_barrel_entry_point(path: &str) -> bool {
    matches!(
        Path::new(path)
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("index.ts" | "index.js" | "index.tsx" | "index.jsx")
    )
}

/// Retain only JS/TS file sections from a unified Git patch.
///
/// The legacy API analyzers remain the JavaScript/TypeScript backend in 0.8,
/// but Rust production truth is revision-backed. Filtering before invoking the
/// legacy analyzer makes that boundary structural: Rust patch lines never enter
/// the legacy parser and cannot become a second source of Rust facts.
///
/// Each kept section is rewritten to the simple header shape the legacy parsers
/// read; a copy section keeps its `copy from` line ([`LegacyPatchSides`]).
pub(crate) fn js_ts_patch_sections(patch: &str) -> String {
    let mut output = String::new();
    let mut section = String::new();
    let mut paths = None;

    for line in patch.split_inclusive('\n') {
        if line.starts_with("diff --git ") {
            flush_js_ts_section(&mut output, &section, paths.take());
            section.clear();
            paths = parse_diff_git_paths(line);
        }
        section.push_str(line);
    }
    flush_js_ts_section(&mut output, &section, paths);
    output
}

fn flush_js_ts_section(output: &mut String, section: &str, header_paths: Option<(String, String)>) {
    let Some((header_old, header_new)) = header_paths else {
        return;
    };

    let mut old_marker = None;
    let mut new_marker = None;
    let mut marker_error = false;
    let mut new_file = false;
    let mut deleted_file = false;
    let mut copy = false;
    let mut has_hunk_or_change_content = false;
    let mut in_hunk = false;
    for line in section.lines() {
        if line.starts_with("copy from ") && !in_hunk {
            copy = true;
        } else if let Some(value) = line.strip_prefix("--- ").filter(|_| !in_hunk) {
            if old_marker.is_some() {
                marker_error = true;
            } else {
                old_marker = Some(parse_patch_marker(value, &header_old));
            }
        } else if let Some(value) = line.strip_prefix("+++ ").filter(|_| !in_hunk) {
            if new_marker.is_some() {
                marker_error = true;
            } else {
                new_marker = Some(parse_patch_marker(value, &header_new));
            }
        } else if line.starts_with("new file mode ") {
            new_file = true;
        } else if line.starts_with("deleted file mode ") {
            deleted_file = true;
        } else if line.starts_with("@@") {
            in_hunk = true;
            has_hunk_or_change_content = true;
        } else if (line.starts_with('+') && !line.starts_with("+++"))
            || (line.starts_with('-') && !line.starts_with("---"))
        {
            has_hunk_or_change_content = true;
        }
    }

    if marker_error {
        return;
    }
    let Some((old_path, new_path)) = coherent_patch_paths(
        &header_old,
        &header_new,
        old_marker,
        new_marker,
        new_file,
        deleted_file,
        has_hunk_or_change_content,
    ) else {
        return;
    };

    let old_js = old_path.as_deref().is_some_and(is_js_ts_path);
    let new_js = new_path.as_deref().is_some_and(is_js_ts_path);
    if !old_js && !new_js {
        return;
    }

    // The legacy parsers understand the simple `a/… b/…` header shape. Emit a
    // normalized JS/TS identity even when Git quoted the original path, or when
    // a cross-language rename makes one side non-JS. This prevents either
    // parser from seeing Rust lines while keeping the surviving JS side named.
    let current_path = if new_js {
        new_path.as_deref().expect("new JS path")
    } else {
        old_path.as_deref().expect("old JS path")
    };
    let current_path = legacy_safe_patch_path(current_path);
    output.push_str(&format!("diff --git a/{current_path} b/{current_path}\n"));
    // A copy leaves its source in place: the parsers must know that the
    // removed lines of this section remove nothing.
    if copy && let Some(old_path) = &old_path {
        output.push_str(&format!("copy from {}\n", legacy_safe_patch_path(old_path)));
    }
    output.push_str(&format!(
        "--- {}\n",
        (if old_js { old_path.as_deref() } else { None })
            .map(|path| format!("a/{}", legacy_safe_patch_path(path)))
            .unwrap_or_else(|| "/dev/null".to_owned())
    ));
    output.push_str(&format!(
        "+++ {}\n",
        (if new_js { new_path.as_deref() } else { None })
            .map(|path| format!("b/{}", legacy_safe_patch_path(path)))
            .unwrap_or_else(|| "/dev/null".to_owned())
    ));

    let mut last_change_kept = false;
    let mut in_hunk = false;
    for line in section.lines() {
        if line.starts_with("@@") {
            in_hunk = true;
            output.push_str(line);
            output.push('\n');
            last_change_kept = false;
        } else if !in_hunk && (line.starts_with("--- ") || line.starts_with("+++ ")) {
            continue;
        } else if line.starts_with('-') {
            last_change_kept = old_js;
            if old_js {
                output.push_str(line);
                output.push('\n');
            }
        } else if line.starts_with('+') {
            last_change_kept = new_js;
            if new_js {
                output.push_str(line);
                output.push('\n');
            }
        } else if line == "\\ No newline at end of file" {
            if last_change_kept {
                output.push_str(line);
                output.push('\n');
            }
        } else if old_js && new_js && (line.starts_with(' ') || line.is_empty()) {
            output.push_str(line);
            output.push('\n');
            last_change_kept = false;
        }
    }
}

/// The file each side of one legacy diff section belongs to.
///
/// `diff --git` opens a section, and the `--- a/…` and `+++ b/…` markers
/// before its first hunk name its old and its new side. The two differ in a
/// rename: a removed line belongs to the old path and an added line to the
/// new one, so an export the old module loses is not paired away with its
/// re-addition under the new path. A section without markers keeps the two
/// paths of its header, and a `/dev/null` side keeps them too: it has no
/// lines.
///
/// A copy section (`copy from` in its header) is different: its old side is
/// a file that still exists, and a removed line only says how the new copy
/// differs from it. [`copy`](Self::copy) is set for such a section, and its
/// removed lines remove nothing.
#[derive(Debug, Default)]
pub(crate) struct LegacyPatchSides {
    pub(crate) old: String,
    pub(crate) new: String,
    /// The current section copies its old side, which it leaves in place.
    pub(crate) copy: bool,
    in_hunk: bool,
}

/// A header line [`LegacyPatchSides::read`] took.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LegacyPatchHeader {
    /// A `diff --git` line: a new section starts.
    Section,
    /// A `---` or `+++` side marker, or the `copy from` line, of the current
    /// section.
    Marker,
}

impl LegacyPatchSides {
    /// Take a section's header lines. Any other line, a hunk's content
    /// included, returns `None` and is left to the caller.
    pub(crate) fn read(&mut self, line: &str) -> Option<LegacyPatchHeader> {
        if let Some(rest) = line.strip_prefix("diff --git a/") {
            if let Some(space_idx) = rest.find(" b/") {
                self.old = rest[..space_idx].to_owned();
                self.new = rest[space_idx + 3..].to_owned();
            }
            self.copy = false;
            self.in_hunk = false;
            return Some(LegacyPatchHeader::Section);
        }
        if line.starts_with("@@") {
            self.in_hunk = true;
        }
        if self.in_hunk {
            return None;
        }
        if line.starts_with("copy from ") {
            self.copy = true;
            return Some(LegacyPatchHeader::Marker);
        }
        let marker_path = |path: &str| path.split('\t').next().unwrap_or(path).to_owned();
        if let Some(path) = line.strip_prefix("--- a/") {
            self.old = marker_path(path);
        } else if let Some(path) = line.strip_prefix("+++ b/") {
            self.new = marker_path(path);
        } else if !line.starts_with("--- ") && !line.starts_with("+++ ") {
            return None;
        }
        Some(LegacyPatchHeader::Marker)
    }
}

fn legacy_safe_patch_path(path: &str) -> String {
    path.replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t")
}

fn parse_diff_git_paths(line: &str) -> Option<(String, String)> {
    let mut rest = line.strip_prefix("diff --git ")?.trim_end();
    if !rest.starts_with('"') {
        for (old_prefix, separator, new_prefix) in [
            ("a/", " b/", "b/"),
            ("i/", " w/", "w/"),
            ("c/", " w/", "w/"),
            ("c/", " i/", "i/"),
            ("c/", " c/", "c/"),
            ("o/", " w/", "w/"),
        ] {
            if !rest.starts_with(old_prefix) {
                continue;
            }
            if let Some(index) = rest.rfind(separator) {
                let old = rest[..index].trim_end();
                let new = &rest[index + 1..];
                if new.starts_with(new_prefix) {
                    return strip_git_side_prefixes(old, new)
                        .map(|(old, new)| (old.to_owned(), new.to_owned()));
                }
            }
        }
    }
    let old = parse_git_path_token(&mut rest)?;
    let new = parse_git_path_token(&mut rest)?;
    if !rest.trim().is_empty() {
        return None;
    }
    strip_git_side_prefixes(&old, &new).map(|(old, new)| (old.to_owned(), new.to_owned()))
}

/// Parse the new-side repo-relative path from a `diff --git` header.
///
/// Supports standard `a/`/`b/` prefixes, `diff.mnemonicPrefix` (`c/`/`i/`/`w/`/`o/`),
/// `diff.noprefix`, C-quoted paths, and repo paths that literally begin with `b/`.
pub(super) fn parse_diff_git_target_path(line: &str) -> Option<String> {
    let mut rest = line.strip_prefix("diff --git ")?.trim_end();
    if !rest.contains('"') {
        for (old_pref, sep, new_pref) in [
            ("a/", " b/", "b/"),
            ("i/", " w/", "w/"),
            ("c/", " w/", "w/"),
            ("c/", " i/", "i/"),
            ("o/", " w/", "w/"),
        ] {
            if !rest.starts_with(old_pref) {
                continue;
            }
            let mut single_match: Option<&str> = None;
            let mut match_count = 0usize;
            for (index, _) in rest.match_indices(sep) {
                let old_path = rest[..index].strip_prefix(old_pref);
                let new_path = rest[index + 1..].strip_prefix(new_pref);
                if let (Some(old_path), Some(new_path)) = (old_path, new_path)
                    && !old_path.is_empty()
                    && !new_path.is_empty()
                {
                    if old_path == new_path {
                        return Some(new_path.to_owned());
                    }
                    match_count += 1;
                    single_match = Some(new_path);
                }
            }
            if match_count == 1 {
                return single_match.map(str::to_owned);
            }
            if match_count > 1 {
                // Ambiguous unquoted rename whose path contains the side separator
                // (e.g. ` b/`): let the subsequent `+++ ` header establish the target path.
                return None;
            }
        }
        // `diff.noprefix = true` same-path header (including paths with spaces or
        // literal `b/` prefixes such as `diff --git src/a b/widget.rs src/a b/widget.rs`).
        if rest.len() >= 3 && rest.len() % 2 == 1 {
            let mid = rest.len() / 2;
            if rest.as_bytes()[mid] == b' ' && rest[..mid] == rest[mid + 1..] {
                return Some(rest[mid + 1..].to_owned());
            }
        }
    }
    let old = parse_git_path_token(&mut rest)?;
    let new = parse_git_path_token(&mut rest)?;
    if !rest.trim().is_empty() {
        return None;
    }
    let prefix_of = |p: &str| -> Option<u8> {
        let bytes = p.as_bytes();
        if bytes.len() > 2
            && bytes[1] == b'/'
            && matches!(bytes[0], b'a' | b'b' | b'c' | b'i' | b'w' | b'o')
        {
            Some(bytes[0])
        } else {
            None
        }
    };
    // Prefixed diffs always pair two distinct side prefixes (`a/`/`b/`, `i/`/`w/`,
    // `c/`/`w/`, `c/`/`i/`, `o/`/`w/`). When `diff.noprefix = true` on a file
    // literally inside `b/`, both sides start with `b/` and must not be stripped.
    if let (Some(old_p), Some(new_p)) = (prefix_of(&old), prefix_of(&new))
        && old_p != new_p
    {
        return Some(new[2..].to_owned());
    }
    Some(new)
}

/// Parse the target repo-relative path from a `+++ ` unified diff header.
///
/// Uses `diff_git_target` (when established by a preceding `diff --git` line)
/// to disambiguate `diff.noprefix = true` and paths literally starting with `b/`.
/// Returns `None` for `/dev/null` or headers that contradict `diff_git_target`.
pub(super) fn parse_plus_header_path(line: &str, diff_git_target: Option<&str>) -> Option<String> {
    let raw = line.strip_prefix("+++ ")?.trim_end_matches('\r');
    if raw.split('\t').next().unwrap_or(raw) == "/dev/null" {
        return None;
    }
    let decoded = if raw.starts_with('"') {
        let mut rest = raw;
        let path = parse_git_path_token(&mut rest)?;
        if !rest.is_empty() && !rest.starts_with('\t') {
            return None;
        }
        path
    } else {
        raw.split('\t').next()?.to_owned()
    };
    if decoded.is_empty() {
        return None;
    }
    if let Some(expected) = diff_git_target {
        if decoded == expected {
            return Some(decoded);
        }
        if matches!(
            decoded.get(..2),
            Some("b/" | "c/" | "i/" | "w/" | "o/" | "a/")
        ) && &decoded[2..] == expected
        {
            return Some(expected.to_owned());
        }
        return None;
    }
    if decoded.len() > 2
        && matches!(
            decoded.get(..2),
            Some("b/" | "c/" | "i/" | "w/" | "o/" | "a/")
        )
    {
        return Some(decoded[2..].to_owned());
    }
    Some(decoded)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PatchMarker {
    Path(String),
    DevNull,
    Invalid,
}

fn parse_patch_marker(value: &str, expected_path: &str) -> PatchMarker {
    let value = value.trim_end();
    if value == "/dev/null" {
        return PatchMarker::DevNull;
    }
    let path = if value.starts_with('"') {
        let mut rest = value;
        let Some(path) = parse_git_path_token(&mut rest) else {
            return PatchMarker::Invalid;
        };
        if !rest.is_empty() && !rest.starts_with('\t') {
            return PatchMarker::Invalid;
        }
        path
    } else {
        let Some(path) = value.split('\t').next() else {
            return PatchMarker::Invalid;
        };
        path.to_owned()
    };
    if path == expected_path {
        return PatchMarker::Path(path);
    }
    for prefix in ["a/", "b/", "c/", "i/", "w/", "o/"] {
        if let Some(path) = path.strip_prefix(prefix)
            && path == expected_path
        {
            return PatchMarker::Path(path.to_owned());
        }
    }
    PatchMarker::Invalid
}

/// Resolve the section's effective sides without allowing hunk markers to
/// replace the identity established by `diff --git`. Any marker/header
/// disagreement discards the whole section, so malformed input cannot move a
/// Rust deletion into the legacy JS/TS analyzers.
fn coherent_patch_paths(
    header_old: &str,
    header_new: &str,
    old_marker: Option<PatchMarker>,
    new_marker: Option<PatchMarker>,
    new_file: bool,
    deleted_file: bool,
    has_hunk_or_change_content: bool,
) -> Option<(Option<String>, Option<String>)> {
    if new_file && deleted_file {
        return None;
    }

    match (old_marker, new_marker) {
        (None, None) => {
            if has_hunk_or_change_content {
                return None;
            }
            if (new_file || deleted_file) && header_old != header_new {
                return None;
            }
            if new_file {
                Some((None, Some(header_new.to_owned())))
            } else if deleted_file {
                Some((Some(header_old.to_owned()), None))
            } else {
                Some((Some(header_old.to_owned()), Some(header_new.to_owned())))
            }
        }
        (Some(old), Some(new)) => match (old, new) {
            (PatchMarker::Path(old), PatchMarker::Path(new))
                if !new_file && !deleted_file && old == header_old && new == header_new =>
            {
                Some((Some(header_old.to_owned()), Some(header_new.to_owned())))
            }
            (PatchMarker::DevNull, PatchMarker::Path(new))
                if new_file && !deleted_file && header_old == header_new && new == header_new =>
            {
                Some((None, Some(header_new.to_owned())))
            }
            (PatchMarker::Path(old), PatchMarker::DevNull)
                if deleted_file && !new_file && header_old == header_new && old == header_old =>
            {
                Some((Some(header_old.to_owned()), None))
            }
            _ => None,
        },
        _ => None,
    }
}

fn strip_git_side_prefixes<'a>(old: &'a str, new: &'a str) -> Option<(&'a str, &'a str)> {
    let (old_prefix, new_prefix) = (git_side_prefix(old)?, git_side_prefix(new)?);
    let supported_pair = matches!(
        (old_prefix, new_prefix),
        ("a/", "b/") | ("i/", "w/") | ("c/", "w/") | ("c/", "i/") | ("c/", "c/") | ("o/", "w/")
    );
    supported_pair.then_some((&old[2..], &new[2..]))
}

fn git_side_prefix(path: &str) -> Option<&str> {
    matches!(path.get(..2), Some("a/" | "b/" | "c/" | "i/" | "w/" | "o/")).then(|| &path[..2])
}

/// Parse one Git path token, including the C-style quoted form emitted when a
/// path contains whitespace, quotes, backslashes, or non-ASCII bytes.
pub(crate) fn parse_git_path_token(input: &mut &str) -> Option<String> {
    *input = input.trim_start();
    if !input.starts_with('"') {
        let end = input.find(char::is_whitespace).unwrap_or(input.len());
        let token = input[..end].to_owned();
        *input = &input[end..];
        return Some(token);
    }

    let bytes = input.as_bytes();
    let mut decoded = Vec::new();
    let mut index = 1usize;
    while index < bytes.len() {
        match bytes[index] {
            b'"' => {
                *input = &input[index + 1..];
                return Some(String::from_utf8_lossy(&decoded).into_owned());
            }
            b'\\' => {
                index += 1;
                let escaped = *bytes.get(index)?;
                if escaped.is_ascii_digit() && escaped < b'8' {
                    let mut value = 0u16;
                    let mut digits = 0;
                    while digits < 3
                        && index < bytes.len()
                        && bytes[index].is_ascii_digit()
                        && bytes[index] < b'8'
                    {
                        value = value * 8 + u16::from(bytes[index] - b'0');
                        index += 1;
                        digits += 1;
                    }
                    decoded.push(value as u8);
                    continue;
                }
                decoded.push(match escaped {
                    b'a' => 0x07,
                    b'b' => 0x08,
                    b't' => b'\t',
                    b'n' => b'\n',
                    b'v' => 0x0b,
                    b'f' => 0x0c,
                    b'r' => b'\r',
                    other => other,
                });
                index += 1;
            }
            byte => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    None
}

pub(super) fn is_js_ts_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    [".js", ".jsx", ".ts", ".tsx", ".mjs", ".cjs", ".mts", ".cts"]
        .iter()
        .any(|extension| lower.ends_with(extension))
}

/// One exported JS/TS declaration, as far as a single diff line shows it.
///
/// The legacy JS/TS analyzers read declarations line by line, so a formatter
/// rewriting an export whose contract did not change (an arrow function's
/// `=> {` block body turned into an `=>` expression body, a re-spaced
/// parameter list, a trailing comma) surfaced as the removal of the export plus
/// the addition of a "new" one. Pairing the two sides needs what importers bind
/// to, the name in its namespace, and a form of the declaration that leaves
/// formatting and implementation out of the comparison.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct JsTsExport {
    /// The binding importers use: the declared name, or `default`.
    pub(crate) name: String,
    /// `interface` and `type` declarations live in TypeScript's type
    /// namespace, where a value export may carry the same name.
    pub(crate) type_only: bool,
    /// The declaration without formatting, comments or implementation. Two
    /// sides with equal forms export the same contract as far as the line
    /// shows; the reported text stays the line as written.
    pub(crate) contract: String,
}

/// Recognize an exported declaration on one line of the JS/TS file `file`.
///
/// Re-export lists (`export { a } from`, `export * from`), `export =` and
/// destructured bindings have no single declared name and return `None`, so
/// they keep their unpaired treatment.
pub(crate) fn js_ts_export(file: &str, line: &str) -> Option<JsTsExport> {
    let line = line.trim();
    let jsx = js_ts_path_allows_jsx(file);
    let declaration = strip_js_keyword(line, "export")?;
    if let Some(value) = strip_js_keyword(declaration, "default") {
        return Some(JsTsExport {
            name: "default".to_owned(),
            type_only: false,
            contract: js_ts_export_contract(line, js_default_kind(value), jsx),
        });
    }
    let (kind, name) = js_ts_declaration(declaration)?;
    Some(JsTsExport {
        name,
        type_only: kind == JsDeclKind::Type,
        contract: js_ts_export_contract(line, kind, jsx),
    })
}

/// Whether a trimmed diff line of `file` is an `export` statement, as both API
/// artifacts collect them: a line opening with the `export` keyword and a
/// declaration, re-export list, star or assignment, or any other spelling
/// [`js_ts_export`] reads as an exported declaration. A line that cannot pair
/// keeps its removal or addition in both artifacts.
pub(crate) fn is_js_ts_export_line(file: &str, trimmed: &str) -> bool {
    let unpaired_export = trimmed.strip_prefix("export").is_some_and(|mut rest| {
        let mut separated = rest.starts_with(char::is_whitespace);
        rest = rest.trim_start();
        while let Some(comment) = rest.strip_prefix("/*") {
            let Some(end) = comment.find("*/") else {
                return false;
            };
            separated = true;
            rest = comment[end + 2..].trim_start();
        }
        separated || matches!(rest.chars().next(), Some('{' | '*' | '='))
    });
    unpaired_export || js_ts_export(file, trimmed).is_some()
}

/// Returns true only for the narrow TypeScript form where one simple optional
/// parameter is appended to an otherwise identical named export function
/// implementation (with a function body on the line).
///
/// This is a call-compatible extension for existing callers, but it does not
/// prove semantic compatibility. Any nested type syntax, default value,
/// rest parameter, bodyless overload or ambient `declare function` signature,
/// or reordering stays outside this helper and therefore keeps the existing
/// conservative changed-signature observation.
pub(crate) fn js_ts_added_simple_optional_trailing_parameter(before: &str, after: &str) -> bool {
    let Some(before) = simple_named_js_ts_function_parameters(before) else {
        return false;
    };
    let Some(after) = simple_named_js_ts_function_parameters(after) else {
        return false;
    };
    if before.name != after.name {
        return false;
    }

    let added = if before.params.is_empty() {
        after.params.as_str()
    } else {
        let Some(added) = after
            .params
            .strip_prefix(&before.params)
            .and_then(|rest| rest.strip_prefix(','))
        else {
            return false;
        };
        added
    };
    let Some((name, ty)) = added.split_once("?:") else {
        return false;
    };
    !name.is_empty()
        && name.chars().all(is_js_identifier_char)
        && !name.chars().next().is_some_and(|ch| ch.is_ascii_digit())
        && !ty.is_empty()
        && !added.contains(['=', '.', ',', '(', ')', '[', ']', '{', '}', '<', '>'])
        && js_ts_export_contract(before.original, JsDeclKind::Function, false)
            == js_ts_export_contract(
                &format!("{}({}){}", after.head, before.params, after.tail),
                JsDeclKind::Function,
                false,
            )
}

struct SimpleNamedJsTsFunction<'a> {
    original: &'a str,
    name: String,
    params: String,
    head: &'a str,
    tail: &'a str,
}

fn simple_named_js_ts_function_parameters(line: &str) -> Option<SimpleNamedJsTsFunction<'_>> {
    let declaration = strip_js_keyword(line.trim(), "export")?;
    let declaration = strip_js_modifiers(declaration, &["async"]);
    let rest = strip_js_keyword(declaration, "function")?;
    if rest.starts_with('*') || !js_function_has_body(line) {
        return None;
    }
    let name: String = rest
        .chars()
        .take_while(|ch| is_js_identifier_char(*ch))
        .collect();
    if name.is_empty() || name.chars().next().is_some_and(|ch| ch.is_ascii_digit()) {
        return None;
    }
    let rest = rest[name.len()..].trim_start();
    let params = rest.strip_prefix('(')?;
    let close = params.find(')')?;
    let raw_params = &params[..close];
    if raw_params.contains(['"', '\'', '`', '(', ')', '[', ']', '{', '}', '<', '>'])
        || raw_params.contains("//")
        || raw_params.contains("/*")
        || raw_params.contains("*/")
    {
        return None;
    }
    let open = line.find('(')?;
    Some(SimpleNamedJsTsFunction {
        original: line,
        name,
        params: compact_js(raw_params),
        head: &line[..open],
        tail: &params[close + 1..],
    })
}

/// Whether a single-line JS/TS `function` declaration opens or contains a
/// function body rather than being a bodyless overload or ambient signature.
///
/// Reuses [`strip_js_function_body`] so a return-type literal on an overload
/// (`export function f(): { a: string };`) is not mistaken for a body.
fn js_function_has_body(line: &str) -> bool {
    let text = strip_js_trailing_comments(line).trim_end();
    let text = text
        .strip_suffix(';')
        .map_or(text, |text| strip_js_trailing_comments(text).trim_end());
    strip_js_function_body(text).len() < text.len()
}

/// Whether a JS/TS file may write JSX: any JavaScript file, and TypeScript as
/// `.tsx`. A `.ts`, `.mts` or `.cts` file has none, and its `<T>value` is a
/// type assertion.
fn js_ts_path_allows_jsx(file: &str) -> bool {
    let lower = file.to_ascii_lowercase();
    ![".ts", ".mts", ".cts"]
        .iter()
        .any(|extension| lower.ends_with(extension))
}

/// Whether a JS/TS export line, as the diff shows it, is written indented.
///
/// A module's `export` statements sit at its top level, so an indented one is
/// a member of a TypeScript `namespace` or ambient `module` block. What
/// importers bind then includes the enclosing name (`A.value`), which the line
/// does not show and a hunk may not either: moving `export const value = 1`
/// from `namespace A` to `namespace B` is an unchanged line that breaks every
/// consumer of `A.value`. Such a line is never paired with the other side.
/// An unindented member of such a block still pairs: that is the bound of this
/// line heuristic.
pub(crate) fn js_ts_export_is_nested(content: &str) -> bool {
    content.starts_with(char::is_whitespace)
}

/// What part of a declaration line is its contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JsDeclKind {
    /// `const` / `let` / `var`: an arrow-function initializer's parameters are
    /// the contract, and its body is implementation.
    Binding,
    /// `function`: a body opened or written whole on the line is
    /// implementation; a return-type literal is contract.
    Function,
    /// `class`: members written on the line are the class's API. Method and
    /// static-block implementations are dropped.
    Class,
    /// `interface` / `type`: a body written on the same line IS the contract.
    Type,
    /// A default-exported expression: an arrow function's body is
    /// implementation.
    Expression,
    /// `enum` and `namespace`: the whole line is contract.
    Other,
}

fn js_ts_declaration(declaration: &str) -> Option<(JsDeclKind, String)> {
    let rest = strip_js_modifiers(declaration, &["declare", "abstract", "async"]);
    let (kind, rest) = if let Some(after) = strip_js_keyword(rest, "const") {
        match strip_js_keyword(after, "enum") {
            Some(name) => (JsDeclKind::Other, name),
            None => (JsDeclKind::Binding, after),
        }
    } else if let Some(after) =
        strip_js_keyword(rest, "let").or_else(|| strip_js_keyword(rest, "var"))
    {
        (JsDeclKind::Binding, after)
    } else if let Some(after) = strip_js_keyword(rest, "function") {
        let after = after.strip_prefix('*').unwrap_or(after).trim_start();
        (JsDeclKind::Function, after)
    } else if let Some(after) = strip_js_keyword(rest, "class") {
        (JsDeclKind::Class, after)
    } else if let Some(after) =
        strip_js_keyword(rest, "interface").or_else(|| strip_js_keyword(rest, "type"))
    {
        (JsDeclKind::Type, after)
    } else {
        let after = ["enum", "namespace", "module"]
            .iter()
            .find_map(|keyword| strip_js_keyword(rest, keyword))?;
        (JsDeclKind::Other, after)
    };
    let name: String = rest
        .chars()
        .take_while(|ch| is_js_identifier_char(*ch))
        .collect();
    let starts_like_identifier = name
        .chars()
        .next()
        .is_some_and(|first| !first.is_ascii_digit());
    starts_like_identifier.then_some((kind, name))
}

fn js_default_kind(value: &str) -> JsDeclKind {
    let rest = strip_js_modifiers(value, &["abstract", "async"]);
    if strip_js_keyword(rest, "function").is_some() {
        JsDeclKind::Function
    } else if strip_js_keyword(rest, "class").is_some() {
        JsDeclKind::Class
    } else if strip_js_keyword(rest, "interface").is_some() {
        JsDeclKind::Type
    } else {
        JsDeclKind::Expression
    }
}

/// The comparison form of an export line: comments, formatting and the parts
/// of the line that are implementation rather than contract removed.
///
/// - An arrow function is compared up to its `=>`, so `=> {` and `=>` with the
///   body below, or a rewritten expression body, compare equal, and a single
///   bare parameter compares equal with or without its parentheses. A later
///   declarator of the same binding (`f = (x) => x, legacy = 1`) stays in the
///   contract, its own arrow body dropped the same way.
/// - A `function` body opened on the line, or written whole on it, is
///   dropped when its `{` follows the parameter list or a finished return
///   type; a `{` in type position (`(): {`) opens a return-type literal, which
///   stays, `;` after it or not. A `class` line keeps member declarations but
///   drops method and static-block implementations.
/// - Parentheses around a whole initializer (`= ((x) => x)`) are dropped.
/// - `//` and `/* */` comments read as whitespace. Whitespace survives as one
///   space only where the characters on both sides would join into another
///   token (`a + ++b` against `a++ + b`), and a comma before a closing bracket
///   is dropped. String, template and regular-expression literals are kept
///   verbatim, and no arrow, body or comment is found inside them. Where the
///   file may write JSX, each JSX element the line writes is kept verbatim
///   the same way, and JSX this reader cannot follow keeps the whole line
///   ([`opaque_js_jsx`]).
///
/// The form is a bounded line heuristic: a signature spread over several lines
/// is compared on the line the diff shows.
fn js_ts_export_contract(line: &str, kind: JsDeclKind, jsx: bool) -> String {
    let opaque = jsx.then(|| opaque_js_jsx(line, kind)).flatten();
    let line = opaque.as_ref().map_or(line, |opaque| opaque.text.as_str());
    // A comment may stand on either side of the final `;` (`} /* note */;`).
    let text = strip_js_trailing_comments(line).trim_end();
    let text = text
        .strip_suffix(';')
        .map_or(text, |text| strip_js_trailing_comments(text).trim_end());
    if opaque.as_ref().is_some_and(|opaque| opaque.whole) {
        return compact_js(text);
    }
    match kind {
        JsDeclKind::Binding => return js_binding_contract(&ungroup_js_initializers(text, kind)),
        JsDeclKind::Expression => {
            let text = ungroup_js_initializers(text, kind);
            return match js_arrow_end(&text, false) {
                Some(end) => unwrap_js_arrow_parameter(compact_js(&text[..end])),
                None => compact_js(&text),
            };
        }
        _ => {}
    }
    let text = match kind {
        JsDeclKind::Function => strip_js_function_body(text),
        JsDeclKind::Class => return compact_js(&strip_js_class_implementation_bodies(text)),
        _ => text,
    };
    compact_js(text)
}

/// A line whose JSX [`opaque_js_jsx`] turned into string literals.
struct OpaqueJsx {
    text: String,
    /// JSX this reader could not follow runs to the end of the line, and the
    /// code after it may be hidden in the literal: nothing may be cut from
    /// the line as implementation.
    whole: bool,
}

/// The line with each JSX expression it writes turned into one string literal
/// of the same text, or `None` when it writes none. JSX text is not code: the
/// `//` of `<p>See https://a.com</p>` opens no comment, and neither `=>` nor a
/// quote in it is an arrow or a string. A `<` opens JSX where an operand
/// starts (`= <p>`, `return <Row`, `(<>`) and a tag name or the `>` of a
/// fragment follows it; a generic arrow's `<T,>`, `<T extends U>` or
/// `<T = U>` does not. A binding is searched only in its initializers
/// ([`js_initializers`]), so a generic function type in an annotation is not
/// taken for JSX, and a type declaration never writes JSX.
///
/// The literal covers the element [`jsx_element_end`] reads, so the code
/// after it stays code: a later declarator (`() => <div />, legacy = 1`) or
/// the `}` that closes a function body. An element still open at the end of
/// the line runs to it; so does one this reader cannot follow, and then the
/// line is kept [`whole`](OpaqueJsx::whole). The text is escaped, so two
/// different elements stay two different literals, and the literal opens
/// with a line break no diff line holds, so it never equals a string the
/// line writes (`= <p/>` against `= "<p/>"`).
fn opaque_js_jsx(line: &str, kind: JsDeclKind) -> Option<OpaqueJsx> {
    if kind == JsDeclKind::Type {
        return None;
    }
    let mut text = line.to_owned();
    let mut from = 0;
    let mut whole = false;
    loop {
        let lexemes = js_lex(&text);
        let initializers = (kind == JsDeclKind::Binding).then(|| js_initializers(&text, &lexemes));
        let Some(open) = (0..lexemes.len()).find(|&index| {
            let lexeme = lexemes[index];
            lexeme.start >= from
                && lexeme.kind == JsLexKind::Code('<')
                && initializers.as_ref().is_none_or(|initializers| {
                    initializers
                        .iter()
                        .any(|initializer| initializer.contains(&index))
                })
                && !js_operand_ends_before(&text, &lexemes[..index])
                && js_opens_jsx(&text[lexeme.end..])
        }) else {
            break;
        };
        let at = lexemes[open].start;
        let end = match jsx_element_end(&text, at) {
            JsxEnd::At(end) => Some(end),
            JsxEnd::Open => None,
            JsxEnd::Unknown => {
                whole = true;
                None
            }
        };
        let jsx = at..end.unwrap_or(text.len());
        let literal = format!(
            "\"\n{}\"",
            text[jsx.clone()].replace('\\', "\\\\").replace('"', "\\\"")
        );
        text.replace_range(jsx, &literal);
        if end.is_none() {
            break;
        }
        from = at + literal.len();
    }
    (text != line).then_some(OpaqueJsx { text, whole })
}

/// How far a JSX element reaches on its line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JsxEnd {
    /// It closes just before this byte offset.
    At(usize),
    /// It is still open where the line ends.
    Open,
    /// Its text is not JSX this reader follows.
    Unknown,
}

/// Read the JSX element or fragment whose `<` is at `start`: its tag name,
/// attributes (`name`, `name="…"`, `name={…}`, `{...spread}`), and the
/// children and closing tag of an element that is not self-closing. Child
/// text is not code; a `{…}` expression is lexed as code, JSX nested in it
/// included ([`js_lex_until`]).
fn jsx_element_end(text: &str, start: usize) -> JsxEnd {
    let bytes = text.as_bytes();
    let mut at = jsx_skip_whitespace(bytes, start + 1);
    if bytes.get(at) == Some(&b'>') {
        return jsx_children_end(text, at + 1);
    }
    let Some(name_end) = jsx_name_end(text, at) else {
        return JsxEnd::Unknown;
    };
    at = name_end;
    loop {
        at = jsx_skip_whitespace(bytes, at);
        match bytes.get(at) {
            None => return JsxEnd::Open,
            Some(b'/') => {
                return match bytes.get(at + 1) {
                    Some(b'>') => JsxEnd::At(at + 2),
                    None => JsxEnd::Open,
                    Some(_) => JsxEnd::Unknown,
                };
            }
            Some(b'>') => return jsx_children_end(text, at + 1),
            Some(b'{') => match jsx_expression_end(text, at + 1) {
                JsxEnd::At(end) => at = end,
                other => return other,
            },
            Some(_) => {
                let Some(name_end) = jsx_name_end(text, at) else {
                    return JsxEnd::Unknown;
                };
                at = jsx_skip_whitespace(bytes, name_end);
                if bytes.get(at) != Some(&b'=') {
                    continue;
                }
                at = jsx_skip_whitespace(bytes, at + 1);
                let value_end = match bytes.get(at) {
                    None => JsxEnd::Open,
                    // An attribute string escapes nothing and may span lines.
                    Some(&quote @ (b'"' | b'\'')) => text[at + 1..]
                        .find(char::from(quote))
                        .map_or(JsxEnd::Open, |close| JsxEnd::At(at + 1 + close + 1)),
                    Some(b'{') => jsx_expression_end(text, at + 1),
                    Some(b'<') => jsx_element_end(text, at),
                    Some(_) => JsxEnd::Unknown,
                };
                match value_end {
                    JsxEnd::At(end) => at = end,
                    other => return other,
                }
            }
        }
    }
}

/// Read an element's children from `at` through its closing tag.
fn jsx_children_end(text: &str, mut at: usize) -> JsxEnd {
    let bytes = text.as_bytes();
    loop {
        match bytes.get(at) {
            None => return JsxEnd::Open,
            Some(b'{') => match jsx_expression_end(text, at + 1) {
                JsxEnd::At(end) => at = end,
                other => return other,
            },
            Some(b'<') => {
                let close = jsx_skip_whitespace(bytes, at + 1);
                if bytes.get(close) != Some(&b'/') {
                    match jsx_element_end(text, at) {
                        JsxEnd::At(end) => at = end,
                        other => return other,
                    }
                    continue;
                }
                let mut close = jsx_skip_whitespace(bytes, close + 1);
                if bytes.get(close) != Some(&b'>') {
                    let Some(name_end) = jsx_name_end(text, close) else {
                        return if close >= bytes.len() {
                            JsxEnd::Open
                        } else {
                            JsxEnd::Unknown
                        };
                    };
                    close = jsx_skip_whitespace(bytes, name_end);
                }
                return match bytes.get(close) {
                    Some(b'>') => JsxEnd::At(close + 1),
                    None => JsxEnd::Open,
                    Some(_) => JsxEnd::Unknown,
                };
            }
            // JSX text cannot hold a bare `>` or `}`.
            Some(b'>' | b'}') => return JsxEnd::Unknown,
            Some(_) => at += 1,
        }
    }
}

/// Read a `{…}` expression of JSX from just after its `{` through its `}`.
fn jsx_expression_end(text: &str, from: usize) -> JsxEnd {
    match js_lex_until(&text[from..], true, true).1 {
        JsLexStop::Closed(end) => JsxEnd::At(from + end),
        JsLexStop::Ended => JsxEnd::Open,
        JsLexStop::UnknownJsx => JsxEnd::Unknown,
    }
}

/// End of the JSX tag or attribute name at `at`, if one starts there.
fn jsx_name_end(text: &str, at: usize) -> Option<usize> {
    let rest = text.get(at..)?;
    let first = rest.chars().next()?;
    if !is_js_identifier_char(first) || first.is_ascii_digit() {
        return None;
    }
    Some(
        at + rest
            .find(|ch: char| !(is_js_identifier_char(ch) || matches!(ch, '.' | '-' | ':')))
            .unwrap_or(rest.len()),
    )
}

fn jsx_skip_whitespace(bytes: &[u8], mut at: usize) -> usize {
    while bytes.get(at).is_some_and(u8::is_ascii_whitespace) {
        at += 1;
    }
    at
}

/// Whether the text after a `<` where an operand starts opens JSX: the `>` of
/// a fragment, or a tag name not followed by the `,`, `extends` or `=` of a
/// type parameter list.
fn js_opens_jsx(rest: &str) -> bool {
    if rest.starts_with('>') {
        return true;
    }
    let name_end = rest
        .find(|ch: char| !(is_js_identifier_char(ch) || matches!(ch, '.' | '-' | ':')))
        .unwrap_or(rest.len());
    let starts_like_name = rest[..name_end]
        .chars()
        .next()
        .is_some_and(|first| is_js_identifier_char(first) && !first.is_ascii_digit());
    let after = rest[name_end..].trim_start();
    starts_like_name
        && !after.starts_with([',', '='])
        && strip_js_keyword(after, "extends").is_none()
}

/// The line with the parentheses that group a whole initializer blanked out
/// (`= ((x) => x)`, `default (value)`), so a formatter adding or dropping them
/// leaves the contract alone and a grouped arrow is still an arrow. A group
/// is whole when nothing but the end of the line or the `,` before the next
/// declarator follows it. Parentheses holding a top-level `,` stay: `(a, b)`
/// is one comma expression where `a, b` declares a second binding.
fn ungroup_js_initializers(text: &str, kind: JsDeclKind) -> String {
    let mut text = text.to_owned();
    'regroup: loop {
        let lexemes = js_lex(&text);
        // Where each initializer starts: after a binding's assignment `=`, or
        // after `export default`.
        let starts: Vec<usize> = if kind == JsDeclKind::Binding {
            js_initializers(&text, &lexemes)
                .iter()
                .map(|initializer| lexemes[initializer.start - 1].end)
                .collect()
        } else {
            strip_js_keyword(&text, "export")
                .and_then(|rest| strip_js_keyword(rest, "default"))
                .map(|value| text.len() - value.len())
                .into_iter()
                .collect()
        };
        for start in starts {
            let Some(open) = lexemes
                .iter()
                .position(|lexeme| lexeme.start >= start && !lexeme.is_gap())
            else {
                continue;
            };
            if lexemes[open].kind != JsLexKind::Code('(') {
                continue;
            }
            let depth = lexemes[open].depth;
            let Some(close) = (open + 1..lexemes.len()).find(|&index| {
                lexemes[index].kind == JsLexKind::Code(')') && lexemes[index].depth == depth + 1
            }) else {
                continue;
            };
            let holds_comma = lexemes[open + 1..close]
                .iter()
                .any(|lexeme| lexeme.kind == JsLexKind::Code(',') && lexeme.depth == depth + 1);
            let whole = match lexemes[close + 1..].iter().find(|lexeme| !lexeme.is_gap()) {
                None => true,
                Some(after) => after.kind == JsLexKind::Code(',') && after.depth == depth,
            };
            if holds_comma || !whole {
                continue;
            }
            let (open, close) = (lexemes[open].start, lexemes[close].start);
            text.replace_range(close..close + 1, " ");
            text.replace_range(open..open + 1, " ");
            continue 'regroup;
        }
        return text;
    }
}

/// A binding's comparison form: each declarator's arrow body dropped, and the
/// declarators after an arrow body kept.
fn js_binding_contract(text: &str) -> String {
    let Some(end) = js_arrow_end(text, true) else {
        return compact_js(text);
    };
    let head = unwrap_js_arrow_parameter(compact_js(&text[..end]));
    match js_next_declarator(text, end) {
        Some(next) => head + &js_binding_contract(&text[next..]),
        None => head,
    }
}

/// Byte offset of the top-level `,` after `from` that starts another
/// declarator: one followed by a name and then `=`, `:`, `,` or the end, or
/// by a destructuring pattern. A comma between type arguments
/// (`create<A, B>()`) is not followed by that shape.
fn js_next_declarator(text: &str, from: usize) -> Option<usize> {
    let lexemes = js_lex(text);
    (0..lexemes.len())
        .filter(|&index| {
            let lexeme = lexemes[index];
            lexeme.start >= from && lexeme.depth == 0 && lexeme.kind == JsLexKind::Code(',')
        })
        .find(|&index| js_declarator_follows(text, &lexemes[index + 1..]))
        .map(|index| lexemes[index].start)
}

fn js_declarator_follows(text: &str, after: &[JsLexeme]) -> bool {
    let mut tokens = after.iter().filter(|lexeme| !lexeme.is_gap());
    match tokens.next().map(|lexeme| lexeme.kind) {
        Some(JsLexKind::Code('{' | '[')) => true,
        Some(JsLexKind::Code(first)) if is_js_identifier_char(first) && !first.is_ascii_digit() => {
            let mut after_name = tokens.skip_while(
                |lexeme| matches!(lexeme.kind, JsLexKind::Code(ch) if is_js_identifier_char(ch)),
            );
            match after_name.next() {
                None => true,
                Some(lexeme) => match lexeme.kind {
                    JsLexKind::Code(':' | ',') => true,
                    JsLexKind::Code('=') => {
                        !matches!(text.as_bytes().get(lexeme.start + 1), Some(b'=' | b'>'))
                    }
                    _ => false,
                },
            }
        }
        _ => false,
    }
}

/// One lexical unit of a JS/TS line, as a byte range of it.
#[derive(Debug, Clone, Copy)]
struct JsLexeme {
    start: usize,
    end: usize,
    kind: JsLexKind,
    /// The bracket depth in force before the unit.
    depth: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JsLexKind {
    /// A character outside every literal and comment.
    Code(char),
    /// A whole string, template or regular-expression literal.
    Literal,
    /// A `//` or `/* */` comment.
    Comment,
}

impl JsLexeme {
    /// Whitespace or a comment: what separates tokens without being one.
    fn is_gap(&self) -> bool {
        match self.kind {
            JsLexKind::Code(ch) => ch.is_whitespace(),
            JsLexKind::Literal => false,
            JsLexKind::Comment => true,
        }
    }
}

/// Keywords after which a `/` starts a regular expression, not a division.
const JS_KEYWORDS_BEFORE_OPERAND: &[&str] = &[
    "await",
    "case",
    "default",
    "delete",
    "do",
    "else",
    "in",
    "instanceof",
    "new",
    "of",
    "return",
    "throw",
    "typeof",
    "void",
    "yield",
];

/// Split one JS/TS line into code characters, literals and comments.
///
/// Strings end at their unescaped closing quote. A template ends at its
/// unescaped closing backtick; each `${…}` in it is code up to its matching
/// `}` and may hold strings, comments and templates of its own. A `/`
/// followed by `/` or `*` opens a comment. Any other `/` is a division after
/// an operand and opens a regular expression everywhere else. An operand ends
/// with an identifier or number that is not a keyword such as `return`, a
/// literal, a `]`, a `)` that closes no `if`, `while`, `for` or `with`
/// condition, a `}` that closes an object literal rather than a statement
/// block (`{} / 2` divides, `if (x) {} /[{]/` starts a regular expression), a
/// postfix `++` or `--`, or TypeScript's non-null `!` after another operand.
/// A literal or comment the line leaves open runs to its end.
fn js_lex(text: &str) -> Vec<JsLexeme> {
    js_lex_until(text, false, false).0
}

/// Where [`js_lex_until`] stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JsLexStop {
    /// Just past the `}` that closes the interpolation.
    Closed(usize),
    /// At the end of the text.
    Ended,
    /// At JSX that [`jsx_element_end`] cannot follow.
    UnknownJsx,
}

/// Lex `text`, or with `interpolation` set only up to the `}` that closes the
/// `${` (or the JSX `{`) it follows. With `jsx` set, a `<` that opens JSX
/// where an operand starts is read as one element ([`jsx_element_end`]) and
/// becomes one literal. Returns the lexemes and where lexing stopped.
fn js_lex_until(text: &str, interpolation: bool, jsx: bool) -> (Vec<JsLexeme>, JsLexStop) {
    let bytes = text.as_bytes();
    let mut lexemes: Vec<JsLexeme> = Vec::new();
    let mut depth = 0_usize;
    let mut at = 0_usize;
    while let Some(ch) = text[at..].chars().next() {
        if interpolation && ch == '}' && depth == 0 {
            return (lexemes, JsLexStop::Closed(at + 1));
        }
        let next = bytes.get(at + 1).copied();
        let (kind, end) = match ch {
            '\'' | '"' => (JsLexKind::Literal, js_quoted_end(bytes, at)),
            '`' => (JsLexKind::Literal, js_template_end(text, at)),
            '/' if next == Some(b'/') => (JsLexKind::Comment, text.len()),
            '/' if next == Some(b'*') => (
                JsLexKind::Comment,
                text[at + 2..]
                    .find("*/")
                    .map_or(text.len(), |close| at + 2 + close + 2),
            ),
            '/' if js_operand_ends_before(text, &lexemes) => (JsLexKind::Code('/'), at + 1),
            '/' => (JsLexKind::Literal, js_regex_end(bytes, at)),
            '<' if jsx
                && !js_operand_ends_before(text, &lexemes)
                && js_opens_jsx(&text[at + 1..]) =>
            {
                match jsx_element_end(text, at) {
                    JsxEnd::At(end) => (JsLexKind::Literal, end),
                    JsxEnd::Open => (JsLexKind::Literal, text.len()),
                    JsxEnd::Unknown => return (lexemes, JsLexStop::UnknownJsx),
                }
            }
            _ => (JsLexKind::Code(ch), at + ch.len_utf8()),
        };
        lexemes.push(JsLexeme {
            start: at,
            end,
            kind,
            depth,
        });
        match kind {
            JsLexKind::Code('(' | '[' | '{') => depth += 1,
            JsLexKind::Code(')' | ']' | '}') => depth = depth.saturating_sub(1),
            _ => {}
        }
        at = end;
    }
    (lexemes, JsLexStop::Ended)
}

/// Whether the tokens before a `/` end an operand, making it a division.
fn js_operand_ends_before(text: &str, lexemes: &[JsLexeme]) -> bool {
    let Some(index) = lexemes.iter().rposition(|lexeme| !lexeme.is_gap()) else {
        return false;
    };
    let last = &lexemes[index];
    match last.kind {
        JsLexKind::Literal | JsLexKind::Code(']') => true,
        // The `)` of an `if (…)` condition ends no operand: a statement,
        // possibly a regular expression, starts after it (`if (x) /[{]/`).
        JsLexKind::Code(')') => !js_closes_condition(text, lexemes, index),
        // Nor does the `}` of a statement block (`if (x) {} /[{]/`); the `}`
        // of an object literal does (`{} / 2`).
        JsLexKind::Code('}') => !js_closes_block(text, lexemes, index),
        // A keyword after a `.` is a property name (`mod.default / 2`).
        JsLexKind::Code(ch) if is_js_identifier_char(ch) => {
            let word = js_word_ending_at(text, lexemes, last);
            !JS_KEYWORDS_BEFORE_OPERAND.contains(&word)
                || lexemes
                    .iter()
                    .rev()
                    .filter(|lexeme| lexeme.end <= last.end - word.len())
                    .find(|lexeme| !lexeme.is_gap())
                    .is_some_and(|lexeme| lexeme.kind == JsLexKind::Code('.'))
        }
        // A run of `+` (or `-`) reads as `++` pairs from its start, so an even
        // run ends in `++`: a postfix update (`i++ / 2`), since a prefix one
        // cannot apply to a regular expression. An odd run ends in a binary or
        // unary `+`, after which a regular expression may start.
        JsLexKind::Code(ch @ ('+' | '-')) => {
            let run = lexemes[..=index]
                .iter()
                .rev()
                .take_while(|lexeme| lexeme.kind == JsLexKind::Code(ch))
                .count();
            run % 2 == 0
        }
        // After an operand, `!` is TypeScript's non-null assertion
        // (`value! / 2`); anywhere else it is a prefix not (`!/re/.test(s)`).
        JsLexKind::Code('!') => js_operand_ends_before(text, &lexemes[..index]),
        _ => false,
    }
}

/// The identifier or number whose last character is `last`.
fn js_word_ending_at<'a>(text: &'a str, lexemes: &[JsLexeme], last: &JsLexeme) -> &'a str {
    let start = lexemes
        .iter()
        .rev()
        .skip_while(|lexeme| lexeme.start > last.start)
        .take_while(
            |lexeme| matches!(lexeme.kind, JsLexKind::Code(ch) if is_js_identifier_char(ch)),
        )
        .last()
        .map_or(last.start, |lexeme| lexeme.start);
    &text[start..last.end]
}

/// Whether the `)` at `lexemes[close]` closes the condition of an `if`,
/// `while`, `for` or `with`, rather than a call or a group. A keyword after a
/// `.` is a method name (`value.if(x) / 2`).
fn js_closes_condition(text: &str, lexemes: &[JsLexeme], close: usize) -> bool {
    let Some(depth) = lexemes[close].depth.checked_sub(1) else {
        return false;
    };
    let Some(open) = lexemes[..close]
        .iter()
        .rposition(|lexeme| lexeme.kind == JsLexKind::Code('(') && lexeme.depth == depth)
    else {
        return false;
    };
    let Some(keyword) = lexemes[..open].iter().rposition(|lexeme| !lexeme.is_gap()) else {
        return false;
    };
    let last = &lexemes[keyword];
    let JsLexKind::Code(ch) = last.kind else {
        return false;
    };
    let word = js_word_ending_at(text, &lexemes[..=keyword], last);
    is_js_identifier_char(ch)
        && matches!(word, "if" | "while" | "for" | "with")
        && !lexemes
            .iter()
            .rev()
            .filter(|lexeme| lexeme.end <= last.end - word.len())
            .find(|lexeme| !lexeme.is_gap())
            .is_some_and(|lexeme| lexeme.kind == JsLexKind::Code('.'))
}

/// Whether the `}` at `lexemes[close]` closes a statement block, after which a
/// statement, possibly a regular expression, starts. The `{` of a block
/// follows a `)` (`if (x) {`, `function f() {`) unless that parameter list
/// belongs to a function expression, a `;`, `{` or `}`, `else`, `do`, `try`,
/// `finally`, or a name that is no expression keyword (`catch {`,
/// `class A {`). After anything else (`= {`, `({`, `, {`, `? {`, `=> {`,
/// `return {`, `default {`) and when the line does not show the `{`, the `}`
/// closes an object literal or another expression.
fn js_closes_block(text: &str, lexemes: &[JsLexeme], close: usize) -> bool {
    let Some(depth) = lexemes[close].depth.checked_sub(1) else {
        return false;
    };
    let Some(open) = lexemes[..close]
        .iter()
        .rposition(|lexeme| lexeme.kind == JsLexKind::Code('{') && lexeme.depth == depth)
    else {
        return false;
    };
    if js_opens_function_expression_body(text, lexemes, open) {
        return false;
    }
    let Some(before) = lexemes[..open].iter().rposition(|lexeme| !lexeme.is_gap()) else {
        return false;
    };
    let last = &lexemes[before];
    match last.kind {
        JsLexKind::Code(')' | ';' | '{' | '}') => true,
        JsLexKind::Code(ch) if is_js_identifier_char(ch) => {
            let word = js_word_ending_at(text, &lexemes[..=before], last);
            matches!(word, "else" | "do" | "try" | "finally")
                || !JS_KEYWORDS_BEFORE_OPERAND.contains(&word)
        }
        _ => false,
    }
}

/// Whether `lexemes[open]` opens a function expression's implementation body.
/// Its closing brace ends an operand (`const f = function () {} / 2`), unlike
/// a declaration or control-flow statement body, after which a regular
/// expression may start. Finding `function` from the body rather than its
/// parameter list also covers generic parameters and TypeScript return types.
fn js_opens_function_expression_body(text: &str, lexemes: &[JsLexeme], open: usize) -> bool {
    let previous = |before: usize| {
        lexemes
            .iter()
            .rposition(|lexeme| !lexeme.is_gap() && lexeme.end <= before)
    };
    let word_at = |index: usize| match lexemes[index].kind {
        JsLexKind::Code(ch) if is_js_identifier_char(ch) => {
            Some(js_word_ending_at(text, &lexemes[..=index], &lexemes[index]))
        }
        _ => None,
    };

    let Some(function) = (0..open).rev().find(|&index| {
        lexemes[index].depth == lexemes[open].depth && word_at(index) == Some("function")
    }) else {
        return false;
    };
    if lexemes[function + 1..open]
        .iter()
        .any(|lexeme| lexeme.depth == lexemes[open].depth && lexeme.kind == JsLexKind::Code(';'))
    {
        return false;
    }
    let function_start = lexemes[function].end - "function".len();
    let Some(mut context) = previous(function_start) else {
        return false;
    };
    if let Some("async") = word_at(context) {
        let async_start = lexemes[context].end - "async".len();
        let Some(previous) = previous(async_start) else {
            return false;
        };
        context = previous;
    }

    match lexemes[context].kind {
        JsLexKind::Code(
            '=' | '(' | '[' | ',' | ':' | '?' | '+' | '-' | '*' | '/' | '%' | '&' | '|' | '^' | '!'
            | '~' | '<' | '>',
        ) => true,
        JsLexKind::Code(ch) if is_js_identifier_char(ch) => word_at(context).is_some_and(|word| {
            JS_KEYWORDS_BEFORE_OPERAND.contains(&word) && !matches!(word, "default" | "do" | "else")
        }),
        _ => false,
    }
}

/// End of the template literal opened at `start`. A backtick inside a `${…}`
/// belongs to a template nested there, not to this one.
fn js_template_end(text: &str, start: usize) -> usize {
    let bytes = text.as_bytes();
    let mut at = start + 1;
    while at < bytes.len() {
        match bytes[at] {
            b'\\' => at += 2,
            b'`' => return at + 1,
            b'$' if bytes.get(at + 1) == Some(&b'{') => {
                at += 2;
                match js_lex_until(&text[at..], true, false).1 {
                    JsLexStop::Closed(end) => at += end,
                    JsLexStop::Ended | JsLexStop::UnknownJsx => return bytes.len(),
                }
            }
            _ => at += 1,
        }
    }
    bytes.len()
}

/// End of the string literal opened at `start`.
fn js_quoted_end(bytes: &[u8], start: usize) -> usize {
    let quote = bytes[start];
    let mut at = start + 1;
    while at < bytes.len() {
        match bytes[at] {
            b'\\' => at += 2,
            byte if byte == quote => return at + 1,
            _ => at += 1,
        }
    }
    bytes.len()
}

/// End of the regular-expression literal opened at `start`, flags included.
/// A `/` inside a character class does not close it.
fn js_regex_end(bytes: &[u8], start: usize) -> usize {
    let mut at = start + 1;
    let mut in_class = false;
    while at < bytes.len() {
        match bytes[at] {
            b'\\' => at += 2,
            b'[' => {
                in_class = true;
                at += 1;
            }
            b']' => {
                in_class = false;
                at += 1;
            }
            b'/' if !in_class => {
                at += 1;
                while bytes.get(at).is_some_and(u8::is_ascii_alphanumeric) {
                    at += 1;
                }
                return at;
            }
            _ => at += 1,
        }
    }
    bytes.len()
}

/// A character outside literals and comments, with its byte offset and the
/// bracket depth in force before it.
struct JsCodeChar {
    at: usize,
    ch: char,
    depth: usize,
}

fn js_code_chars(text: &str) -> Vec<JsCodeChar> {
    js_lex(text)
        .into_iter()
        .filter_map(|lexeme| match lexeme.kind {
            JsLexKind::Code(ch) => Some(JsCodeChar {
                at: lexeme.start,
                ch,
                depth: lexeme.depth,
            }),
            _ => None,
        })
        .collect()
}

/// The line without the comments that end it, so `10;// old` and `10;` both
/// end in their `;`.
fn strip_js_trailing_comments(text: &str) -> &str {
    let end = js_lex(text)
        .iter()
        .rev()
        .find(|lexeme| !lexeme.is_gap())
        .map_or(0, |lexeme| lexeme.end);
    &text[..end]
}

/// Byte offset just past the top-level `=>` of an arrow function. For a
/// binding only its declarators' initializers are searched
/// ([`js_initializers`]), so an arrow inside a type annotation
/// (`const f: (a: A) => void = …`, or a later declarator's
/// `b: () => T = …`) is not taken for it.
///
/// An arrow after a top-level conditional `?` of its own initializer is one
/// branch of it (`c ? (x) => 1 : (y) => 2`): what follows its body is the
/// other branch, so there is no arrow to cut at and the line compares whole.
fn js_arrow_end(text: &str, after_initializer: bool) -> Option<usize> {
    let lexemes = js_lex(text);
    let bytes = text.as_bytes();
    let top = |index: usize, ch: char| {
        lexemes[index].kind == JsLexKind::Code(ch) && lexemes[index].depth == 0
    };
    let initializers = if after_initializer {
        js_initializers(text, &lexemes)
    } else {
        // The whole expression is the one place to look.
        std::iter::once(0..lexemes.len()).collect()
    };
    for initializer in initializers {
        let Some(arrow) = initializer
            .clone()
            .find(|&index| top(index, '=') && bytes.get(lexemes[index].start + 1) == Some(&b'>'))
        else {
            continue;
        };
        let conditional = (initializer.start..arrow)
            .any(|index| top(index, '?') && js_conditional_at(bytes, lexemes[index].start));
        return (!conditional).then_some(lexemes[arrow].start + 2);
    }
    None
}

/// Each declarator's initializer on a binding line, as the range of lexemes
/// after its `=` up to the `,` that starts the next declarator or the end.
///
/// A declarator's name and type annotation come before its `=`. There `<` and
/// `>` bracket type parameters and arguments, so the `=` of a type parameter's
/// default (`: <T = unknown>(x: T) => R`) and the arrow of a function type
/// (`: (a: A) => R`) start no initializer. In an initializer a `<` compares,
/// and a top-level `,` that [`js_declarator_follows`] starts the next
/// declarator: the comma of a generic arrow's `<A, B>` does not.
fn js_initializers(text: &str, lexemes: &[JsLexeme]) -> Vec<std::ops::Range<usize>> {
    let bytes = text.as_bytes();
    let mut initializers = Vec::new();
    let mut open: Option<usize> = None;
    let mut angle = 0_usize;
    for (index, lexeme) in lexemes.iter().enumerate() {
        let JsLexKind::Code(ch) = lexeme.kind else {
            continue;
        };
        if lexeme.depth != 0 {
            continue;
        }
        let before = lexeme.start.checked_sub(1).map(|at| bytes[at]);
        match (open, ch) {
            (Some(start), ',') if js_declarator_follows(text, &lexemes[index + 1..]) => {
                initializers.push(start..index);
                open = None;
                angle = 0;
            }
            (None, '<') => angle += 1,
            (None, '>') if before != Some(b'=') => angle = angle.saturating_sub(1),
            (None, '=')
                if angle == 0
                    && !matches!(bytes.get(lexeme.start + 1), Some(b'=' | b'>'))
                    && !matches!(before, Some(b'=' | b'!')) =>
            {
                open = Some(index + 1);
            }
            _ => {}
        }
    }
    initializers.extend(open.map(|start| start..lexemes.len()));
    initializers
}

/// Whether the `?` at `at` is a conditional operator, rather than part of
/// `??`, `??=` or an optional chain `?.` (`c ?.5 : 1` is a conditional).
fn js_conditional_at(bytes: &[u8], at: usize) -> bool {
    let chains =
        bytes.get(at + 1) == Some(&b'.') && !bytes.get(at + 2).is_some_and(u8::is_ascii_digit);
    bytes.get(at + 1) != Some(&b'?') && !chains && (at == 0 || bytes[at - 1] != b'?')
}

/// Drop the `{` a class line ends with: it opens a body continued below.
fn strip_js_body_opener(text: &str) -> &str {
    match js_code_chars(text).last() {
        Some(last) if last.ch == '{' && last.depth == 0 && last.at + 1 == text.len() => {
            text[..last.at].trim_end()
        }
        _ => text,
    }
}

/// Keep declarations of members written in a one-line class, but empty the
/// direct method and static-block bodies. A type literal or object-valued field
/// is not a statement block and remains part of the bounded line contract.
fn strip_js_class_implementation_bodies(text: &str) -> String {
    let lexemes = js_lex(text);
    let mut bodies = Vec::new();
    for (open, lexeme) in lexemes.iter().enumerate() {
        if lexeme.kind != JsLexKind::Code('{') || lexeme.depth != 1 {
            continue;
        }
        let Some(close) = lexemes[open + 1..]
            .iter()
            .position(|candidate| candidate.kind == JsLexKind::Code('}') && candidate.depth == 2)
        else {
            continue;
        };
        let close = open + 1 + close;
        if !js_type_position_before(text, &lexemes[..open])
            && js_closes_block(text, &lexemes, close)
        {
            bodies.push(lexeme.end..lexemes[close].start);
        }
    }
    if bodies.is_empty() {
        return strip_js_body_opener(text).to_owned();
    }
    let mut contract = String::with_capacity(text.len());
    let mut copied = 0;
    for body in bodies {
        contract.push_str(&text[copied..body.start]);
        copied = body.end;
    }
    contract.push_str(&text[copied..]);
    contract
}

/// Drop the body a function line opens (`) {`) or writes whole
/// (`{ return x; }`, with or without a `;` after it). Only the last top-level
/// `{` is a body candidate, and only when it follows the parameter list or a
/// finished return type: a `{` after `:`, `=>`, `|` or another type operator
/// opens a return-type literal, which is contract, so an overload's
/// `(): { a: string };` keeps it.
fn strip_js_function_body(text: &str) -> &str {
    let lexemes = js_lex(text);
    let code: Vec<usize> = (0..lexemes.len())
        .filter(|&index| matches!(lexemes[index].kind, JsLexKind::Code(_)))
        .collect();
    let Some(&last) = code.last() else {
        return text;
    };
    let last = lexemes[last];
    if last.end != text.len() {
        return text;
    }
    let opener = match last.kind {
        JsLexKind::Code('{') if last.depth == 0 => code.last().copied(),
        JsLexKind::Code('}') if last.depth == 1 => code
            .iter()
            .copied()
            .rfind(|&index| {
                lexemes[index].depth == 0
                    && matches!(lexemes[index].kind, JsLexKind::Code('(' | '[' | '{'))
            })
            .filter(|&index| lexemes[index].kind == JsLexKind::Code('{')),
        _ => None,
    };
    let Some(opener) = opener else {
        return text;
    };
    if js_type_position_before(text, &lexemes[..opener]) {
        return text;
    }
    text[..lexemes[opener].start].trim_end()
}

/// Whether a `{` after these lexemes opens a type literal rather than a body.
fn js_type_position_before(text: &str, before: &[JsLexeme]) -> bool {
    let Some(last) = before.iter().rev().find(|lexeme| !lexeme.is_gap()) else {
        return false;
    };
    match last.kind {
        JsLexKind::Code(':' | '|' | '&' | '<' | ',' | '(' | '[' | '=' | '?') => true,
        JsLexKind::Code('>') => last.start > 0 && text.as_bytes()[last.start - 1] == b'=',
        JsLexKind::Code(ch) if is_js_identifier_char(ch) => matches!(
            js_word_ending_at(text, before, last),
            "as" | "extends" | "is" | "keyof" | "satisfies"
        ),
        _ => false,
    }
}

/// Rebuild a line with its comments and whitespace reduced to what separates
/// tokens. Literals are kept verbatim; a gap survives as one space where the
/// characters on both sides would otherwise join into another token.
fn compact_js(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut gap = false;
    for lexeme in js_lex(text) {
        if lexeme.is_gap() {
            gap = true;
            continue;
        }
        let piece = &text[lexeme.start..lexeme.end];
        if matches!(lexeme.kind, JsLexKind::Code(')' | ']' | '}')) && out.ends_with(',') {
            out.pop();
        }
        if gap
            && let (Some(left), Some(right)) = (out.chars().next_back(), piece.chars().next())
            && js_chars_join(left, right)
        {
            out.push(' ');
        }
        gap = false;
        out.push_str(piece);
    }
    out
}

/// Whether two characters written without a gap could read as one token: two
/// identifier characters, or two operator characters that some punctuator or
/// comment opener holds side by side (`+ +` against `++`, `= >` against `=>`,
/// `? ?=` against `??=`, `/ /` against `//`). Other operator pairs stay two
/// tokens either way, so `a + -b` and `a+-b` read the same.
fn js_chars_join(left: char, right: char) -> bool {
    (is_js_identifier_char(left) && is_js_identifier_char(right))
        || matches!(
            (left, right),
            ('+', '+' | '=')
                | ('-', '-' | '=')
                | ('*', '*' | '=' | '/')
                | ('/', '/' | '*' | '=')
                | ('&', '&' | '=')
                | ('|', '|' | '=')
                | ('?', '?' | '.' | '=')
                | ('<', '<' | '=')
                | ('>', '>' | '=')
                | ('=', '=' | '>')
                | ('!' | '%' | '^', '=')
                | ('.', '.')
        )
}

/// `(x)=>` and `x=>` declare the same single parameter.
fn unwrap_js_arrow_parameter(compact: String) -> String {
    let Some(head) = compact.strip_suffix(")=>") else {
        return compact;
    };
    let Some(open) = head.rfind('(') else {
        return compact;
    };
    let parameter = &head[open + 1..];
    let bare = parameter
        .chars()
        .next()
        .is_some_and(|first| !first.is_ascii_digit())
        && parameter.chars().all(is_js_identifier_char);
    if !bare {
        return compact;
    }
    let before = &head[..open];
    let joiner = if before.ends_with(is_js_identifier_char) {
        " "
    } else {
        ""
    };
    format!("{before}{joiner}{parameter}=>")
}

fn strip_js_keyword<'a>(text: &'a str, keyword: &str) -> Option<&'a str> {
    let rest = text.strip_prefix(keyword)?;
    (!rest.starts_with(is_js_identifier_char)).then_some(rest.trim_start())
}

fn strip_js_modifiers<'a>(text: &'a str, modifiers: &[&str]) -> &'a str {
    let mut rest = text;
    while let Some(after) = modifiers
        .iter()
        .find_map(|modifier| strip_js_keyword(rest, modifier))
    {
        rest = after;
    }
    rest
}

fn is_js_identifier_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_' || ch == '$'
}

/// Check if a path is a non-code file (assets, i18n, config, docs, scripts, metadata).
pub(crate) fn is_non_code_file(path: &str) -> bool {
    !matches!(
        classify_review_file(path),
        ReviewFileCategory::Code | ReviewFileCategory::Test
    )
}

pub(super) fn parse_patch_new_start(line: &str) -> Option<usize> {
    if !line.starts_with("@@") {
        return None;
    }

    let plus = line.split_whitespace().find(|part| part.starts_with('+'))?;
    let start = plus[1..].split(',').next()?;
    start.parse().ok()
}

pub(super) fn is_identifier_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// Identifier-aware token match: boundaries are non-identifier bytes, so `_`
/// counts as part of the token. Correct for matching module/symbol needles in
/// code (coverage import scanning), where `foo_bar_baz` is ONE identifier and
/// must not match the needle "bar".
pub(super) fn contains_token_match(haystack: &str, needle: &str) -> bool {
    haystack.match_indices(needle).any(|(pos, _)| {
        let before_ok = pos == 0 || !is_identifier_byte(haystack.as_bytes()[pos - 1]);
        let after_pos = pos + needle.len();
        let after_ok =
            after_pos >= haystack.len() || !is_identifier_byte(haystack.as_bytes()[after_pos]);
        before_ok && after_ok
    })
}

/// Path-aware token match: boundaries are any non-alphanumeric byte, so `_` and
/// `-` (snake/kebab path separators) split tokens. Correct for matching a
/// keyword against a file PATH — `auth_token.rs` matches "auth", while "author"
/// still does NOT match "auth" (the trailing 'o' is alphanumeric)
/// (PR #12 review #23).
pub(crate) fn contains_path_token_match(haystack: &str, needle: &str) -> bool {
    haystack.match_indices(needle).any(|(pos, _)| {
        let before_ok = pos == 0 || !haystack.as_bytes()[pos - 1].is_ascii_alphanumeric();
        let after_pos = pos + needle.len();
        let after_ok =
            after_pos >= haystack.len() || !haystack.as_bytes()[after_pos].is_ascii_alphanumeric();
        before_ok && after_ok
    })
}

/// Rust lexer state carried across the lines of a single contiguous source
/// region (e.g. one diff-hunk side). Tracks open block comments and raw
/// strings so multi-line constructs are lexed correctly. Reset it on every
/// hunk boundary — hunks are not contiguous source.
#[derive(Default)]
pub(crate) struct RustLexState {
    in_block_comment: bool,
    raw_string_hashes: Option<usize>,
}

/// A source line split into its code and comment portions, with string and
/// raw-string (and optionally char) literals removed from `code`.
pub(crate) struct StrippedLine {
    pub code: String,
    pub comment: String,
}

/// Strip Rust comments and string/raw-string literals from a single `line`,
/// carrying multi-line block-comment / raw-string state in `state`.
///
/// When `strip_char_literals` is true, `'...'` char literals are also removed.
/// Enable it for presence checks (e.g. the unsafe audit, which only greps the
/// stripped code for `unsafe {`). Keep it DISABLED for signature parsing (the
/// public-API audit): a `'a` lifetime would otherwise be consumed as an
/// unterminated char literal and corrupt the signature.
pub(crate) fn strip_rust_non_code(
    line: &str,
    state: &mut RustLexState,
    strip_char_literals: bool,
) -> StrippedLine {
    let mut code = String::new();
    let mut comment = String::new();
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0usize;

    while i < chars.len() {
        if let Some(hashes) = state.raw_string_hashes {
            if raw_string_end_matches(&chars, i, hashes) {
                i += 1 + hashes;
                state.raw_string_hashes = None;
            } else {
                i += 1;
            }
            continue;
        }

        if state.in_block_comment {
            if i + 1 < chars.len() && chars[i] == '*' && chars[i + 1] == '/' {
                state.in_block_comment = false;
                comment.push('*');
                comment.push('/');
                i += 2;
            } else {
                comment.push(chars[i]);
                i += 1;
            }
            continue;
        }

        if i + 1 < chars.len() && chars[i] == '/' && chars[i + 1] == '/' {
            comment.extend(chars[i..].iter());
            break;
        }

        if i + 1 < chars.len() && chars[i] == '/' && chars[i + 1] == '*' {
            state.in_block_comment = true;
            comment.push('/');
            comment.push('*');
            i += 2;
            continue;
        }

        if chars[i] == '"' {
            i += 1;
            let mut escaped = false;
            while i < chars.len() {
                let ch = chars[i];
                i += 1;
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    break;
                }
            }
            continue;
        }

        if strip_char_literals && chars[i] == '\'' {
            i += 1;
            let mut escaped = false;
            while i < chars.len() {
                let ch = chars[i];
                i += 1;
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == '\'' {
                    break;
                }
            }
            continue;
        }

        if chars[i] == 'r' {
            let mut j = i + 1;
            while j < chars.len() && chars[j] == '#' {
                j += 1;
            }
            if j < chars.len() && chars[j] == '"' {
                let hashes = j.saturating_sub(i + 1);
                i = j + 1;
                let mut found = false;
                let mut k = i;
                while k < chars.len() {
                    if raw_string_end_matches(&chars, k, hashes) {
                        i = k + 1 + hashes;
                        found = true;
                        break;
                    }
                    k += 1;
                }
                if !found {
                    state.raw_string_hashes = Some(hashes);
                }
                continue;
            }
        }

        code.push(chars[i]);
        i += 1;
    }

    StrippedLine { code, comment }
}

/// Does a raw-string end delimiter (`"` followed by `hashes` `#`) begin at
/// `pos` in `chars`? Allocation-free: replaces the former
/// `chars[pos..].iter().collect::<String>().starts_with(&delim)` per-char probe,
/// which made raw-string scanning O(N²) in allocations over a line.
fn raw_string_end_matches(chars: &[char], pos: usize, hashes: usize) -> bool {
    if pos >= chars.len() || chars[pos] != '"' {
        return false;
    }
    if pos + 1 + hashes > chars.len() {
        return false;
    }
    chars[pos + 1..pos + 1 + hashes].iter().all(|&c| c == '#')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn js_ts_patch_sections_excludes_rust_before_legacy_analysis() {
        let patch = "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-pub fn old() {}\n+pub fn new() {}\ndiff --git a/src/api.ts b/src/api.ts\n--- a/src/api.ts\n+++ b/src/api.ts\n@@ -1 +0,0 @@\n-export function keptByLegacy() {}\n";
        let filtered = js_ts_patch_sections(patch);
        assert!(!filtered.contains("src/lib.rs"));
        assert!(!filtered.contains("pub fn old"));
        assert!(filtered.contains("src/api.ts"));
        assert!(filtered.contains("keptByLegacy"));
    }

    #[test]
    fn js_ts_patch_sections_is_side_aware_for_cross_language_renames() {
        let rust_to_ts = "diff --git a/src/lib.rs b/src/api.ts\nsimilarity index 61%\nrename from src/lib.rs\nrename to src/api.ts\n--- a/src/lib.rs\n+++ b/src/api.ts\n@@ -1 +1 @@\n-pub fn rust_removed() {}\n+export function js_added() {}\n";
        let filtered = js_ts_patch_sections(rust_to_ts);
        assert!(filtered.contains("src/api.ts"));
        assert!(filtered.contains("js_added"));
        assert!(!filtered.contains("src/lib.rs"));
        assert!(!filtered.contains("rust_removed"));

        let ts_to_rust = "diff --git a/src/api.ts b/src/lib.rs\nsimilarity index 61%\nrename from src/api.ts\nrename to src/lib.rs\n--- a/src/api.ts\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-export function js_removed() {}\n+pub fn rust_added() {}\n";
        let filtered = js_ts_patch_sections(ts_to_rust);
        assert!(filtered.contains("src/api.ts"));
        assert!(filtered.contains("js_removed"));
        assert!(!filtered.contains("src/lib.rs"));
        assert!(!filtered.contains("rust_added"));
    }

    #[test]
    fn js_ts_patch_sections_decodes_quoted_paths_and_preserves_js_renames() {
        let patch = "diff --git \"a/src/quoted\\040old.ts\" \"b/src/quoted\\040new.ts\"\nsimilarity index 70%\nrename from \"src/quoted old.ts\"\nrename to \"src/quoted new.ts\"\n--- \"a/src/quoted\\040old.ts\"\n+++ \"b/src/quoted\\040new.ts\"\n@@ -1,2 +1,2 @@\n export const stable = true;\n-export function old_name() {}\n+export function new_name() {}\n";
        let filtered = js_ts_patch_sections(patch);
        assert!(filtered.contains("src/quoted new.ts"));
        assert!(filtered.contains("old_name"));
        assert!(filtered.contains("new_name"));
        assert!(filtered.contains("export const stable"));
    }

    #[test]
    fn js_ts_patch_sections_handles_dev_null_add_and_delete() {
        let added = "diff --git a/src/new.ts b/src/new.ts\nnew file mode 100644\n--- /dev/null\n+++ b/src/new.ts\n@@ -0,0 +1 @@\n+export const added = 1;\n";
        let deleted = "diff --git a/src/old.ts b/src/old.ts\ndeleted file mode 100644\n--- a/src/old.ts\n+++ /dev/null\n@@ -1 +0,0 @@\n-export const removed = 1;\n";
        assert!(js_ts_patch_sections(added).contains("export const added"));
        assert!(js_ts_patch_sections(deleted).contains("export const removed"));
    }

    #[test]
    fn js_ts_patch_sections_does_not_parse_removed_content_as_old_marker() {
        let patch = "diff --git a/src/api.ts b/src/api.ts\n--- a/src/api.ts\n+++ b/src/api.ts\n@@ -1,2 +1 @@\n--- content collision\n-export function removed() {}\n";
        let filtered = js_ts_patch_sections(patch);
        assert!(filtered.contains("--- content collision"));
        assert!(filtered.contains("removed"));
    }

    #[test]
    fn js_ts_patch_sections_does_not_parse_added_content_as_new_marker() {
        let patch = "diff --git a/src/api.ts b/src/api.ts\n--- a/src/api.ts\n+++ b/src/api.ts\n@@ -1 +1,2 @@\n export const kept = true;\n+++ content collision\n";
        let filtered = js_ts_patch_sections(patch);
        assert!(filtered.contains("+++ content collision"));
        assert!(filtered.contains("src/api.ts"));
    }

    #[test]
    fn js_ts_patch_sections_rejects_marker_header_identity_mismatches() {
        for patch in [
            "diff --git a/src/lib.rs b/src/api.ts\n--- a/src/fake.ts\n+++ b/src/api.ts\n@@ -1 +1 @@\n-pub fn rust_secret() {}\n+export function js_added() {}\n",
            "diff --git a/src/api.ts b/src/lib.rs\n--- a/src/api.ts\n+++ b/src/fake.ts\n@@ -1 +1 @@\n-export function js_secret() {}\n+pub fn rust_added() {}\n",
            "diff --git \"a/src/quoted\\040old.ts\" \"b/src/quoted\\040new.ts\"\n--- \"a/src/other\\040old.ts\"\n+++ \"b/src/quoted\\040new.ts\"\n@@ -1 +1 @@\n-export function old_api() {}\n+export function new_api() {}\n",
        ] {
            assert_eq!(js_ts_patch_sections(patch), "", "{patch}");
        }
    }

    #[test]
    fn js_ts_patch_sections_rejects_malformed_or_truncated_identity_headers() {
        for patch in [
            "diff --git a/src/api.ts\n--- a/src/api.ts\n+++ b/src/api.ts\n@@ -1 +1 @@\n-export const old_api = 1;\n+export const new_api = 1;\n",
            "diff --git \"a/src/api.ts\" \"b/src/api.ts\n--- \"a/src/api.ts\"\n+++ \"b/src/api.ts\"\n@@ -1 +1 @@\n-export const old_api = 1;\n+export const new_api = 1;\n",
            "diff --git a/src/api.ts b/src/api.ts\n--- \"a/src/api.ts\n+++ b/src/api.ts\n@@ -1 +1 @@\n-export const old_api = 1;\n+export const new_api = 1;\n",
            "diff --git a/src/api.ts b/src/api.ts\n--- /dev/null\n+++ b/src/api.ts\n@@ -0,0 +1 @@\n+export const unproven_add = 1;\n",
            "diff --git a/src/api.ts b/src/api.ts\nnew file mode 100644\n--- a/src/api.ts\n+++ b/src/api.ts\n@@ -0,0 +1 @@\n+export const contradictory_add = 1;\n",
            "diff --git a/src/api.ts b/src/api.ts\n--- a/src/api.ts\n@@ -1 +0,0 @@\n-export const partial_markers = 1;\n",
            "diff --git a/src/api.ts b/src/api.ts\n--- a/src/api.ts\n--- a/src/api.ts\n+++ b/src/api.ts\n@@ -1 +0,0 @@\n-export const duplicate_markers = 1;\n",
        ] {
            assert_eq!(js_ts_patch_sections(patch), "", "{patch}");
        }
    }

    #[test]
    fn js_ts_patch_sections_rejects_hunks_without_both_file_markers() {
        let patch = "diff --git a/src/lib.rs b/src/api.ts\nsimilarity index 61%\nrename from src/lib.rs\nrename to src/api.ts\n@@ -1 +1 @@\n-pub fn rust_secret() {}\n+export function js_added() {}\n";
        assert_eq!(js_ts_patch_sections(patch), "");
    }

    #[test]
    fn js_ts_patch_sections_keeps_mode_proven_add_delete_without_hunks() {
        let added =
            "diff --git a/src/new.ts b/src/new.ts\nnew file mode 100644\nindex 0000000..1111111\n";
        let deleted = "diff --git a/src/old.ts b/src/old.ts\ndeleted file mode 100644\nindex 1111111..0000000\n";
        assert!(js_ts_patch_sections(added).contains("+++ b/src/new.ts"));
        assert!(js_ts_patch_sections(added).contains("--- /dev/null"));
        assert!(js_ts_patch_sections(deleted).contains("--- a/src/old.ts"));
        assert!(js_ts_patch_sections(deleted).contains("+++ /dev/null"));
    }

    #[test]
    fn test_classify_rs_file() {
        assert_eq!(
            classify_review_file("src/main.rs"),
            ReviewFileCategory::Code
        );
        assert_eq!(
            classify_review_file("lib/parser.rs"),
            ReviewFileCategory::Code
        );
    }

    #[test]
    fn test_classify_md_file() {
        assert_eq!(
            classify_review_file("README.md"),
            ReviewFileCategory::NonCode
        );
        assert_eq!(
            classify_review_file("docs/guide.md"),
            ReviewFileCategory::NonCode
        );
    }

    /// One classifier for every consumer: XCTest sources are tests, the README
    /// next to them is still non-code, production Swift is still code.
    #[test]
    fn test_classify_xctest_swift() {
        assert_eq!(
            classify_review_file("macos/CodescribeTests/OverlayChannelMapTests.swift"),
            ReviewFileCategory::Test
        );
        assert_eq!(
            classify_review_file("macos/CodescribeTests/NativeAccessibilityProbe.swift"),
            ReviewFileCategory::Test
        );
        assert_eq!(
            classify_review_file("macos/CodescribeTests/README.md"),
            ReviewFileCategory::NonCode
        );
        assert_eq!(
            classify_review_file("macos/Codescribe/Screens/Overlay/OverlayChannelMapModel.swift"),
            ReviewFileCategory::Code
        );
        assert!(!is_non_code_file(
            "macos/CodescribeTests/OverlayChannelMapTests.swift"
        ));
        assert!(is_non_code_file("macos/CodescribeTests/README.md"));
    }

    /// The 184 paths of one real review (Codescribe PR #225 pack, 2026-11-07),
    /// classified by the same helper the report, dashboard, coverage and risk
    /// signals read. Asserted is the XCTest and shell-script classification:
    /// the 63 Swift sources under `macos/CodescribeTests/` are tests, the README
    /// beside them stays non-code, and `scripts/build-app.sh` + `scripts/test-swift.sh`
    /// classify as code, yielding 88 code / 83 test / 13 other. Nothing here
    /// claims the remaining categories are right; they are recorded as the
    /// classifier sees them today.
    #[test]
    fn classify_review_file_pr225_paths_count_xctest_sources_as_tests() {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/review_file_paths/codescribe_pr225.paths");
        let text = std::fs::read_to_string(&fixture).expect("fixture");
        let paths: Vec<&str> = text.lines().filter(|line| !line.is_empty()).collect();
        assert_eq!(paths.len(), 184);

        let (mut code, mut test, mut other) = (0usize, 0usize, 0usize);
        for path in &paths {
            match classify_review_file(path) {
                ReviewFileCategory::Code => code += 1,
                ReviewFileCategory::Test => test += 1,
                _ => other += 1,
            }
        }
        assert_eq!((code, test, other), (88, 83, 13));

        let xctest: Vec<&str> = paths
            .iter()
            .copied()
            .filter(|path| path.starts_with("macos/CodescribeTests/") && path.ends_with(".swift"))
            .collect();
        assert_eq!(xctest.len(), 63);
        for path in xctest {
            assert_eq!(
                classify_review_file(path),
                ReviewFileCategory::Test,
                "{path}"
            );
        }

        assert!(paths.contains(&"macos/CodescribeTests/README.md"));
        assert_eq!(
            classify_review_file("macos/CodescribeTests/README.md"),
            ReviewFileCategory::NonCode
        );
        assert!(paths.contains(&"macos/Codescribe/Screens/Overlay/OverlayChannelMapModel.swift"));
        assert_eq!(
            classify_review_file("macos/Codescribe/Screens/Overlay/OverlayChannelMapModel.swift"),
            ReviewFileCategory::Code
        );
    }

    #[test]
    fn test_classify_json_i18n_file() {
        assert_eq!(
            classify_review_file("src/locales/en.json"),
            ReviewFileCategory::I18n
        );
        assert_eq!(
            classify_review_file("assets/i18n/fr.json"),
            ReviewFileCategory::I18n
        );
        assert_eq!(
            classify_review_file("translations/de.json"),
            ReviewFileCategory::NonCode, // no leading /translations/ segment
        );
        assert_eq!(
            classify_review_file("src/translations/de.json"),
            ReviewFileCategory::I18n
        );
    }

    #[test]
    fn test_classify_selftest_and_shell_scripts() {
        assert_eq!(
            classify_review_file("scripts/installer.sh"),
            ReviewFileCategory::Code
        );
        assert_eq!(
            classify_review_file("hooks/pre_commit-selftest.py"),
            ReviewFileCategory::Test
        );
        assert_eq!(
            classify_review_file("hooks/pre_commit_selftest.py"),
            ReviewFileCategory::Test
        );
        assert_eq!(
            classify_review_file("scripts/installer-selftest.sh"),
            ReviewFileCategory::Test
        );
        assert_eq!(
            classify_review_file("scripts/installer_selftest.sh"),
            ReviewFileCategory::Test
        );
        assert!(!is_non_code_file("scripts/installer.sh"));
        assert!(!is_non_code_file("scripts/installer-selftest.sh"));
        assert!(!is_non_code_file("hooks/pre_commit-selftest.py"));
    }

    #[test]
    fn test_is_non_code_file() {
        // Code and Test should return false
        assert!(!is_non_code_file("src/lib.rs"));
        // NonCode should return true
        assert!(is_non_code_file("README.md"));
        // Config should return true
        assert!(is_non_code_file("package.json"));
        // Asset should return true
        assert!(is_non_code_file("logo.png"));
        // I18n should return true
        assert!(is_non_code_file("src/locales/en.json"));
    }

    #[test]
    fn test_parse_patch_new_start_standard_hunk() {
        assert_eq!(parse_patch_new_start("@@ -10,3 +20,5 @@"), Some(20));
        assert_eq!(parse_patch_new_start("@@ -0,0 +1,42 @@"), Some(1));
        assert_eq!(
            parse_patch_new_start("@@ -100,10 +200,15 @@ fn context()"),
            Some(200)
        );
    }

    #[test]
    fn test_parse_patch_new_start_no_hunk() {
        assert_eq!(parse_patch_new_start("+pub fn added() {}"), None);
        assert_eq!(parse_patch_new_start("regular line"), None);
        assert_eq!(parse_patch_new_start("--- a/file.rs"), None);
    }

    #[test]
    fn test_contains_token_match_exact() {
        // Exact token match (surrounded by non-identifier boundaries)
        assert!(contains_token_match("use foo::bar;", "bar"));
        assert!(contains_token_match("bar is here", "bar"));
        assert!(contains_token_match("call(bar)", "bar"));

        // Should NOT match inside a larger identifier
        assert!(!contains_token_match("use foobar;", "bar"));
        assert!(!contains_token_match("barnacle::swim()", "bar"));
        assert!(!contains_token_match("rebar_count", "bar"));

        // Underscore is an identifier byte, so embedded matches fail
        assert!(!contains_token_match("foo_bar_baz", "bar"));

        // Exact full match
        assert!(contains_token_match("bar", "bar"));
    }

    #[test]
    fn test_contains_path_token_match_treats_underscore_and_dash_as_boundary() {
        // PR #12 review #23: a security keyword must match inside snake/kebab
        // path segments — `_` and `-` are boundaries for PATH matching.
        assert!(contains_path_token_match("src/auth_token.rs", "auth"));
        assert!(contains_path_token_match("src/token-auth.rs", "auth"));
        assert!(contains_path_token_match("src/auth.rs", "auth"));
        assert!(contains_path_token_match("crypto/mod.rs", "crypto"));

        // But an alphanumeric-adjacent substring is still NOT a token match:
        // "author" must not trip the "auth" keyword.
        assert!(!contains_path_token_match("src/author.rs", "auth"));
        assert!(!contains_path_token_match("src/reauth.rs", "auth"));
        assert!(!contains_path_token_match("src/auth2fa.rs", "auth"));

        // Path matching diverges from identifier matching exactly on `_`.
        assert!(contains_path_token_match("foo_bar_baz", "bar"));
        assert!(!contains_token_match("foo_bar_baz", "bar"));
    }

    #[test]
    fn test_strip_long_raw_string_single_line() {
        // A long, multi-hash raw string must be stripped in full on one line,
        // with the trailing code preserved. Exercises the allocation-free
        // delimiter scan on a long body.
        let body = "a\"#".repeat(1000); // embeds `"#` sequences that are NOT the `"##` terminator
        let line = format!("let x = r##\"{body}\"## + 1;");
        let mut state = RustLexState::default();
        let out = strip_rust_non_code(&line, &mut state, false);

        assert_eq!(out.code, "let x =  + 1;");
        assert!(state.raw_string_hashes.is_none());
    }

    #[test]
    fn test_strip_long_raw_string_multiline_carry() {
        // Unterminated long raw string carries state to the next line, then
        // closes on the correct `"##` delimiter.
        let mut state = RustLexState::default();

        let open = format!("let x = r##\"{}", "z".repeat(2000));
        let out1 = strip_rust_non_code(&open, &mut state, false);
        assert_eq!(out1.code, "let x = ");
        assert_eq!(state.raw_string_hashes, Some(2));

        let close = format!("{}\"## ;", "z".repeat(2000));
        let out2 = strip_rust_non_code(&close, &mut state, false);
        assert_eq!(out2.code, " ;");
        assert!(state.raw_string_hashes.is_none());
    }

    #[test]
    fn js_ts_export_names_the_binding_importers_use() {
        for (line, name, type_only) in [
            (
                "export const listTrackedSources = async (cwd) => {",
                "listTrackedSources",
                false,
            ),
            ("  export let counter = 0;", "counter", false),
            ("export async function load(path) {", "load", false),
            ("export function* walk(root) {", "walk", false),
            ("export declare function f(): void;", "f", false),
            ("export abstract class Base<T> {", "Base", false),
            ("export const enum Mode { A, B }", "Mode", false),
            ("export interface Props {", "Props", true),
            ("export type Id = string;", "Id", true),
            ("export default function main() {}", "default", false),
            ("export default {", "default", false),
        ] {
            let export = js_ts_export("src/a.ts", line).unwrap_or_else(|| panic!("{line}"));
            assert_eq!(
                (export.name.as_str(), export.type_only),
                (name, type_only),
                "{line}"
            );
        }
        for line in [
            "export { a, b } from './x';",
            "export * from './x';",
            "export type { A } from './x';",
            "export = foo;",
            "export const { a, b } = obj;",
            "exports.foo = 1;",
            "exportFoo();",
        ] {
            assert_eq!(js_ts_export("src/a.ts", line), None, "{line}");
        }
        for line in [
            "export { a } from './x';",
            "export{ a } from './x';",
            "export\t{ a } from './x';",
            "export* from './x';",
            "export= foo;",
            "export/* list */{ a } from './x';",
            "export/* star */* from './x';",
            "export/* assignment */= foo;",
        ] {
            assert!(is_js_ts_export_line("src/a.ts", line), "{line}");
        }
        for line in ["exported { a }", "export!(a)", "exports.a = 1;"] {
            assert!(!is_js_ts_export_line("src/a.ts", line), "{line}");
        }
    }

    #[test]
    fn js_ts_export_contract_ignores_formatting_and_implementation() {
        // A line without JSX gets the same verdict where JSX may be written.
        let same = |before: &str, after: &str| {
            let verdict = js_contracts_equal("src/a.ts", before, after);
            assert_eq!(
                js_contracts_equal("src/a.tsx", before, after),
                verdict,
                "{before} / {after}"
            );
            verdict
        };

        // The vbl-190 vector: a block body became an expression body.
        assert!(same(
            "export const listTrackedSources = async (cwd) => {",
            "export const listTrackedSources = async (cwd) =>"
        ));
        assert!(same(
            "export const f = (a) => a + 1;",
            "export const f = (a) => {"
        ));
        assert!(same(
            "export const f = x => x.id",
            "export const f = (x) => x.name"
        ));
        assert!(same(
            "export const f = ( a,b, ) => {",
            "export const f = (a, b) =>"
        ));
        assert!(same(
            "export function f(a, b) {",
            "export function f(a, b) { return a + b; }"
        ));
        assert!(same(
            "export function f(): Promise<void> {",
            "export function f(): Promise<void> { await g(); }"
        ));
        assert!(same(
            "export class Client { method() { return 1; } }",
            "export class Client { method() { return 2; } }"
        ));
        assert!(same(
            "export default class { method() { return old; } }",
            "export default class { method() { return new; } }"
        ));
        assert!(same(
            "export class Client { method(): { value: string } { return { value: 'a' }; } }",
            "export class Client { method(): { value: string } { return { value: 'b' }; } }"
        ));
        assert!(same(
            "export default async (req) => {",
            "export default async req =>"
        ));
        assert!(same(
            "export const LIMIT = 10; // per page",
            "export const LIMIT = 10;"
        ));
        // Comments are comments wherever they stand.
        assert!(same(
            "export const LIMIT = 10;// old",
            "export const LIMIT = 10;// new"
        ));
        assert!(same(
            "export const LIMIT = 1 /* old */;",
            "export const LIMIT = 1 /* new */;"
        ));
        assert!(same(
            "export const HALF = TOTAL / 2; // old",
            "export const HALF = TOTAL / 2;"
        ));
        // The `//` closing an escaped-slash regular expression is not one.
        assert!(same(
            r"export const SLASH = /a\//; // old",
            r"export const SLASH = /a\//;"
        ));
        // A `/` after a closing brace divides, so the comment stays a comment.
        assert!(same(
            "export const VALUE = {} / 2; // old",
            "export const VALUE = {} / 2; // new"
        ));
        assert!(same(
            "export const HALF = function () {} / 2; // old",
            "export const HALF = function () {} / 2; // new"
        ));
        assert!(same(
            "export const HALF = function<T>() {} / 2; // old",
            "export const HALF = function<T>() {} / 2; // new"
        ));
        assert!(same(
            "export const HALF = function (): number {} / 2; // old",
            "export const HALF = function (): number {} / 2; // new"
        ));
        assert!(same(
            "export const HALF = function (): { value: number } {} / 2; // old",
            "export const HALF = function (): { value: number } {} / 2; // new"
        ));
        for line in [
            "const x = function named() {} / 2",
            "const x = function* () {} / 2",
            "const x = function* named() {} / 2",
            "const x = async function () {} / 2",
            "const x = function<T>() {} / 2",
            "const x = function (): number {} / 2",
            "const x = function (): { value: number } {} / 2",
            "return function () {} / 2",
            "typeof function () {} / 2",
            "delete function () {} / 2",
            "value instanceof function () {} / 2",
            "value in function () {} / 2",
            "for (const value of function () {} / 2)",
            "const x = (function () {}) / 2",
        ] {
            let slash = line.rfind("/ 2").unwrap();
            assert!(
                js_lex(line)
                    .iter()
                    .any(|lexeme| { lexeme.start == slash && lexeme.kind == JsLexKind::Code('/') }),
                "{line}"
            );
        }
        let statement_regex = "const f = function () {}; if (x) {} /[{]/.test(x)";
        let slash = statement_regex.rfind("/[{]/").unwrap();
        assert!(
            js_lex(statement_regex)
                .iter()
                .any(|lexeme| lexeme.start == slash && lexeme.kind == JsLexKind::Literal)
        );
        // A later declarator's own arrow body is implementation too, and a
        // comma between type arguments does not start a declarator.
        assert!(same(
            "export const f = (x) => x, legacy = 1;",
            "export const f = (x) => y, legacy = 1;"
        ));
        assert!(same(
            "export const a = (x) => x, b = (y) => y;",
            "export const a = (x) => 1, b = y => 2;"
        ));
        assert!(same(
            "export const make = () => create<A, B>();",
            "export const make = () => create<A, B>(1);"
        ));
        // A type parameter's default is not the initializer: the body after
        // the initializer's own arrow is still implementation.
        assert!(same(
            "export const f: <T = unknown>(x: T) => R = (x) => old;",
            "export const f: <T = unknown>(x: T) => R = (x) => new;"
        ));
        // A regular expression may follow a control-flow condition: its
        // brackets are not the body's.
        assert!(same(
            "export function f(x) { if (x) /[{]/.test(x); }",
            "export function f(x) { if (x) /[{]/.test(y); }"
        ));
        assert!(same(
            "export function f(x) { while (x) /[}]/.exec(x); }",
            "export function f(x) { while (x) /[}]/.exec(y); }"
        ));
        // A call's or a method's `)` still ends an operand: the `/` divides.
        assert!(same(
            "export const HALF = f(x) / 2; // old",
            "export const HALF = f(x) / 2; // new"
        ));
        assert!(same(
            "export const HALF = value.if(x) / 2; // old",
            "export const HALF = value.if(x) / 2; // new"
        ));
        // A regular expression may follow a statement block too; the `}` of
        // an object literal still ends an operand.
        assert!(same(
            "export function f(x) { if (x) {} /[{]/.test(x); }",
            "export function f(x) { if (x) {} /[{]/.test(y); }"
        ));
        assert!(same(
            "export function f(x) { if (x) {} else {} /[}]/.exec(x); }",
            "export function f(x) { if (x) {} else {} /[}]/.exec(y); }"
        ));
        assert!(same(
            "export function f(x) { try {} catch {} /[{]/.test(x); }",
            "export function f(x) { try {} catch {} /[{]/.test(y); }"
        ));
        assert!(same(
            "export function f(x) { x; {} /[{]/.test(x); }",
            "export function f(x) { x; {} /[{]/.test(y); }"
        ));
        assert!(same(
            "export function f(x) { return {} / 2; } // old",
            "export function f(x) { return {} / 2; } // new"
        ));
        assert!(same(
            "export const HALF = x ? {} : {} / 2; // old",
            "export const HALF = x ? {} : {} / 2; // new"
        ));
        assert!(same(
            "export default {} / 2; // old",
            "export default {} / 2; // new"
        ));
        // A comment before the final `;` is a comment too.
        assert!(same(
            "export function f() { return 1 };",
            "export function f() { return 1 } /* note */;"
        ));
        assert!(same(
            "export function f() { return 1 } /* old */ ;",
            "export function f() { return 2 } /* new */;"
        ));

        // What importers see still differs.
        assert!(!same(
            "export const f = async (cwd) => {",
            "export const f = async (cwd, options) =>"
        ));
        assert!(!same(
            "export function f(a: number): number {",
            "export function f(a: string): string {"
        ));
        assert!(!same(
            "export const LIMIT = 10;",
            "export const LIMIT = 20;"
        ));
        // A body written on an interface's line is its contract.
        assert!(!same(
            "export interface Props { id: number }",
            "export interface Props { id: string }"
        ));
        // An overload has no body: its return-type literal stays.
        assert!(!same(
            "export function f(): { a: number };",
            "export function f(): { a: string };"
        ));
        // An arrow in the type annotation is not the initializer's arrow.
        assert!(!same(
            "export const f: (a: A) => void = (a) => {",
            "export const f: (a: B) => void = (a) => {"
        ));
        // Neither is an arrow after a type parameter's default, nor one in a
        // later declarator's annotation.
        assert!(!same(
            "export const f: <T = unknown>(x: T) => Old = (x) => value;",
            "export const f: <T = unknown>(x: T) => New = (x) => value;"
        ));
        assert!(!same(
            "export const f: <A, B = C>(x: A) => Old = (x) => x;",
            "export const f: <A, B = C>(x: A) => New = (x) => x;"
        ));
        assert!(!same(
            "export const a = 1, b: () => Old = f;",
            "export const a = 1, b: () => New = f;"
        ));
        assert!(!same(
            "export const a = (x) => x, b: () => Old = f;",
            "export const a = (x) => x, b: () => New = f;"
        ));
        // Strings are opaque: no arrow or comment is found inside them.
        assert!(!same(
            "export const SEP = 'a => b';",
            "export const SEP = 'a => c';"
        ));
        assert!(!same(
            "export const URL = 'http://a';",
            "export const URL = 'http://b';"
        ));
        // So are regular expressions, character classes included.
        assert!(!same(
            "export const r = /a => b/;",
            "export const r = /a => c/;"
        ));
        assert!(!same(
            "export const PATTERN = /=>old/;",
            "export const PATTERN = /=>new/;"
        ));
        assert!(!same(
            "export const RE = /[/]=>old/;",
            "export const RE = /[/]=>new/;"
        ));
        // A division is not a regular expression.
        assert!(!same(
            "export const HALF = TOTAL / 2; // old",
            "export const HALF = TOTAL / 3; // old"
        ));
        // Whitespace between two operators separates two tokens.
        assert!(!same(
            "export const VALUE = a + ++b",
            "export const VALUE = a++ + b"
        ));
        // The declarators after an arrow body are exported bindings.
        assert!(!same(
            "export const handler = (x) => x, legacy = 1;",
            "export const handler = (x) => x;"
        ));
        assert!(!same(
            "export const a = (x) => x, b = (y) => y;",
            "export const a = (x) => x, c = (y) => y;"
        ));
        // Members written on a class's line are its API; a class whose body
        // opens on the line is not the empty class.
        assert!(!same(
            "export class Client { oldMethod() {} }",
            "export class Client { newMethod() {} }"
        ));
        assert!(!same(
            "export default class { oldMethod() {} }",
            "export default class { newMethod() {} }"
        ));
        assert!(!same(
            "export class Client { method(): { old: string } { return { old: 'x' }; } }",
            "export class Client { method(): { new: string } { return { new: 'x' }; } }"
        ));
        assert!(!same(
            "export class C { method(): keyof { old: string } { return 'old'; } }",
            "export class C { method(): keyof { new: string } { return 'new'; } }"
        ));
        assert!(!same(
            "export class C { method<T extends { old: string }>() {} }",
            "export class C { method<T extends { new: string }>() {} }"
        ));
        assert!(!same(
            "export class C { method(x: unknown): x is { old: string } {} }",
            "export class C { method(x: unknown): x is { new: string } {} }"
        ));
        assert!(!same(
            "export class C { field = value as { old: string }; }",
            "export class C { field = value as { new: string }; }"
        ));
        assert!(!same(
            "export class C { field = value satisfies { old: string }; }",
            "export class C { field = value satisfies { new: string }; }"
        ));
        assert!(!same(
            "export class Store extends Base {",
            "export class Store extends Base {}"
        ));
        // A return-type literal is contract, with or without `;`, ambient or
        // not: a `{` after `:` or `|` is in type position.
        assert!(!same(
            "export declare function load(): { old: string }",
            "export declare function load(): { new: string }"
        ));
        assert!(!same(
            "export function load(): { old: string }",
            "export function load(): { new: string }"
        ));
        assert!(!same(
            "export function load(): Result | { old: string }",
            "export function load(): Result | { new: string }"
        ));
    }

    fn js_contracts_equal(file: &str, before: &str, after: &str) -> bool {
        let contract = |line: &str| {
            js_ts_export(file, line)
                .unwrap_or_else(|| panic!("{line}"))
                .contract
        };
        contract(before) == contract(after)
    }

    #[test]
    fn js_ts_export_contract_reads_operators_groups_and_templates_as_tokens() {
        let same = |before: &str, after: &str| {
            let verdict = js_contracts_equal("src/a.ts", before, after);
            assert_eq!(
                js_contracts_equal("src/a.tsx", before, after),
                verdict,
                "{before} / {after}"
            );
            verdict
        };

        // A postfix update or a non-null assertion ends an operand, so the `/`
        // after it divides and the comment stays a comment.
        assert!(same(
            "export const NEXT = i++ / 2; // old",
            "export const NEXT = i++ / 2; // new"
        ));
        assert!(same(
            "export const HALF = total! / 2; // old",
            "export const HALF = total! / 2; // new"
        ));
        // A keyword read as a property name ends one as well.
        assert!(same(
            "export const HALF = mod.default / 2; // old",
            "export const HALF = mod.default / 2; // new"
        ));
        // Operator pairs no punctuator holds side by side need no gap.
        assert!(same(
            "export const VALUE = a + -b;",
            "export const VALUE = a+-b;"
        ));
        // Parentheses around a whole initializer group nothing.
        assert!(same(
            "export const f = ((x) => x);",
            "export const f = (x) => {"
        ));
        assert!(same(
            "export default ((x) => x);",
            "export default (x) => x"
        ));
        assert!(same(
            "export const LIMIT = (10);",
            "export const LIMIT = 10;"
        ));
        // A body written whole is implementation, `;` after it or not.
        assert!(same(
            "export function f() { return a; };",
            "export function f() {"
        ));
        // A conditional of another declarator does not hold this one's arrow.
        assert!(same(
            "export const a = c ? 1 : 2, f = (x) => x;",
            "export const a = c ? 1 : 2, f = (x) => y;"
        ));
        // A template ends at its closing backtick after an interpolation.
        assert!(same(
            "export const T = `${a}`; // old",
            "export const T = `${a}`; // new"
        ));

        // A prefix `!` or `default` starts an operand: the `/` after it opens
        // a regular expression, whose `//` is no comment.
        assert!(!same(
            "export const M = !/[//]old/.test(s);",
            "export const M = !/[//]new/.test(s);"
        ));
        assert!(!same(
            "export default /[//]old/;",
            "export default /[//]new/;"
        ));
        // A unary operator after a binary one of the same kind stays apart.
        assert!(!same(
            "export const VALUE = a - -b",
            "export const VALUE = a --b"
        ));
        // A comma expression is not two declarators, and a called group is
        // not the function it calls.
        assert!(!same(
            "export const pair = (a, b);",
            "export const pair = a, b;"
        ));
        assert!(!same(
            "export const f = ((x) => x)(1);",
            "export const f = (x) => x;"
        ));
        // An arrow in a conditional's branch is no body to cut at: the other
        // branch follows it. A generic arrow's `<A, B>` does not end the
        // conditional's reach, and `?.5` is a conditional too.
        assert!(!same(
            "export const pick = c ? (x) => 1 : (y) => 2;",
            "export const pick = c ? (x) => 1 : (y, z) => 2;"
        ));
        assert!(!same(
            "export const pick = c ? <A, B>(x: A) => 1 : (y) => 2;",
            "export const pick = c ? <A, B>(x: A) => 1 : (y, z) => 2;"
        ));
        assert!(!same(
            "export const pick = c ?.5 : (x) => 1;",
            "export const pick = c ?.5 : (x) => 2;"
        ));
        // A template nested in an interpolation is part of the outer one.
        assert!(!same(
            "export const T = `outer ${`=>old`}`;",
            "export const T = `outer ${`=>new`}`;"
        ));
        assert!(!same(
            "export const T = `${ '`' }//old`;",
            "export const T = `${ '`' }//new`;"
        ));
    }

    #[test]
    fn js_ts_export_contract_keeps_jsx_opaque_where_it_may_be_written() {
        for file in ["src/view.tsx", "src/view.jsx", "src/view.js"] {
            let same = |before: &str, after: &str| js_contracts_equal(file, before, after);

            // JSX text holds no comment, arrow or string.
            assert!(
                !same(
                    "export const footer = <p>See https://a.com</p>;",
                    "export const footer = <p>See https://b.com</p>;"
                ),
                "{file}"
            );
            assert!(
                !same(
                    "export const link = <a href=\"x\">a => b</a>;",
                    "export const link = <a href=\"x\">a => c</a>;"
                ),
                "{file}"
            );
            assert!(
                !same(
                    "export default <p>/* old */</p>;",
                    "export default <p>/* new */</p>;"
                ),
                "{file}"
            );
            assert!(
                !same(
                    "export const quote = <p>\"</p>;",
                    "export const quote = <p>\\\"</p>;"
                ),
                "{file}"
            );
            assert!(
                !same(
                    "export const empty = <>// old</>;",
                    "export const empty = <>// new</>;"
                ),
                "{file}"
            );
            // JSX is not the string of its text, with or without the `;` the
            // opaque literal keeps.
            for (jsx, string) in [
                (
                    "export const label = <p/>;",
                    "export const label = \"<p/>\";",
                ),
                ("export const label = <p/>", "export const label = \"<p/>\""),
                (
                    "export const label = <p/>;",
                    "export const label = \"<p/>;\";",
                ),
            ] {
                assert!(!same(jsx, string), "{file}: {jsx}");
            }
            // An arrow body written in JSX is still implementation.
            assert!(
                same(
                    "export const Row = () => <p>// old</p>;",
                    "export const Row = () => {"
                ),
                "{file}"
            );
            // The JSX ends where its element closes: a later declarator after
            // it is an exported binding, and the `}` after it closes a body.
            for (before, after) in [
                (
                    "export const handler = () => <div />, legacy = 1;",
                    "export const handler = () => <div />;",
                ),
                (
                    "export const List = () => <ul>{items.map((i) => <li>{i}</li>)}</ul>, legacy = 1;",
                    "export const List = () => <ul>{items.map((i) => <li>{i}</li>)}</ul>;",
                ),
                (
                    "export const Row = () => <p {...rest} onClick={() => go('/a')}>x</p>, b = 1;",
                    "export const Row = () => <p {...rest} onClick={() => go('/a')}>x</p>, b = 2;",
                ),
                (
                    "export const a = <A/>, f = () => <p>// x</p>, b = 1;",
                    "export const a = <A/>, f = () => <p>// x</p>, b = 2;",
                ),
            ] {
                assert!(!same(before, after), "{file}: {before}");
            }
            for (before, after) in [
                (
                    "export function Row() { return <p>old</p>; }",
                    "export function Row() { return <p>new</p>; }",
                ),
                (
                    "export const Row = () => <p>old</p>, legacy = 1;",
                    "export const Row = () => <p>new</p>, legacy = 1;",
                ),
                (
                    "export const Row = () => <p {...rest} onClick={() => go('/old')}>x</p>, b = 1;",
                    "export const Row = () => <p {...rest} onClick={() => go('/new')}>x</p>, b = 1;",
                ),
                (
                    "export const a = <A/>, f = () => <p>// old</p>, b = 1;",
                    "export const a = <A/>, f = () => <p>// new</p>, b = 1;",
                ),
                // An element still open at the end of the line holds the rest.
                (
                    "export const Row = () => <div className=\"old\">",
                    "export const Row = () => <div className=\"new\">",
                ),
            ] {
                assert!(same(before, after), "{file}: {before}");
            }
            // JSX this reader cannot follow may hide what follows it, so
            // nothing of that line is cut as implementation.
            assert!(
                !same(
                    "export const Row = () => <p>a > b</p>, legacy = 1;",
                    "export const Row = () => <p>a > b</p>;"
                ),
                "{file}"
            );
            assert!(
                !same(
                    "export const Row = () => <p>a > b</p>;",
                    "export const Row = () => <p>a > c</p>;"
                ),
                "{file}"
            );
        }

        let same = |before: &str, after: &str| js_contracts_equal("src/view.tsx", before, after);
        // Generic arrows, a generic function type in an annotation and a type
        // declaration write no JSX.
        assert!(same(
            "export const id = <T,>(x: T) => x;",
            "export const id = <T,>(x: T) => {"
        ));
        assert!(same(
            "export const pick = <T extends object>(v: T) => v;",
            "export const pick = <T extends object>(v: T) => {"
        ));
        assert!(same(
            "export const make = <T = unknown>() => create();",
            "export const make = <T = unknown>() => {"
        ));
        assert!(same(
            "export const f: <T>(x: T) => T = (x) => x;",
            "export const f: <T>(x: T) => T = (x) => {"
        ));
        assert!(same(
            "export type F = <T>(x: T) => T; // old",
            "export type F = <T>(x: T) => T; // new"
        ));
        // A comparison is no JSX.
        assert!(same(
            "export const LESS = a < b; // old",
            "export const LESS = a < b; // new"
        ));

        for (file, jsx) in [
            ("src/a.ts", false),
            ("src/a.d.ts", false),
            ("src/a.MTS", false),
            ("src/a.cts", false),
            ("src/a.tsx", true),
            ("src/a.jsx", true),
            ("src/a.js", true),
            ("src/a.mjs", true),
            ("src/a.cjs", true),
        ] {
            assert_eq!(js_ts_path_allows_jsx(file), jsx, "{file}");
        }
    }

    #[test]
    fn js_ts_export_is_nested_only_when_indented() {
        assert!(!js_ts_export_is_nested("export const value = 1;"));
        assert!(js_ts_export_is_nested("  export const value = 1;"));
        assert!(js_ts_export_is_nested("\texport function f() {"));
    }

    #[test]
    fn legacy_patch_sides_name_each_side_from_markers_before_the_first_hunk() {
        let mut sides = LegacyPatchSides::default();
        assert_eq!(
            sides.read("diff --git a/src/new.ts b/src/new.ts"),
            Some(LegacyPatchHeader::Section)
        );
        assert_eq!(
            sides.read("--- a/src/old.ts"),
            Some(LegacyPatchHeader::Marker)
        );
        assert_eq!(
            sides.read("+++ b/src/new.ts"),
            Some(LegacyPatchHeader::Marker)
        );
        assert_eq!(
            (sides.old.as_str(), sides.new.as_str()),
            ("src/old.ts", "src/new.ts")
        );

        // Inside a hunk, `--- a/…` is a removed line's content.
        assert_eq!(sides.read("@@ -1 +1 @@"), None);
        assert_eq!(sides.read("--- a/src/other.ts"), None);
        assert_eq!(sides.old, "src/old.ts");

        // A new section starts from its own header, `/dev/null` keeping it.
        assert_eq!(
            sides.read("diff --git a/src/added.ts b/src/added.ts"),
            Some(LegacyPatchHeader::Section)
        );
        assert_eq!(sides.read("--- /dev/null"), Some(LegacyPatchHeader::Marker));
        assert_eq!(
            sides.read("+++ b/src/added.ts\t"),
            Some(LegacyPatchHeader::Marker)
        );
        assert_eq!(
            (sides.old.as_str(), sides.new.as_str()),
            ("src/added.ts", "src/added.ts")
        );
        assert!(!sides.copy);

        // A copy section leaves its source in place, until the next section.
        sides.read("diff --git a/src/base.ts b/src/copy.ts");
        assert_eq!(
            sides.read("copy from src/base.ts"),
            Some(LegacyPatchHeader::Marker)
        );
        assert!(sides.copy);
        sides.read("@@ -1 +1 @@");
        assert_eq!(sides.read("copy from src/other.ts"), None);
        sides.read("diff --git a/src/next.ts b/src/next.ts");
        assert!(!sides.copy);
    }

    #[test]
    fn js_ts_patch_sections_keep_a_copy_section_a_copy() {
        let patch = "diff --git a/src/base.ts b/src/copy.ts\nsimilarity index 80%\ncopy from src/base.ts\ncopy to src/copy.ts\n--- a/src/base.ts\n+++ b/src/copy.ts\n@@ -1 +1 @@\n-export const a = 1;\n+export const a = 2;\n";
        let filtered = js_ts_patch_sections(patch);
        let mut sides = LegacyPatchSides::default();
        for line in filtered.lines() {
            sides.read(line);
        }
        assert!(sides.copy, "{filtered}");
        assert_eq!(
            (sides.old.as_str(), sides.new.as_str()),
            ("src/base.ts", "src/copy.ts"),
            "{filtered}"
        );

        // A rename is not a copy.
        let renamed = patch
            .replace("copy from", "rename from")
            .replace("copy to", "rename to");
        let filtered = js_ts_patch_sections(&renamed);
        let mut sides = LegacyPatchSides::default();
        for line in filtered.lines() {
            sides.read(line);
        }
        assert!(!sides.copy, "{filtered}");
    }

    #[test]
    fn parse_diff_git_target_path_handles_internal_side_separator_and_noprefix() {
        // Path containing literal ` b/` must not be truncated by `rfind(" b/")`.
        assert_eq!(
            parse_diff_git_target_path("diff --git a/src/a b/widget.rs b/src/a b/widget.rs")
                .as_deref(),
            Some("src/a b/widget.rs")
        );
        assert_eq!(
            parse_diff_git_target_path("diff --git a/src/a b/x b/y.rs b/src/a b/x b/y.rs")
                .as_deref(),
            Some("src/a b/x b/y.rs")
        );
        // Mnemonic prefix with internal separator.
        assert_eq!(
            parse_diff_git_target_path("diff --git c/src/a i/widget.rs i/src/a i/widget.rs")
                .as_deref(),
            Some("src/a i/widget.rs")
        );
        // Unambiguous rename with spaces.
        assert_eq!(
            parse_diff_git_target_path("diff --git a/src/old name.rs b/src/new name.rs").as_deref(),
            Some("src/new name.rs")
        );
        // Ambiguous unquoted rename with internal ` b/` returns None so `+++ ` resolves cleanly.
        assert_eq!(
            parse_diff_git_target_path("diff --git a/src/old.rs b/src/a b/new.rs"),
            None
        );
        assert_eq!(
            parse_plus_header_path("+++ b/src/a b/new.rs", None).as_deref(),
            Some("src/a b/new.rs")
        );
        // `diff.noprefix = true` with spaces and literal `b/` directory.
        assert_eq!(
            parse_diff_git_target_path("diff --git src/a b/widget.rs src/a b/widget.rs").as_deref(),
            Some("src/a b/widget.rs")
        );
        assert_eq!(
            parse_diff_git_target_path("diff --git b/src/lib.rs b/src/lib.rs").as_deref(),
            Some("b/src/lib.rs")
        );
        // C-quoted path containing literal ` b/`.
        assert_eq!(
            parse_diff_git_target_path(
                "diff --git \"a/src/a b/widget.rs\" \"b/src/a b/widget.rs\""
            )
            .as_deref(),
            Some("src/a b/widget.rs")
        );
    }

    #[test]
    fn js_ts_optional_trailing_parameter_excludes_overloads_and_ambient_declarations() {
        for (before, after) in [
            (
                "export function f(value: string): string;",
                "export function f(value: string, extra?: number): string;",
            ),
            (
                "export function f(value: string): string",
                "export function f(value: string, extra?: number): string",
            ),
            (
                "export function f(value: string): { ok: true };",
                "export function f(value: string, extra?: number): { ok: true };",
            ),
            (
                "export declare function f(value: string): string;",
                "export declare function f(value: string, extra?: number): string;",
            ),
            (
                "export function f(value: string): string;",
                "export function f(value: string, extra?: number): string {",
            ),
        ] {
            assert!(
                !js_ts_added_simple_optional_trailing_parameter(before, after),
                "overload or ambient signature must not be exempted: {before} -> {after}"
            );
        }

        for (before, after) in [
            (
                "export function f(value: string): string {",
                "export function f(value: string, extra?: number): string {",
            ),
            (
                "export async function f(value: string): Promise<string> {",
                "export async function f(value: string, extra?: number): Promise<string> {",
            ),
            (
                "export function f(value: string): string { return value; }",
                "export function f(value: string, extra?: number): string { return value; }",
            ),
            (
                "export function f(value: string): { ok: true } {",
                "export function f(value: string, extra?: number): { ok: true } {",
            ),
        ] {
            assert!(
                js_ts_added_simple_optional_trailing_parameter(before, after),
                "bodyful function implementation should keep optional trailing parameter exemption: {before} -> {after}"
            );
        }
    }
}
