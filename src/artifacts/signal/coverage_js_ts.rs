//! JS/TS/JSX module import, re-export, mock, and exported-symbol analysis for
//! coverage pairing.
//!
//! Uses `oxc_parser` + `oxc_ast_visit` instead of a hand-rolled lexer so JSX
//! text, regex literals, division operators, TS type arguments, `TSImportType`,
//! and Vitest 2.1+ `vi.mock(import(...))` are handled with full syntactic fidelity.

use super::coverage::stripped_test_stem;
use crate::git::FileChange;
use oxc_allocator::Allocator;
use oxc_ast::ast::{
    Argument, AssignmentExpression, AssignmentOperator, AssignmentTarget, BindingIdentifier,
    BindingPattern, CallExpression, ChainElement, Declaration, ExportAllDeclaration,
    ExportDefaultDeclaration, ExportDefaultDeclarationKind, ExportNamedDeclaration,
    ExportSpecifier, Expression, FormalParameters, FunctionBody, IdentifierReference,
    ImportDeclaration, ImportDeclarationSpecifier, ImportExpression, ImportSpecifier,
    JSXIdentifier, ObjectPropertyKind, StaticMemberExpression, TSImportEqualsDeclaration,
    TSImportType, TSInterfaceDeclaration, TSModuleDeclarationName, TSModuleReference, TSType,
    TSTypeAliasDeclaration, TSTypeAnnotation, TSTypeParameterDeclaration,
    TSTypeParameterInstantiation,
};
use oxc_ast_visit::{Visit, walk};
use oxc_parser::Parser;
use oxc_span::SourceType;
use std::collections::{HashMap, HashSet};
use std::path::Path;

const JS_TS_EXTENSIONS: &[&str] = &["ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs"];

pub(super) fn is_js_ts_file(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            JS_TS_EXTENSIONS
                .iter()
                .any(|known| ext.eq_ignore_ascii_case(known))
        })
}

fn strip_js_ts_extension(path: &str) -> Option<(&str, &str)> {
    let dot = path.rfind('.')?;
    if path[dot..].contains('/') {
        return None;
    }
    let ext = &path[dot + 1..];
    JS_TS_EXTENSIONS
        .iter()
        .any(|known| ext.eq_ignore_ascii_case(known))
        .then_some((&path[..dot], ext))
}

fn is_js_ts_barrel_path(path: &str) -> bool {
    let file_name = path.rsplit('/').next().unwrap_or(path);
    strip_js_ts_extension(file_name).is_some_and(|(stem, _)| stem.eq_ignore_ascii_case("index"))
}

fn target_dir_if_index(target_without_ext: &str) -> Option<&str> {
    if target_without_ext.eq_ignore_ascii_case("index") {
        return Some("");
    }
    let (dir, stem) = target_without_ext.rsplit_once('/')?;
    stem.eq_ignore_ascii_case("index").then_some(dir)
}

fn js_ts_extensions_match_nodenext(spec_ext: &str, target_ext: &str) -> bool {
    let spec_lower = spec_ext.to_ascii_lowercase();
    let target_lower = target_ext.to_ascii_lowercase();
    if spec_lower == target_lower {
        return true;
    }
    match spec_lower.as_str() {
        "js" => matches!(target_lower.as_str(), "ts" | "tsx" | "js" | "jsx"),
        "jsx" => matches!(target_lower.as_str(), "tsx" | "jsx"),
        "mjs" => matches!(target_lower.as_str(), "mts" | "mjs"),
        "cjs" => matches!(target_lower.as_str(), "cts" | "cjs"),
        _ => false,
    }
}

fn is_relative_js_ts_specifier(spec: &str) -> bool {
    spec == "." || spec == ".." || spec.starts_with("./") || spec.starts_with("../")
}

fn without_js_ts_extension(path: &str) -> &str {
    strip_js_ts_extension(path).map_or(path, |(stem, _)| stem)
}

/// `__mocks__/` and `__fixtures__/` files count as test files for the
/// filename heuristic, but they are mock implementations and data, not tests:
/// their imports are never evidence that a source module was exercised.
fn is_js_ts_mock_or_fixture_path(path: &str) -> bool {
    path.split('/')
        .any(|seg| seg == "__mocks__" || seg == "__fixtures__")
}

/// Monorepo container directories whose direct children are separate
/// applications or workspace packages (`apps/web`, `packages/ui`, ...).
const WORKSPACE_CONTAINERS: &[&str] = &["apps", "packages", "libs", "modules", "projects"];

/// Directory names commonly used as the root of a path alias (`@/*` ->
/// `src/*`, `app/*`, ...). Single-segment alias subpaths (`@/time`) only match
/// a target directly below one of these or the repository root.
const ALIAS_ROOT_DIRS: &[&str] = &["src", "app", "lib", "source"];

/// `apps/web` for `apps/web/src/x.ts`: the application or workspace package a
/// path belongs to, if it lives under a monorepo container directory.
fn workspace_root(path: &str) -> Option<&str> {
    let segments: Vec<&str> = path.split('/').collect();
    let container = segments
        .iter()
        .position(|seg| WORKSPACE_CONTAINERS.contains(seg))?;
    // The package name must be a directory, not the file itself.
    if container + 2 >= segments.len() {
        return None;
    }
    let end: usize = segments[..=container + 1]
        .iter()
        .map(|seg| seg.len() + 1)
        .sum::<usize>()
        - 1;
    Some(&path[..end])
}

fn in_different_workspaces(a: &str, b: &str) -> bool {
    matches!((workspace_root(a), workspace_root(b)), (Some(x), Some(y)) if x != y)
}

fn normalize_relative_js_ts_specifier(importer_path: &str, spec: &str) -> Option<String> {
    if spec.is_empty() || spec.contains('?') || spec.contains('#') {
        return None;
    }
    if !is_relative_js_ts_specifier(spec) {
        return None;
    }
    let mut parts: Vec<&str> = importer_path
        .rsplit_once('/')
        .map(|(dir, _)| dir)
        .unwrap_or("")
        .split('/')
        .filter(|seg| !seg.is_empty() && *seg != ".")
        .collect();

    for seg in spec.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }

    Some(parts.join("/"))
}

fn resolve_relative_js_ts_file_candidates(importer_path: &str, spec: &str) -> Vec<String> {
    let Some(normalized) = normalize_relative_js_ts_specifier(importer_path, spec) else {
        return Vec::new();
    };
    let mut candidates = Vec::new();
    if let Some((stem, ext)) = strip_js_ts_extension(&normalized) {
        let lower = ext.to_ascii_lowercase();
        match lower.as_str() {
            "js" => {
                candidates.push(format!("{stem}.js"));
                candidates.push(format!("{stem}.ts"));
                candidates.push(format!("{stem}.tsx"));
                candidates.push(format!("{stem}.jsx"));
            }
            "jsx" => {
                candidates.push(format!("{stem}.jsx"));
                candidates.push(format!("{stem}.tsx"));
            }
            "mjs" => {
                candidates.push(format!("{stem}.mjs"));
                candidates.push(format!("{stem}.mts"));
            }
            "cjs" => {
                candidates.push(format!("{stem}.cjs"));
                candidates.push(format!("{stem}.cts"));
            }
            _ => candidates.push(normalized),
        }
    } else {
        if !normalized.is_empty() {
            for ext in JS_TS_EXTENSIONS {
                candidates.push(format!("{normalized}.{ext}"));
            }
        }
        for ext in JS_TS_EXTENSIONS {
            if normalized.is_empty() {
                candidates.push(format!("index.{ext}"));
            } else {
                candidates.push(format!("{normalized}/index.{ext}"));
            }
        }
    }
    candidates
}

/// One reading of a non-relative specifier as a project-local path alias.
///
/// Without resolving `tsconfig.json` `paths` or `package.json` `imports`, a
/// specifier such as `@utils/time`, `$lib/time`, `#lib/time`, `@app/engine`
/// or `@/components/Button` is read as a subpath that must end the target's
/// path (`src/utils/time.ts`). A scoped specifier `@scope/pkg/sub` is also read
/// as a workspace package `pkg` owning `sub`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JsTsAliasCandidate<'s> {
    Subpath(&'s str),
    Package { pkg: &'s str, subpath: &'s str },
}

fn js_ts_alias_candidates(spec: &str) -> Vec<JsTsAliasCandidate<'_>> {
    let mut out = Vec::new();
    if spec.is_empty() || spec.contains('?') || spec.split('/').any(|seg| seg == "..") {
        return out;
    }
    for root_prefix in ["@/", "~/", "#/", "$/"] {
        if let Some(rest) = spec.strip_prefix(root_prefix) {
            out.push(JsTsAliasCandidate::Subpath(rest));
            return out;
        }
    }
    if spec.contains('#') && !spec.starts_with('#') {
        return out;
    }
    let (first, rest) = match spec.split_once('/') {
        Some((first, rest)) => (first, Some(rest)),
        None => (spec, None),
    };
    let has_sigil = first.starts_with(['@', '~', '#', '$']);
    if has_sigil {
        // `@utils/time` -> `utils/time`, `#lib/time` -> `lib/time`, `#time` -> `time`.
        if first.len() > 1 {
            out.push(JsTsAliasCandidate::Subpath(&spec[1..]));
        }
        if first.starts_with('@')
            && let Some(rest) = rest
            && let Some((pkg, subpath)) = rest.split_once('/')
            && !pkg.is_empty()
            && !subpath.is_empty()
        {
            out.push(JsTsAliasCandidate::Package { pkg, subpath });
        }
    } else if rest.is_some() {
        // `baseUrl`-style `components/Button`; a bare `react` or `time` is a package.
        out.push(JsTsAliasCandidate::Subpath(spec));
    }
    out
}

fn js_ts_alias_candidate_subpath<'s>(candidate: &JsTsAliasCandidate<'s>) -> &'s str {
    match candidate {
        JsTsAliasCandidate::Subpath(subpath) => subpath.trim_matches('/'),
        JsTsAliasCandidate::Package { subpath, .. } => subpath.trim_matches('/'),
    }
}

/// `pkg` must be the package directory owning the subpath: directly under a
/// workspace container (`packages/pkg`, `apps/pkg`) or at the repository root,
/// optionally followed by `src`.
fn js_ts_package_root_matches(prefix: &str, pkg: &str) -> bool {
    let package_dir = prefix.strip_suffix("/src").unwrap_or(prefix);
    let (parent, name) = package_dir.rsplit_once('/').unwrap_or(("", package_dir));
    name == pkg
        && (parent.is_empty()
            || WORKSPACE_CONTAINERS.contains(&parent.rsplit('/').next().unwrap_or(parent)))
}

fn js_ts_alias_candidate_matches_target(
    importer_path: &str,
    candidate: &JsTsAliasCandidate<'_>,
    target_without_ext: &str,
    target_ext: &str,
) -> bool {
    let raw_subpath = js_ts_alias_candidate_subpath(candidate);
    if raw_subpath.is_empty()
        || raw_subpath
            .split('/')
            .any(|seg| seg == "." || seg.is_empty())
    {
        return false;
    }
    let (subpath, had_explicit_ext) = match strip_js_ts_extension(raw_subpath) {
        Some((stem, spec_ext)) => {
            if !js_ts_extensions_match_nodenext(spec_ext, target_ext) {
                return false;
            }
            (stem, true)
        }
        None => (raw_subpath, false),
    };
    if subpath.is_empty() {
        return false;
    }

    let matches_path = |path: &str| -> bool {
        let prefix = if path == subpath {
            ""
        } else if let Some(prefix) = path.strip_suffix(subpath)
            && let Some(prefix) = prefix.strip_suffix('/')
        {
            prefix
        } else {
            return false;
        };
        match candidate {
            JsTsAliasCandidate::Package { pkg, .. } => js_ts_package_root_matches(prefix, pkg),
            JsTsAliasCandidate::Subpath(_) => {
                let plausible_root = subpath.contains('/')
                    || prefix.is_empty()
                    || ALIAS_ROOT_DIRS.contains(&prefix.rsplit('/').next().unwrap_or(prefix));
                // An alias resolves inside the importer's own application: a
                // test in `apps/web` importing `@/components/Button` does not
                // load `apps/admin/src/components/Button.tsx`.
                plausible_root && !in_different_workspaces(importer_path, path)
            }
        }
    };

    matches_path(target_without_ext)
        || (!had_explicit_ext
            && target_dir_if_index(target_without_ext)
                .is_some_and(|dir| !dir.is_empty() && matches_path(dir)))
}

pub(super) fn js_ts_specifier_matches_target(
    importer_path: &str,
    spec: &str,
    target_path: &str,
) -> bool {
    if spec.is_empty() || spec.contains('?') {
        return false;
    }
    let Some((target_without_ext, target_ext)) = strip_js_ts_extension(target_path) else {
        return false;
    };

    if is_relative_js_ts_specifier(spec) {
        let Some(normalized) = normalize_relative_js_ts_specifier(importer_path, spec) else {
            return false;
        };
        if let Some((norm_without_ext, norm_ext)) = strip_js_ts_extension(&normalized) {
            norm_without_ext == target_without_ext
                && js_ts_extensions_match_nodenext(norm_ext, target_ext)
        } else {
            (!normalized.is_empty() && normalized == target_without_ext)
                || target_dir_if_index(target_without_ext).is_some_and(|dir| dir == normalized)
        }
    } else {
        js_ts_alias_candidates(spec).iter().any(|candidate| {
            js_ts_alias_candidate_matches_target(
                importer_path,
                candidate,
                target_without_ext,
                target_ext,
            )
        })
    }
}

/// Index keys under which a specifier can match a target: the normalized
/// extension-less path of a relative specifier, or each alias subpath, which
/// must be a component suffix of the target (see [`js_ts_target_index_keys`]).
fn js_ts_specifier_index_keys(importer_path: &str, spec: &str) -> Vec<String> {
    if spec.is_empty() || spec.contains('?') {
        return Vec::new();
    }
    if is_relative_js_ts_specifier(spec) {
        return normalize_relative_js_ts_specifier(importer_path, spec)
            .map(|normalized| vec![without_js_ts_extension(&normalized).to_string()])
            .unwrap_or_default();
    }
    js_ts_alias_candidates(spec)
        .iter()
        .map(|candidate| {
            without_js_ts_extension(js_ts_alias_candidate_subpath(candidate)).to_string()
        })
        .filter(|key| !key.is_empty())
        .collect()
}

/// Every component suffix of the target's extension-less path (and of its
/// directory for an `index.*` file): `a/b/c`, `b/c`, `c`.
fn js_ts_target_index_keys(target_path: &str) -> Vec<&str> {
    let Some((without_ext, _)) = strip_js_ts_extension(target_path) else {
        return Vec::new();
    };
    let mut keys = Vec::new();
    push_path_suffixes(without_ext, &mut keys);
    if let Some(dir) = target_dir_if_index(without_ext) {
        push_path_suffixes(dir, &mut keys);
    }
    keys
}

fn push_path_suffixes<'p>(path: &'p str, keys: &mut Vec<&'p str>) {
    keys.push(path);
    for (idx, ch) in path.char_indices() {
        if ch == '/' {
            keys.push(&path[idx + 1..]);
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct JsTsModuleRefs {
    pub(super) runtime_imports: Vec<String>,
    /// Specifiers whose original module is loaded despite a mock:
    /// `vi.importActual`/`jest.requireActual`, and the specifier of a
    /// `vi.mock(spec, factory)` whose factory uses its `importOriginal` parameter.
    pub(super) actual_imports: Vec<String>,
    pub(super) reexports: Vec<String>,
    pub(super) mocked_modules: Vec<String>,
}

#[derive(Debug, Default)]
pub(super) struct JsTsAnalyzedFile {
    pub(super) refs: JsTsModuleRefs,
    pub(super) code_idents: HashSet<String>,
    pub(super) exported_symbols: Vec<String>,
}

pub(super) struct JsTsAnalysisCache {
    files: HashMap<String, Option<JsTsAnalyzedFile>>,
}

impl JsTsAnalysisCache {
    fn new() -> Self {
        Self {
            files: HashMap::new(),
        }
    }

    pub(super) fn ensure_loaded(
        &mut self,
        path: &str,
        read_file: &dyn Fn(&str) -> Option<String>,
    ) -> bool {
        if !self.files.contains_key(path) {
            let analyzed = read_file(path).map(|content| analyze_js_ts_source(path, &content));
            self.files.insert(path.to_string(), analyzed);
        }
        self.files.get(path).is_some_and(Option::is_some)
    }

    pub(super) fn get(&self, path: &str) -> Option<&JsTsAnalyzedFile> {
        self.files.get(path).and_then(Option::as_ref)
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

fn is_meaningful_js_ts_symbol(ident: &str) -> bool {
    const GENERIC_JS_TS_SYMBOLS: &[&str] = &[
        "default",
        "index",
        "types",
        "type",
        "props",
        "state",
        "data",
        "item",
        "items",
        "value",
        "values",
        "test",
        "tests",
        "init",
        "main",
        "config",
        "options",
        "error",
        "result",
        "utils",
        "helper",
        "helpers",
        "handler",
        "render",
        "format",
        "parse",
        "create",
        "update",
        "delete",
        "fetch",
        "load",
        "save",
        "open",
        "close",
        "start",
        "stop",
        "reset",
        "clear",
        "check",
        "name",
        "path",
        "list",
        "node",
        "from",
        "into",
        "true",
        "false",
        "null",
        "undefined",
    ];
    ident.len() >= 4 && !GENERIC_JS_TS_SYMBOLS.contains(&ident.to_ascii_lowercase().as_str())
}

fn unwrap_ts_wrappers<'a>(mut expr: &'a Expression<'a>) -> &'a Expression<'a> {
    loop {
        expr = expr.without_parentheses();
        match expr {
            Expression::TSAsExpression(inner) => expr = &inner.expression,
            Expression::TSSatisfiesExpression(inner) => expr = &inner.expression,
            Expression::TSNonNullExpression(inner) => expr = &inner.expression,
            Expression::TSTypeAssertion(inner) => expr = &inner.expression,
            _ => return expr,
        }
    }
}

fn extract_static_string(expr: &Expression<'_>) -> Option<String> {
    match expr.without_parentheses() {
        Expression::StringLiteral(lit) => Some(lit.value.as_str().to_string()),
        Expression::TemplateLiteral(tpl) => tpl.single_quasi().map(|q| q.as_str().to_string()),
        _ => None,
    }
}

fn static_member_obj_prop<'a>(expr: &'a Expression<'a>) -> Option<(&'a str, &'a str)> {
    match unwrap_ts_wrappers(expr) {
        Expression::StaticMemberExpression(member) => {
            if let Expression::Identifier(obj) = unwrap_ts_wrappers(&member.object) {
                Some((obj.name.as_str(), member.property.name.as_str()))
            } else {
                None
            }
        }
        Expression::ChainExpression(chain) => match &chain.expression {
            ChainElement::StaticMemberExpression(member) => {
                if let Expression::Identifier(obj) = unwrap_ts_wrappers(&member.object) {
                    Some((obj.name.as_str(), member.property.name.as_str()))
                } else {
                    None
                }
            }
            _ => None,
        },
        _ => None,
    }
}

fn collect_binding_pattern_idents(pattern: &BindingPattern<'_>, out: &mut impl FnMut(&str)) {
    match pattern {
        BindingPattern::BindingIdentifier(id) => out(id.name.as_str()),
        BindingPattern::ObjectPattern(obj) => {
            for prop in &obj.properties {
                collect_binding_pattern_idents(&prop.value, out);
            }
            if let Some(rest) = &obj.rest {
                collect_binding_pattern_idents(&rest.argument, out);
            }
        }
        BindingPattern::ArrayPattern(arr) => {
            for elem in arr.elements.iter().flatten() {
                collect_binding_pattern_idents(elem, out);
            }
            if let Some(rest) = &arr.rest {
                collect_binding_pattern_idents(&rest.argument, out);
            }
        }
        BindingPattern::AssignmentPattern(assign) => {
            collect_binding_pattern_idents(&assign.left, out);
        }
    }
}

fn first_param_name<'b>(params: &'b FormalParameters<'_>) -> Option<&'b str> {
    match &params.items.first()?.pattern {
        BindingPattern::BindingIdentifier(id) => Some(id.name.as_str()),
        _ => None,
    }
}

struct IdentifierUse<'n> {
    name: &'n str,
    found: bool,
}

impl<'a> Visit<'a> for IdentifierUse<'_> {
    fn visit_identifier_reference(&mut self, it: &IdentifierReference<'a>) {
        if it.name.as_str() == self.name {
            self.found = true;
        }
    }
}

fn body_references(body: &FunctionBody<'_>, name: &str) -> bool {
    let mut finder = IdentifierUse { name, found: false };
    finder.visit_function_body(body);
    finder.found
}

fn mock_factory_loads_original(factory: &Expression<'_>) -> bool {
    match unwrap_ts_wrappers(factory) {
        Expression::ArrowFunctionExpression(arrow) => {
            first_param_name(&arrow.params).is_some_and(|name| body_references(&arrow.body, name))
        }
        Expression::FunctionExpression(func) => func.body.as_ref().is_some_and(|body| {
            first_param_name(&func.params).is_some_and(|name| body_references(body, name))
        }),
        _ => false,
    }
}

#[derive(Default)]
struct JsTsModuleVisitor {
    refs: JsTsModuleRefs,
    code_idents: HashSet<String>,
    exported_symbols: Vec<String>,
    seen_exported_symbols: HashSet<String>,
}

impl JsTsModuleVisitor {
    fn push_exported_symbol(&mut self, ident: &str) {
        if is_meaningful_js_ts_symbol(ident) && self.seen_exported_symbols.insert(ident.to_string())
        {
            self.exported_symbols.push(ident.to_string());
        }
    }

    fn collect_exported_declaration(&mut self, decl: &Declaration<'_>) {
        match decl {
            Declaration::VariableDeclaration(var_decl) if !var_decl.declare => {
                let mut names = Vec::new();
                for declarator in &var_decl.declarations {
                    collect_binding_pattern_idents(&declarator.id, &mut |name| {
                        names.push(name.to_string());
                    });
                }
                for name in names {
                    self.push_exported_symbol(&name);
                }
            }
            Declaration::FunctionDeclaration(func) if !func.declare => {
                if let Some(id) = &func.id {
                    self.push_exported_symbol(id.name.as_str());
                }
            }
            Declaration::ClassDeclaration(cls) if !cls.declare => {
                if let Some(id) = &cls.id {
                    self.push_exported_symbol(id.name.as_str());
                }
            }
            Declaration::TSEnumDeclaration(en) if !en.declare => {
                self.push_exported_symbol(en.id.name.as_str());
            }
            Declaration::TSModuleDeclaration(module) if !module.declare => {
                if let TSModuleDeclarationName::Identifier(id) = &module.id {
                    self.push_exported_symbol(id.name.as_str());
                }
            }
            Declaration::TSImportEqualsDeclaration(imp) if !imp.import_kind.is_type() => {
                self.push_exported_symbol(imp.id.name.as_str());
            }
            _ => {}
        }
    }

    /// A mock whose factory uses its first parameter (`importOriginal` in
    /// Vitest, under any name) loads the original module: a partial mock.
    /// A factory that never touches it, or no factory, replaces the module.
    fn record_mock(&mut self, spec: String, factory: Option<&Expression<'_>>) {
        if factory.is_some_and(mock_factory_loads_original) {
            self.refs.actual_imports.push(spec.clone());
        }
        self.refs.mocked_modules.push(spec);
    }

    fn into_analyzed_file(self) -> JsTsAnalyzedFile {
        JsTsAnalyzedFile {
            refs: self.refs,
            code_idents: self.code_idents,
            exported_symbols: self.exported_symbols,
        }
    }
}

impl<'a> Visit<'a> for JsTsModuleVisitor {
    // Skip TypeScript type-only AST subtrees completely so `TSImportType`
    // (`type X = import("./time")["T"]`), type annotations, interfaces, and
    // generic type arguments never produce runtime imports or runtime `code_idents`.
    fn visit_ts_type(&mut self, _it: &TSType<'a>) {}
    fn visit_ts_type_annotation(&mut self, _it: &TSTypeAnnotation<'a>) {}
    fn visit_ts_type_alias_declaration(&mut self, _it: &TSTypeAliasDeclaration<'a>) {}
    fn visit_ts_interface_declaration(&mut self, _it: &TSInterfaceDeclaration<'a>) {}
    fn visit_ts_type_parameter_instantiation(&mut self, _it: &TSTypeParameterInstantiation<'a>) {}
    fn visit_ts_type_parameter_declaration(&mut self, _it: &TSTypeParameterDeclaration<'a>) {}
    fn visit_ts_import_type(&mut self, _it: &TSImportType<'a>) {}

    fn visit_import_declaration(&mut self, it: &ImportDeclaration<'a>) {
        if it.import_kind.is_type() {
            return;
        }
        let all_specifiers_type_only = it.specifiers.as_ref().is_some_and(|specs| {
            !specs.is_empty()
                && specs.iter().all(|spec| {
                    matches!(
                        spec,
                        ImportDeclarationSpecifier::ImportSpecifier(named)
                            if named.import_kind.is_type()
                    )
                })
        });
        if all_specifiers_type_only {
            return;
        }
        self.refs
            .runtime_imports
            .push(it.source.value.as_str().to_string());
        walk::walk_import_declaration(self, it);
    }

    fn visit_import_specifier(&mut self, it: &ImportSpecifier<'a>) {
        if it.import_kind.is_type() {
            return;
        }
        walk::walk_import_specifier(self, it);
    }

    fn visit_ts_import_equals_declaration(&mut self, it: &TSImportEqualsDeclaration<'a>) {
        if it.import_kind.is_type() {
            return;
        }
        if let TSModuleReference::ExternalModuleReference(ext) = &it.module_reference {
            self.refs
                .runtime_imports
                .push(ext.expression.value.as_str().to_string());
        }
        walk::walk_ts_import_equals_declaration(self, it);
    }

    fn visit_export_named_declaration(&mut self, it: &ExportNamedDeclaration<'a>) {
        if it.export_kind.is_type() {
            return;
        }
        if let Some(source) = &it.source {
            let all_specifiers_type_only =
                !it.specifiers.is_empty() && it.specifiers.iter().all(|s| s.export_kind.is_type());
            if !all_specifiers_type_only {
                self.refs.reexports.push(source.value.as_str().to_string());
                for spec in &it.specifiers {
                    if !spec.export_kind.is_type() {
                        let exported = spec.exported.name();
                        self.push_exported_symbol(exported.as_str());
                    }
                }
            }
        } else {
            if let Some(decl) = &it.declaration {
                self.collect_exported_declaration(decl);
            }
            for spec in &it.specifiers {
                if !spec.export_kind.is_type() {
                    let exported = spec.exported.name();
                    self.push_exported_symbol(exported.as_str());
                }
            }
        }
        walk::walk_export_named_declaration(self, it);
    }

    fn visit_export_specifier(&mut self, it: &ExportSpecifier<'a>) {
        if it.export_kind.is_type() {
            return;
        }
        walk::walk_export_specifier(self, it);
    }

    fn visit_export_all_declaration(&mut self, it: &ExportAllDeclaration<'a>) {
        if it.export_kind.is_type() {
            return;
        }
        self.refs
            .reexports
            .push(it.source.value.as_str().to_string());
        if let Some(exported) = &it.exported {
            let name = exported.name();
            self.push_exported_symbol(name.as_str());
        }
        walk::walk_export_all_declaration(self, it);
    }

    fn visit_export_default_declaration(&mut self, it: &ExportDefaultDeclaration<'a>) {
        match &it.declaration {
            ExportDefaultDeclarationKind::FunctionDeclaration(func) => {
                if !func.declare
                    && let Some(id) = &func.id
                {
                    self.push_exported_symbol(id.name.as_str());
                }
            }
            ExportDefaultDeclarationKind::ClassDeclaration(cls) => {
                if !cls.declare
                    && let Some(id) = &cls.id
                {
                    self.push_exported_symbol(id.name.as_str());
                }
            }
            ExportDefaultDeclarationKind::TSInterfaceDeclaration(_) => return,
            other => {
                if let Some(expr) = other.as_expression()
                    && let Expression::Identifier(id) = unwrap_ts_wrappers(expr)
                {
                    self.push_exported_symbol(id.name.as_str());
                }
            }
        }
        walk::walk_export_default_declaration(self, it);
    }

    fn visit_import_expression(&mut self, it: &ImportExpression<'a>) {
        if let Some(spec) = extract_static_string(&it.source) {
            self.refs.runtime_imports.push(spec);
        }
        walk::walk_import_expression(self, it);
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        // CommonJS `require("...")`
        if let Expression::Identifier(id) = unwrap_ts_wrappers(&it.callee)
            && id.name == "require"
            && it.arguments.len() == 1
            && let Some(spec) = it.arguments[0]
                .as_expression()
                .and_then(extract_static_string)
        {
            self.refs.runtime_imports.push(spec);
            walk::walk_call_expression(self, it);
            return;
        }

        // Vitest / Jest helpers: `vi.mock`, `jest.mock`, `vi.doMock`, `jest.doMock`,
        // `vi.importActual`, `jest.requireActual` (including TS generic type arguments
        // and Vitest 2.1+ `vi.mock(import("..."), ...)`).
        if let Some((obj, prop)) = static_member_obj_prop(&it.callee)
            && matches!(obj, "vi" | "jest")
        {
            if matches!(prop, "importActual" | "requireActual") {
                if let Some(spec) = it
                    .arguments
                    .first()
                    .and_then(Argument::as_expression)
                    .and_then(extract_static_string)
                {
                    self.refs.runtime_imports.push(spec.clone());
                    self.refs.actual_imports.push(spec);
                }
                walk::walk_call_expression(self, it);
                return;
            }

            if matches!(prop, "mock" | "doMock")
                && let Some(first_expr) = it.arguments.first().and_then(Argument::as_expression)
            {
                let factory = it.arguments.get(1).and_then(Argument::as_expression);
                if let Some(spec) = extract_static_string(first_expr) {
                    self.record_mock(spec, factory);
                    walk::walk_call_expression(self, it);
                    return;
                }
                if let Expression::ImportExpression(imp) = first_expr.without_parentheses() {
                    if let Some(spec) = extract_static_string(&imp.source) {
                        self.record_mock(spec, factory);
                    }
                    // Walk callee and remaining arguments (e.g. mock factory with
                    // `vi.importActual`), but skip `arguments[0]` so the inner
                    // `ImportExpression` is NOT recorded as a runtime import.
                    self.visit_expression(&it.callee);
                    for arg in it.arguments.iter().skip(1) {
                        self.visit_argument(arg);
                    }
                    return;
                }
            }
        }

        walk::walk_call_expression(self, it);
    }

    fn visit_assignment_expression(&mut self, it: &AssignmentExpression<'a>) {
        if it.operator == AssignmentOperator::Assign
            && let AssignmentTarget::StaticMemberExpression(member) = &it.left
        {
            match unwrap_ts_wrappers(&member.object) {
                Expression::Identifier(obj) if obj.name == "exports" => {
                    self.push_exported_symbol(member.property.name.as_str());
                }
                Expression::Identifier(obj)
                    if obj.name == "module" && member.property.name == "exports" =>
                {
                    match unwrap_ts_wrappers(&it.right) {
                        Expression::ObjectExpression(obj_expr) => {
                            for prop_kind in &obj_expr.properties {
                                if let ObjectPropertyKind::ObjectProperty(prop) = prop_kind
                                    && !prop.computed
                                    && let Some(key_name) = prop.key.static_name()
                                {
                                    self.push_exported_symbol(key_name.as_ref());
                                }
                            }
                        }
                        Expression::Identifier(id) => {
                            self.push_exported_symbol(id.name.as_str());
                        }
                        Expression::FunctionExpression(func) => {
                            if let Some(id) = &func.id {
                                self.push_exported_symbol(id.name.as_str());
                            }
                        }
                        Expression::ClassExpression(cls) => {
                            if let Some(id) = &cls.id {
                                self.push_exported_symbol(id.name.as_str());
                            }
                        }
                        _ => {}
                    }
                }
                Expression::StaticMemberExpression(inner)
                    if matches!(
                        unwrap_ts_wrappers(&inner.object),
                        Expression::Identifier(id) if id.name == "module"
                    ) && inner.property.name == "exports" =>
                {
                    self.push_exported_symbol(member.property.name.as_str());
                }
                _ => {}
            }
        }
        walk::walk_assignment_expression(self, it);
    }

    fn visit_identifier_reference(&mut self, it: &IdentifierReference<'a>) {
        self.code_idents.insert(it.name.as_str().to_string());
    }

    fn visit_binding_identifier(&mut self, it: &BindingIdentifier<'a>) {
        self.code_idents.insert(it.name.as_str().to_string());
    }

    fn visit_jsx_identifier(&mut self, it: &JSXIdentifier<'a>) {
        self.code_idents.insert(it.name.as_str().to_string());
    }

    fn visit_static_member_expression(&mut self, it: &StaticMemberExpression<'a>) {
        self.code_idents
            .insert(it.property.name.as_str().to_string());
        walk::walk_static_member_expression(self, it);
    }
}

pub(super) fn analyze_js_ts_source(path: &str, content: &str) -> JsTsAnalyzedFile {
    let parsed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let allocator = Allocator::default();
        let source_type = js_ts_source_type(path);
        let ret = Parser::new(&allocator, content, source_type).parse();
        if ret.panicked || (ret.program.body.is_empty() && !ret.errors.is_empty()) {
            return JsTsAnalyzedFile::default();
        }
        let mut visitor = JsTsModuleVisitor::default();
        visitor.visit_program(&ret.program);
        visitor.into_analyzed_file()
    }));

    parsed.unwrap_or_default()
}

#[cfg(test)]
pub(super) fn extract_js_ts_module_refs_and_exports(
    path: &str,
    content: &str,
) -> (JsTsModuleRefs, Vec<String>) {
    let analyzed = analyze_js_ts_source(path, content);
    (analyzed.refs, analyzed.exported_symbols)
}

fn resolve_existing_relative_js_ts_file(
    importer_path: &str,
    spec: &str,
    cache: &mut JsTsAnalysisCache,
    read_file: &dyn Fn(&str) -> Option<String>,
) -> Option<String> {
    if !is_relative_js_ts_specifier(spec) {
        return None;
    }
    resolve_relative_js_ts_file_candidates(importer_path, spec)
        .into_iter()
        .find(|candidate| cache.ensure_loaded(candidate, read_file))
}

/// Whether two specifiers written in `importer_path` name the same module:
/// the identical string, or two relative specifiers normalizing to the same
/// extension-less path. A package-like specifier is never equated with a
/// relative one, because it cannot be resolved without the project config.
fn js_ts_same_module_specifier(importer_path: &str, a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    if !(is_relative_js_ts_specifier(a) && is_relative_js_ts_specifier(b)) {
        return false;
    }
    match (
        normalize_relative_js_ts_specifier(importer_path, a),
        normalize_relative_js_ts_specifier(importer_path, b),
    ) {
        (Some(a), Some(b)) => without_js_ts_extension(&a) == without_js_ts_extension(&b),
        _ => false,
    }
}

/// `spec` is replaced wholesale by a mock in this file: mocked without a
/// factory that loads the original and without `importActual`/`requireActual`.
fn is_js_ts_specifier_fully_mocked(importer_path: &str, refs: &JsTsModuleRefs, spec: &str) -> bool {
    refs.mocked_modules
        .iter()
        .any(|mocked| js_ts_same_module_specifier(importer_path, mocked, spec))
        && !refs
            .actual_imports
            .iter()
            .any(|actual| js_ts_same_module_specifier(importer_path, actual, spec))
}

/// The file fully mocks `target_path` through a relative mock specifier that
/// resolves to it. Package-like mock specifiers (`@tauri-apps/api/core`) never
/// mark a local file as mocked.
fn js_ts_mocks_target(
    importer_path: &str,
    refs: &JsTsModuleRefs,
    target_path: &str,
    allow_actual_override: bool,
) -> bool {
    let mocked = refs.mocked_modules.iter().any(|spec| {
        is_relative_js_ts_specifier(spec)
            && js_ts_specifier_matches_target(importer_path, spec, target_path)
    });
    mocked
        && !(allow_actual_override
            && refs
                .actual_imports
                .iter()
                .any(|spec| js_ts_specifier_matches_target(importer_path, spec, target_path)))
}

/// Like [`js_ts_mocks_target`], also counting a relative mock of a 1-hop
/// barrel (`index.*`) that re-exports `target_path`.
fn js_ts_mocks_target_directly_or_via_barrel(
    importer_path: &str,
    refs: &JsTsModuleRefs,
    target_path: &str,
    allow_actual_override: bool,
    cache: &mut JsTsAnalysisCache,
    read_file: &dyn Fn(&str) -> Option<String>,
) -> bool {
    if js_ts_mocks_target(importer_path, refs, target_path, allow_actual_override) {
        return true;
    }
    for mock_spec in &refs.mocked_modules {
        if allow_actual_override && !is_js_ts_specifier_fully_mocked(importer_path, refs, mock_spec)
        {
            continue;
        }
        if let Some(barrel_path) =
            resolve_existing_relative_js_ts_file(importer_path, mock_spec, cache, read_file)
            && is_js_ts_barrel_path(&barrel_path)
            && let Some(barrel) = cache.get(&barrel_path)
            && barrel
                .refs
                .reexports
                .iter()
                .any(|re_spec| js_ts_specifier_matches_target(&barrel_path, re_spec, target_path))
        {
            if allow_actual_override
                && refs.actual_imports.iter().any(|actual_spec| {
                    js_ts_specifier_matches_target(importer_path, actual_spec, target_path)
                })
            {
                continue;
            }
            return true;
        }
    }
    false
}

/// A non-relative specifier that might name `src_path` once project aliases
/// are applied. It cannot be resolved here, so it is never evidence that the
/// test imports some other module.
fn js_ts_unresolved_specifier_could_name(importer_path: &str, spec: &str, src_path: &str) -> bool {
    let spec = spec.split('?').next().unwrap_or(spec);
    if js_ts_specifier_matches_target(importer_path, spec, src_path) {
        return true;
    }
    let Some((src_without_ext, _)) = strip_js_ts_extension(src_path) else {
        return false;
    };
    let src_name = match target_dir_if_index(src_without_ext) {
        Some(dir) => dir.rsplit('/').next().unwrap_or(dir),
        None => src_without_ext
            .rsplit('/')
            .next()
            .unwrap_or(src_without_ext),
    };
    let spec_last = spec
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(spec);
    let spec_last = spec_last.trim_start_matches(['@', '~', '#', '$']);
    !src_name.is_empty() && without_js_ts_extension(spec_last) == src_name
}

/// Decide whether a `Low`-tier JS/TS filename pair (a cross-module stem or
/// path-mirrored match, or keyword overlap) should be vetoed after no direct or
/// barrel import link was found.
///
/// An import specifier that cannot be resolved is not evidence that the import
/// is absent, so the pair is vetoed only on positive evidence:
/// - the test fully mocks `src_path` through a relative specifier, or
/// - the test runtime-imports at least one relative module, every relative
///   import resolves to a module other than `src_path` (and not to a directory
///   that could hold a barrel for it), and no package-like specifier could name
///   `src_path` through an alias.
///
/// A browser E2E spec importing only `@playwright/test`, or a test importing
/// `src_path` through an unresolvable alias, keeps the `Low` pair.
pub(super) fn should_veto_js_ts_low_filename_match(
    src_path: &str,
    test_path: &str,
    test_refs: &JsTsModuleRefs,
) -> bool {
    if js_ts_mocks_target(test_path, test_refs, src_path, true) {
        return true;
    }
    let Some((src_without_ext, _)) = strip_js_ts_extension(src_path) else {
        return false;
    };

    let mut imports_other_local_module = false;
    for spec in test_refs
        .runtime_imports
        .iter()
        .chain(test_refs.reexports.iter())
    {
        if !is_relative_js_ts_specifier(spec) {
            if js_ts_unresolved_specifier_could_name(test_path, spec, src_path) {
                return false;
            }
            continue;
        }
        if js_ts_specifier_matches_target(test_path, spec, src_path) {
            return false;
        }
        let Some(normalized) = normalize_relative_js_ts_specifier(test_path, spec) else {
            // Query/hash suffixes or paths above the repository root.
            return false;
        };
        let normalized = without_js_ts_extension(&normalized);
        let is_possible_barrel = normalized.is_empty()
            || src_without_ext.starts_with(&format!("{normalized}/"))
            || normalized.rsplit('/').next() == Some("index");
        if is_possible_barrel {
            return false;
        }
        imports_other_local_module = true;
    }
    imports_other_local_module
}

struct JsTsImportLink {
    importer: String,
    spec: String,
    usable: bool,
}

struct JsTsRelativeImport {
    usable: bool,
    resolved: Option<String>,
}

struct IndexedJsTsTest {
    position: usize,
    path: String,
    stem: String,
    refs: JsTsModuleRefs,
    links: Vec<JsTsImportLink>,
    relative_imports: Vec<JsTsRelativeImport>,
}

/// Import index over the changed JS/TS tests, built once per coverage run.
///
/// Each test's specifiers (and those of 1-hop barrels it imports) are resolved
/// once and indexed by the target path keys they can match, so pairing a
/// source looks up its own path suffixes instead of scanning every test.
/// `__mocks__/` and `__fixtures__/` files are not indexed.
pub(super) struct JsTsTestIndex {
    cache: JsTsAnalysisCache,
    tests: Vec<IndexedJsTsTest>,
    by_path: HashMap<String, usize>,
    links_by_key: HashMap<String, Vec<(usize, usize)>>,
    tests_by_ident: HashMap<String, Vec<usize>>,
}

impl JsTsTestIndex {
    pub(super) fn build(
        test_files: &[&FileChange],
        test_contents: &HashMap<String, String>,
        read_file: &dyn Fn(&str) -> Option<String>,
    ) -> Self {
        let mut index = Self {
            cache: JsTsAnalysisCache::new(),
            tests: Vec::new(),
            by_path: HashMap::new(),
            links_by_key: HashMap::new(),
            tests_by_ident: HashMap::new(),
        };

        for (position, test) in test_files.iter().enumerate() {
            if !is_js_ts_file(&test.path)
                || is_js_ts_mock_or_fixture_path(&test.path)
                || index.by_path.contains_key(&test.path)
            {
                continue;
            }
            let Some(content) = test_contents.get(&test.path) else {
                continue;
            };
            let analyzed = analyze_js_ts_source(&test.path, content);
            let test_idx = index.tests.len();
            for ident in &analyzed.code_idents {
                index
                    .tests_by_ident
                    .entry(ident.clone())
                    .or_default()
                    .push(test_idx);
            }
            let refs = analyzed.refs;

            let mut links = Vec::new();
            let mut relative_imports = Vec::new();
            for spec in refs.runtime_imports.iter().chain(refs.reexports.iter()) {
                let usable = !is_js_ts_specifier_fully_mocked(&test.path, &refs, spec);
                links.push(JsTsImportLink {
                    importer: test.path.clone(),
                    spec: spec.clone(),
                    usable,
                });
                if !is_relative_js_ts_specifier(spec) {
                    continue;
                }
                let resolved = resolve_existing_relative_js_ts_file(
                    &test.path,
                    spec,
                    &mut index.cache,
                    read_file,
                );
                if let Some(barrel_path) = resolved.as_deref()
                    && is_js_ts_barrel_path(barrel_path)
                    && let Some(barrel) = index.cache.get(barrel_path)
                {
                    for re_spec in &barrel.refs.reexports {
                        links.push(JsTsImportLink {
                            importer: barrel_path.to_string(),
                            spec: re_spec.clone(),
                            usable,
                        });
                    }
                }
                relative_imports.push(JsTsRelativeImport { usable, resolved });
            }

            for (link_idx, link) in links.iter().enumerate() {
                for key in js_ts_specifier_index_keys(&link.importer, &link.spec) {
                    index
                        .links_by_key
                        .entry(key)
                        .or_default()
                        .push((test_idx, link_idx));
                }
            }

            index.by_path.insert(test.path.clone(), test_idx);
            index.tests.push(IndexedJsTsTest {
                position,
                path: test.path.clone(),
                stem: stripped_test_stem(&test.path).to_string(),
                refs,
                links,
                relative_imports,
            });
        }
        index
    }

    /// Analyzed module references of an indexed test (`None` for unreadable
    /// tests and for `__mocks__/`/`__fixtures__/` files).
    pub(super) fn test_refs(&self, test_path: &str) -> Option<&JsTsModuleRefs> {
        self.by_path
            .get(test_path)
            .map(|&idx| &self.tests[idx].refs)
    }

    fn pick<'a>(
        &self,
        matched: Vec<usize>,
        source_path: &str,
        test_files: &[&'a FileChange],
    ) -> Option<&'a FileChange> {
        let src_stem = Path::new(source_path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        let chosen = matched
            .iter()
            .copied()
            .find(|&idx| !src_stem.is_empty() && self.tests[idx].stem == src_stem)
            .or_else(|| matched.first().copied())?;
        test_files.get(self.tests[chosen].position).copied()
    }

    /// Find a changed JS/TS test that runtime-imports `source.path` directly or
    /// through a 1-hop barrel (`index.*`), over a link that is not fully mocked.
    /// Prefers a test whose stem matches `source.path` over incidental importers.
    pub(super) fn find_direct_or_barrel_test<'a>(
        &self,
        source: &FileChange,
        test_files: &[&'a FileChange],
    ) -> Option<&'a FileChange> {
        let mut matched: Vec<usize> = Vec::new();
        for key in js_ts_target_index_keys(&source.path) {
            let Some(entries) = self.links_by_key.get(key) else {
                continue;
            };
            for &(test_idx, link_idx) in entries {
                let link = &self.tests[test_idx].links[link_idx];
                if link.usable
                    && js_ts_specifier_matches_target(&link.importer, &link.spec, &source.path)
                {
                    matched.push(test_idx);
                }
            }
        }
        matched.sort_unstable();
        matched.dedup();
        matched.retain(|&idx| {
            let test = &self.tests[idx];
            !js_ts_mocks_target(&test.path, &test.refs, &source.path, true)
        });
        self.pick(matched, &source.path, test_files)
    }

    /// Strict, zero-fan-out 1-hop indirect JS/TS link (`CoverageMatchTier::Low`):
    /// matches ONLY when ALL of the following hold:
    /// (a) `test` relatively runtime-imports `intermediate` (resolved, not mocked),
    /// (b) `intermediate` runtime-imports `source` (path-resolved, not mocked),
    /// (c) neither `test` nor `intermediate` mocks `source` (directly or via barrel),
    /// (d) `test` references at least one non-generic exported runtime identifier
    ///     from `source` in runtime AST positions (identifier len >= 4).
    pub(super) fn find_indirect_test<'a>(
        &mut self,
        source: &FileChange,
        test_files: &[&'a FileChange],
        read_file: &dyn Fn(&str) -> Option<String>,
    ) -> Option<&'a FileChange> {
        if self.tests.is_empty() || !self.cache.ensure_loaded(&source.path, read_file) {
            return None;
        }
        let exported_symbols = self
            .cache
            .get(&source.path)
            .map(|a| a.exported_symbols.clone())
            .unwrap_or_default();

        // (d) only tests referencing an exported symbol are candidates.
        let mut candidates: Vec<usize> = exported_symbols
            .iter()
            .filter_map(|sym| self.tests_by_ident.get(sym))
            .flatten()
            .copied()
            .collect();
        candidates.sort_unstable();
        candidates.dedup();

        let mut matched = Vec::new();
        for test_idx in candidates {
            let test = &self.tests[test_idx];
            let test_path = test.path.clone();
            let test_refs = test.refs.clone();
            let intermediates: Vec<String> = test
                .relative_imports
                .iter()
                .filter(|import| import.usable)
                .filter_map(|import| import.resolved.clone())
                .filter(|resolved| *resolved != source.path)
                .collect();

            // (c) test must NOT mock `source` (directly or via barrel)
            if js_ts_mocks_target_directly_or_via_barrel(
                &test_path,
                &test_refs,
                &source.path,
                false,
                &mut self.cache,
                read_file,
            ) {
                continue;
            }

            // (a) & (b) test -> intermediate -> source (strictly 1 hop, neither link mocked)
            let links_via_intermediate = intermediates.iter().any(|intermediate_path| {
                if js_ts_mocks_target_directly_or_via_barrel(
                    &test_path,
                    &test_refs,
                    intermediate_path,
                    true,
                    &mut self.cache,
                    read_file,
                ) {
                    return false;
                }
                let Some(intermediate_refs) =
                    self.cache.get(intermediate_path).map(|a| a.refs.clone())
                else {
                    return false;
                };
                if js_ts_mocks_target_directly_or_via_barrel(
                    intermediate_path,
                    &intermediate_refs,
                    &source.path,
                    false,
                    &mut self.cache,
                    read_file,
                ) {
                    return false;
                }
                intermediate_refs.runtime_imports.iter().any(|int_spec| {
                    js_ts_specifier_matches_target(intermediate_path, int_spec, &source.path)
                        && !is_js_ts_specifier_fully_mocked(
                            intermediate_path,
                            &intermediate_refs,
                            int_spec,
                        )
                })
            });

            if links_via_intermediate {
                matched.push(test_idx);
            }
        }
        self.pick(matched, &source.path, test_files)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn js_ts_ast_handles_jsx_apostrophes_and_odd_backticks_cleanly() {
        let content = r#"
import { formatCalendarTime } from "../time";

export function NoticeView() {
  return (
    <section>
      <p>Don't panic about `odd` or single ` backtick in JSX text</p>
      <span>{formatCalendarTime("2026-01-01")}</span>
    </section>
  );
}
"#;
        let analyzed = analyze_js_ts_source("apps/desktop/src/NoticeView.tsx", content);
        assert_eq!(analyzed.refs.runtime_imports, vec!["../time"]);
        assert!(analyzed.code_idents.contains("formatCalendarTime"));
        assert!(
            analyzed
                .exported_symbols
                .contains(&"NoticeView".to_string())
        );
    }

    #[test]
    fn js_ts_ast_handles_regex_after_parens_default_and_division_without_corruption() {
        let content = r#"
import { computeFactor } from "../math";

export function evaluate(cond: boolean, s: string, x: number, y: number) {
  if (cond) /`/.test(s);
  const ratio = x++ / computeFactor() + y / 2;
  return ratio;
}

export default /`/.source;
"#;
        let analyzed = analyze_js_ts_source("apps/desktop/src/eval.ts", content);
        assert_eq!(analyzed.refs.runtime_imports, vec!["../math"]);
        assert!(analyzed.code_idents.contains("computeFactor"));
        assert!(analyzed.exported_symbols.contains(&"evaluate".to_string()));
    }

    #[test]
    fn js_ts_ast_handles_import_actual_with_complex_generic_type_arguments() {
        let content = r#"
import { vi } from "vitest";

const actual = await vi.importActual<{ fn: () => void; a: string }>("../time");
const jestActual = jest.requireActual<{ fn: () => void; a: string }>("../legacy");
export { actual, jestActual };
"#;
        let (refs, _) = extract_js_ts_module_refs_and_exports("sample.test.ts", content);
        assert_eq!(refs.runtime_imports, vec!["vitest", "../time", "../legacy"]);
        assert_eq!(refs.actual_imports, vec!["../time", "../legacy"]);
    }

    #[test]
    fn js_ts_ast_ignores_ts_import_type_indexed_and_bare() {
        let content = r#"
type X = import("./time")["CalendarWindow"];
type Mod = import("./time");
export type Combined = X | Mod;
"#;
        let (refs, exports) = extract_js_ts_module_refs_and_exports("types.ts", content);
        assert!(
            refs.runtime_imports.is_empty(),
            "TSImportType must not produce runtime imports: {:?}",
            refs.runtime_imports
        );
        assert!(exports.is_empty());
    }

    #[test]
    fn js_ts_ast_records_vitest_import_expression_mock_only_as_mocked() {
        let content = r#"
import { vi } from "vitest";
vi.mock(import("../time"), () => ({ formatCalendarTime: () => "mocked" }));
vi.doMock(import("../other"), () => ({ otherFn: () => 1 }));
"#;
        let (refs, _) = extract_js_ts_module_refs_and_exports("calendar.test.ts", content);
        assert_eq!(refs.runtime_imports, vec!["vitest"]);
        assert_eq!(refs.mocked_modules, vec!["../time", "../other"]);
    }

    #[test]
    fn js_ts_directory_imports_match_index_files_directly() {
        assert!(js_ts_specifier_matches_target(
            "apps/desktop/src/scheduler/__tests__/index.test.ts",
            "..",
            "apps/desktop/src/scheduler/index.ts",
        ));
        assert!(js_ts_specifier_matches_target(
            "apps/desktop/src/scheduler/index.test.ts",
            ".",
            "apps/desktop/src/scheduler/index.ts",
        ));
        assert!(js_ts_specifier_matches_target(
            "index.test.ts",
            ".",
            "index.ts",
        ));
        assert!(js_ts_specifier_matches_target(
            "apps/desktop/src/calendar-ui/consumer.test.tsx",
            "../scheduler",
            "apps/desktop/src/scheduler/index.ts",
        ));
        assert!(js_ts_specifier_matches_target(
            "apps/desktop/src/calendar-ui/consumer.test.tsx",
            "@/scheduler",
            "apps/desktop/src/scheduler/index.ts",
        ));
        // Explicit file extension must NOT match directory index.ts
        assert!(!js_ts_specifier_matches_target(
            "apps/desktop/src/calendar-ui/consumer.test.tsx",
            "../scheduler.ts",
            "apps/desktop/src/scheduler/index.ts",
        ));
        // Root "." must NOT match non-index files
        assert!(!js_ts_specifier_matches_target(
            "foo.test.ts",
            ".",
            "foo.ts",
        ));
    }

    #[test]
    fn js_ts_scoped_package_alias_requires_matching_package_component_at_any_depth() {
        assert!(!js_ts_specifier_matches_target(
            "packages/billing/src/__tests__/itemsModel.test.ts",
            "@repo/billing/logic/itemsModel",
            "packages/calendar/src/logic/itemsModel.ts",
        ));
        assert!(js_ts_specifier_matches_target(
            "packages/web/src/__tests__/itemsModel.test.ts",
            "@repo/calendar/logic/itemsModel",
            "packages/calendar/src/logic/itemsModel.ts",
        ));
        assert!(!js_ts_specifier_matches_target(
            "packages/billing/src/__tests__/index.test.ts",
            "@repo/billing/scheduler",
            "packages/calendar/src/scheduler/index.ts",
        ));
        assert!(js_ts_specifier_matches_target(
            "packages/web/src/__tests__/index.test.ts",
            "@repo/calendar/scheduler",
            "packages/calendar/src/scheduler/index.ts",
        ));
    }

    #[test]
    fn js_ts_ast_extracts_semicolon_free_default_const_enum_and_cjs_without_arg_leakage() {
        let esm = "export default submitConsent\nexport const x = 1\nexport const enum Mode { Fast, Slow }\n";
        let (_, esm_exports) = extract_js_ts_module_refs_and_exports("consent.ts", esm);
        assert!(
            esm_exports.contains(&"submitConsent".to_string()),
            "semicolon-free default identifier must be exported: {esm_exports:?}"
        );
        assert!(
            esm_exports.contains(&"Mode".to_string()),
            "export const enum must be exported: {esm_exports:?}"
        );

        let cjs = "module.exports = { fn: call(a, b), buildTask: call(firstArg, leakedArg) };\n";
        let (_, cjs_exports) = extract_js_ts_module_refs_and_exports("legacy.js", cjs);
        assert_eq!(cjs_exports, vec!["buildTask"]);
        assert!(
            !cjs_exports.contains(&"b".to_string())
                && !cjs_exports.contains(&"leakedArg".to_string()),
            "call arguments inside module.exports must never leak as exported symbols: {cjs_exports:?}"
        );
    }

    #[test]
    fn js_ts_low_filename_veto_requires_positive_evidence_of_another_module() {
        let src = "apps/desktop/src/event_calendar/time.ts";

        // E2E Playwright spec with zero local imports -> preserved
        let e2e_refs = JsTsModuleRefs {
            runtime_imports: vec!["@playwright/test".to_string()],
            ..Default::default()
        };
        assert!(!should_veto_js_ts_low_filename_match(
            src,
            "e2e/event_calendar_time.spec.ts",
            &e2e_refs
        ));

        // Conflicting same-stem local import -> vetoed
        let conflicting_refs = JsTsModuleRefs {
            runtime_imports: vec!["../other-module/time".to_string()],
            ..Default::default()
        };
        assert!(should_veto_js_ts_low_filename_match(
            src,
            "tests/event_calendar_time.test.ts",
            &conflicting_refs
        ));

        // A `__tests__/` location alone is not import evidence -> preserved
        assert!(!should_veto_js_ts_low_filename_match(
            src,
            "apps/desktop/src/other-module/__tests__/event_calendar_time.test.ts",
            &e2e_refs
        ));

        // Same app `src/` tree importing a different local module -> vetoed
        let other_local_refs = JsTsModuleRefs {
            runtime_imports: vec!["./unrelatedHelper".to_string()],
            ..Default::default()
        };
        assert!(should_veto_js_ts_low_filename_match(
            src,
            "apps/desktop/src/other-module/event_calendar_time.test.ts",
            &other_local_refs
        ));

        // An unresolvable alias that could name `src` blocks the veto even next
        // to a relative import of another module.
        let alias_refs = JsTsModuleRefs {
            runtime_imports: vec![
                "./unrelatedHelper".to_string(),
                "@calendar/time".to_string(),
            ],
            ..Default::default()
        };
        assert!(!should_veto_js_ts_low_filename_match(
            src,
            "apps/desktop/src/other-module/event_calendar_time.test.ts",
            &alias_refs
        ));

        // A directory import that could be a barrel for `src` blocks the veto.
        let dir_refs = JsTsModuleRefs {
            runtime_imports: vec!["../event_calendar".to_string()],
            ..Default::default()
        };
        assert!(!should_veto_js_ts_low_filename_match(
            src,
            "apps/desktop/src/other-module/event_calendar_time.test.ts",
            &dir_refs
        ));

        // A relative full mock of `src` is positive evidence -> vetoed; a
        // package mock with the same tail is not.
        let relative_mock_refs = JsTsModuleRefs {
            mocked_modules: vec!["../event_calendar/time".to_string()],
            ..Default::default()
        };
        assert!(should_veto_js_ts_low_filename_match(
            src,
            "apps/desktop/src/other-module/event_calendar_time.test.ts",
            &relative_mock_refs
        ));
        let package_mock_refs = JsTsModuleRefs {
            mocked_modules: vec!["@tauri-apps/api/time".to_string()],
            ..Default::default()
        };
        assert!(!should_veto_js_ts_low_filename_match(
            src,
            "apps/desktop/src/other-module/event_calendar_time.test.ts",
            &package_mock_refs
        ));
    }

    #[test]
    fn js_ts_ast_malformed_syntax_returns_empty_without_panicking() {
        let broken = "import { from {{{ => export default ((( ???";
        let analyzed = analyze_js_ts_source("broken.tsx", broken);
        assert!(analyzed.refs.runtime_imports.is_empty());
        assert!(analyzed.refs.reexports.is_empty());
        assert!(analyzed.refs.mocked_modules.is_empty());
        assert!(analyzed.exported_symbols.is_empty());
    }
}
