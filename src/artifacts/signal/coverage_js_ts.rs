//! JS/TS/JSX module import, re-export, mock, and exported-symbol analysis for
//! coverage pairing.
//!
//! Uses `oxc_parser` + `oxc_ast_visit` instead of a hand-rolled lexer so JSX
//! text, regex literals, division operators, TS type arguments, `TSImportType`,
//! and Vitest 2.1+ `vi.mock(import(...))` are handled with full syntactic fidelity.

use super::coverage::stripped_test_stem;
use crate::git::FileChange;
use crate::regression::tests::is_test_file;
use oxc_allocator::Allocator;
use oxc_ast::ast::{
    Argument, ArrowFunctionExpression, AssignmentExpression, AssignmentOperator, AssignmentTarget,
    BindingIdentifier, BindingPattern, BlockStatement, CallExpression, CatchClause, ChainElement,
    Declaration, ExportAllDeclaration, ExportDefaultDeclaration, ExportDefaultDeclarationKind,
    ExportNamedDeclaration, ExportSpecifier, Expression, ForInStatement, ForOfStatement,
    ForStatement, ForStatementInit, ForStatementLeft, FormalParameters, Function, FunctionBody,
    IdentifierReference, ImportDeclaration, ImportDeclarationSpecifier, ImportExpression,
    ImportSpecifier, JSXIdentifier, ObjectPropertyKind, Statement, StaticMemberExpression,
    SwitchStatement, TSImportEqualsDeclaration, TSImportType, TSInterfaceDeclaration,
    TSModuleDeclarationName, TSModuleReference, TSType, TSTypeAliasDeclaration, TSTypeAnnotation,
    TSTypeParameterDeclaration, TSTypeParameterInstantiation, VariableDeclaration,
    VariableDeclarationKind,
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

/// Extension-less subpaths an aliased specifier can name, matched as a
/// component suffix of the source path. Without reading `tsconfig.json`
/// `paths`, `@utils/time` may map `@utils/*` to `utils/*` or to any
/// directory, so both `utils/time` and `time` are candidates. A
/// `baseUrl`-style `components/Button` is a candidate as written; a bare
/// single segment (`react`, `time`) is a package name, never a path.
fn js_ts_alias_subpaths(spec: &str) -> Vec<&str> {
    let mut out = Vec::new();
    if spec.is_empty()
        || spec.contains('?')
        || is_relative_js_ts_specifier(spec)
        || spec.split('/').any(|seg| seg == ".." || seg == ".")
    {
        return out;
    }
    for root_prefix in ["@/", "~/", "#/", "$/"] {
        if let Some(rest) = spec.strip_prefix(root_prefix) {
            out.push(rest);
            return finish_js_ts_alias_subpaths(out);
        }
    }
    if spec.contains('#') && !spec.starts_with('#') {
        return out;
    }
    let (first, rest) = match spec.split_once('/') {
        Some((first, rest)) => (first, Some(rest)),
        None => (spec, None),
    };
    if first.starts_with(['@', '~', '#', '$']) {
        if first.len() > 1 {
            out.push(&spec[1..]);
        }
        if let Some(rest) = rest {
            out.push(rest);
        }
    } else if rest.is_some() {
        out.push(spec);
    }
    finish_js_ts_alias_subpaths(out)
}

fn finish_js_ts_alias_subpaths(subpaths: Vec<&str>) -> Vec<&str> {
    subpaths
        .into_iter()
        .map(|subpath| subpath.trim_matches('/'))
        .filter(|subpath| !subpath.is_empty() && !subpath.split('/').any(str::is_empty))
        .collect()
}

/// Split a package-shaped specifier into its package name and subpath:
/// `@scope/pkg/a/b` -> (`@scope/pkg`, `a/b`), `lodash/debounce` ->
/// (`lodash`, `debounce`), `react` -> (`react`, ``).
fn js_ts_package_specifier(spec: &str) -> Option<(&str, &str)> {
    if spec.is_empty()
        || spec.contains('?')
        || spec.contains(':')
        || is_relative_js_ts_specifier(spec)
        || spec.starts_with(['#', '$', '~', '/'])
        || spec.starts_with("@/")
    {
        return None;
    }
    let name_end = if spec.starts_with('@') {
        let first_slash = spec.find('/')?;
        if first_slash == 1 {
            return None;
        }
        match spec[first_slash + 1..].find('/') {
            Some(offset) => first_slash + 1 + offset,
            None => spec.len(),
        }
    } else {
        spec.find('/').unwrap_or(spec.len())
    };
    let name = &spec[..name_end];
    if name.ends_with('/') {
        return None;
    }
    let subpath = spec[name_end..].trim_matches('/');
    Some((name, subpath))
}

/// The alias subpaths of `spec` (extension-less) that end `target_path`
/// (or its directory for an `index.*` file), honouring NodeNext extension
/// mapping for an explicit extension. Purely syntactic: package scoping and
/// disproofs are applied by [`JsTsTestIndex`].
fn js_ts_alias_matches<'s>(spec: &'s str, target_path: &str) -> Vec<&'s str> {
    let Some((target_without_ext, target_ext)) = strip_js_ts_extension(target_path) else {
        return Vec::new();
    };
    let target_dir = target_dir_if_index(target_without_ext).filter(|dir| !dir.is_empty());
    js_ts_alias_subpaths(spec)
        .into_iter()
        .filter_map(|raw_subpath| {
            let (subpath, had_explicit_ext) = match strip_js_ts_extension(raw_subpath) {
                Some((stem, spec_ext)) => {
                    if !js_ts_extensions_match_nodenext(spec_ext, target_ext) {
                        return None;
                    }
                    (stem, true)
                }
                None => (raw_subpath, false),
            };
            let ends_path = |path: &str| {
                path == subpath
                    || path
                        .strip_suffix(subpath)
                        .is_some_and(|prefix| prefix.ends_with('/'))
            };
            (!subpath.is_empty()
                && (ends_path(target_without_ext)
                    || (!had_explicit_ext && target_dir.is_some_and(ends_path))))
            .then_some(subpath)
        })
        .collect()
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
        !js_ts_alias_matches(spec, target_path).is_empty()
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
    js_ts_alias_subpaths(spec)
        .into_iter()
        .map(|subpath| without_js_ts_extension(subpath).to_string())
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

fn params_bind(params: &FormalParameters<'_>, name: &str) -> bool {
    let mut bound = false;
    let mut check = |ident: &str| bound |= ident == name;
    for param in &params.items {
        collect_binding_pattern_idents(&param.pattern, &mut check);
    }
    if let Some(rest) = &params.rest {
        collect_binding_pattern_idents(&rest.rest.argument, &mut check);
    }
    bound
}

/// `statements` bind `name` in their own scope: a `let`/`const`/`using`
/// declaration, a function declaration, or a class declaration.
fn statements_bind(statements: &[Statement<'_>], name: &str) -> bool {
    statements.iter().any(|statement| match statement {
        Statement::VariableDeclaration(decl) => lexical_declaration_binds(decl, name),
        Statement::FunctionDeclaration(func) => {
            func.id.as_ref().is_some_and(|id| id.name.as_str() == name)
        }
        Statement::ClassDeclaration(cls) => {
            cls.id.as_ref().is_some_and(|id| id.name.as_str() == name)
        }
        _ => false,
    })
}

fn lexical_declaration_binds(decl: &VariableDeclaration<'_>, name: &str) -> bool {
    let mut bound = false;
    if decl.kind != VariableDeclarationKind::Var {
        for declarator in &decl.declarations {
            collect_binding_pattern_idents(&declarator.id, &mut |ident| bound |= ident == name);
        }
    }
    bound
}

/// Finds a call of `name` (`importOriginal()`, `orig<T>()`), or `name` passed
/// as a call argument (`load(importOriginal)`), that refers to the factory
/// parameter: scopes that rebind `name` (nested function parameters, block
/// `let`/`const`/function/class declarations, loop heads, catch parameters,
/// `switch` cases) are skipped.
struct ParameterCall<'n> {
    name: &'n str,
    found: bool,
}

impl<'a> Visit<'a> for ParameterCall<'_> {
    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        let names_parameter = |expr: &Expression<'a>| matches!(unwrap_ts_wrappers(expr), Expression::Identifier(id) if id.name.as_str() == self.name);
        // Calling the parameter, or handing it to a helper that may call it;
        // `expect(param)` only inspects it.
        let is_expect = matches!(unwrap_ts_wrappers(&it.callee), Expression::Identifier(id) if id.name == "expect");
        if names_parameter(&it.callee)
            || (!is_expect
                && it
                    .arguments
                    .iter()
                    .filter_map(Argument::as_expression)
                    .any(names_parameter))
        {
            self.found = true;
            return;
        }
        walk::walk_call_expression(self, it);
    }

    fn visit_arrow_function_expression(&mut self, it: &ArrowFunctionExpression<'a>) {
        if !params_bind(&it.params, self.name) && !statements_bind(&it.body.statements, self.name) {
            self.visit_function_body(&it.body);
        }
    }

    fn visit_expression(&mut self, it: &Expression<'a>) {
        if let Expression::FunctionExpression(func) = it {
            self.visit_nested_function(func);
            return;
        }
        walk::walk_expression(self, it);
    }

    fn visit_statement(&mut self, it: &Statement<'a>) {
        if let Statement::FunctionDeclaration(func) = it {
            self.visit_nested_function(func);
            return;
        }
        walk::walk_statement(self, it);
    }

    fn visit_block_statement(&mut self, it: &BlockStatement<'a>) {
        if !statements_bind(&it.body, self.name) {
            walk::walk_block_statement(self, it);
        }
    }

    fn visit_switch_statement(&mut self, it: &SwitchStatement<'a>) {
        self.visit_expression(&it.discriminant);
        if it
            .cases
            .iter()
            .any(|case| statements_bind(&case.consequent, self.name))
        {
            return;
        }
        for case in &it.cases {
            self.visit_switch_case(case);
        }
    }

    fn visit_for_statement(&mut self, it: &ForStatement<'a>) {
        if let Some(ForStatementInit::VariableDeclaration(decl)) = &it.init
            && lexical_declaration_binds(decl, self.name)
        {
            return;
        }
        walk::walk_for_statement(self, it);
    }

    fn visit_for_of_statement(&mut self, it: &ForOfStatement<'a>) {
        if let ForStatementLeft::VariableDeclaration(decl) = &it.left
            && lexical_declaration_binds(decl, self.name)
        {
            self.visit_expression(&it.right);
            return;
        }
        walk::walk_for_of_statement(self, it);
    }

    fn visit_for_in_statement(&mut self, it: &ForInStatement<'a>) {
        if let ForStatementLeft::VariableDeclaration(decl) = &it.left
            && lexical_declaration_binds(decl, self.name)
        {
            self.visit_expression(&it.right);
            return;
        }
        walk::walk_for_in_statement(self, it);
    }

    fn visit_catch_clause(&mut self, it: &CatchClause<'a>) {
        let mut bound = false;
        if let Some(param) = &it.param {
            collect_binding_pattern_idents(&param.pattern, &mut |ident| {
                bound |= ident == self.name
            });
        }
        if !bound {
            walk::walk_catch_clause(self, it);
        }
    }
}

impl ParameterCall<'_> {
    fn visit_nested_function(&mut self, func: &Function<'_>) {
        if params_bind(&func.params, self.name) {
            return;
        }
        if let Some(body) = &func.body
            && !statements_bind(&body.statements, self.name)
        {
            self.visit_function_body(body);
        }
    }
}

fn body_calls(body: &FunctionBody<'_>, name: &str) -> bool {
    if statements_bind(&body.statements, name) {
        return false;
    }
    let mut finder = ParameterCall { name, found: false };
    finder.visit_function_body(body);
    finder.found
}

/// A `vi.mock` second argument that keeps the original module: a factory that
/// calls its first (`importOriginal`) parameter, or Vitest's `{ spy: true }`
/// options, which spy on the original implementation.
fn mock_factory_loads_original(factory: &Expression<'_>) -> bool {
    match unwrap_ts_wrappers(factory) {
        Expression::ArrowFunctionExpression(arrow) => {
            first_param_name(&arrow.params).is_some_and(|name| body_calls(&arrow.body, name))
        }
        Expression::FunctionExpression(func) => func.body.as_ref().is_some_and(|body| {
            first_param_name(&func.params).is_some_and(|name| body_calls(body, name))
        }),
        Expression::ObjectExpression(options) => options.properties.iter().any(|prop| {
            matches!(
                prop,
                ObjectPropertyKind::ObjectProperty(prop)
                    if !prop.computed
                        && prop.key.is_specific_static_name("spy")
                        && matches!(
                            unwrap_ts_wrappers(&prop.value),
                            Expression::BooleanLiteral(value) if value.value
                        )
            )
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

    /// A mock whose factory calls its first parameter (`importOriginal` in
    /// Vitest, under any name) or whose options are `{ spy: true }` keeps the
    /// original module: a partial mock. Any other factory, or none, replaces it.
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

/// Two module paths (normalized, each with or without an explicit extension)
/// can name the same module: equal extension-less paths, and explicit
/// extensions that NodeNext maps onto each other (`.mjs`/`.mts` never equal
/// `.cjs`/`.cts`). The one comparison every extension-stripping check uses.
fn js_ts_module_paths_compatible(a: &str, b: &str) -> bool {
    match (strip_js_ts_extension(a), strip_js_ts_extension(b)) {
        (Some((a_stem, a_ext)), Some((b_stem, b_ext))) => {
            a_stem == b_stem
                && (js_ts_extensions_match_nodenext(a_ext, b_ext)
                    || js_ts_extensions_match_nodenext(b_ext, a_ext))
        }
        (Some((a_stem, _)), None) => a_stem == b,
        (None, Some((b_stem, _))) => a == b_stem,
        (None, None) => a == b,
    }
}

/// A relative specifier reaches `target_path`: the module it resolves to at
/// the reviewed revision (a file before a directory index) is the target, or,
/// when nothing resolves, it names the target syntactically.
fn js_ts_relative_spec_reaches(
    importer_path: &str,
    spec: &str,
    target_path: &str,
    cache: &mut JsTsAnalysisCache,
    read_file: &dyn Fn(&str) -> Option<String>,
) -> bool {
    if !is_relative_js_ts_specifier(spec) {
        return false;
    }
    match resolve_existing_relative_js_ts_file(importer_path, spec, cache, read_file) {
        Some(resolved) => resolved == target_path,
        None => js_ts_specifier_matches_target(importer_path, spec, target_path),
    }
}

/// Whether two specifiers written in `importer_path` name the same module:
/// the identical string, two relative specifiers resolving to the same file,
/// or, when they do not resolve, normalizing to compatible module paths. A
/// package-like specifier is never equated with a relative one, because it
/// cannot be resolved without the project config.
fn js_ts_same_module_specifier(
    importer_path: &str,
    a: &str,
    b: &str,
    cache: &mut JsTsAnalysisCache,
    read_file: &dyn Fn(&str) -> Option<String>,
) -> bool {
    if a == b {
        return true;
    }
    if !(is_relative_js_ts_specifier(a) && is_relative_js_ts_specifier(b)) {
        return false;
    }
    if let (Some(a), Some(b)) = (
        resolve_existing_relative_js_ts_file(importer_path, a, cache, read_file),
        resolve_existing_relative_js_ts_file(importer_path, b, cache, read_file),
    ) {
        return a == b;
    }
    match (
        normalize_relative_js_ts_specifier(importer_path, a),
        normalize_relative_js_ts_specifier(importer_path, b),
    ) {
        (Some(a), Some(b)) => js_ts_module_paths_compatible(&a, &b),
        _ => false,
    }
}

/// `spec` is replaced wholesale by a mock in this file: mocked without a
/// factory that loads the original and without `importActual`/`requireActual`.
fn is_js_ts_specifier_fully_mocked(
    importer_path: &str,
    refs: &JsTsModuleRefs,
    spec: &str,
    cache: &mut JsTsAnalysisCache,
    read_file: &dyn Fn(&str) -> Option<String>,
) -> bool {
    refs.mocked_modules
        .iter()
        .any(|mocked| js_ts_same_module_specifier(importer_path, mocked, spec, cache, read_file))
        && !refs.actual_imports.iter().any(|actual| {
            js_ts_same_module_specifier(importer_path, actual, spec, cache, read_file)
        })
}

/// Comparable module name of a JS/TS file: its stem, or the directory name
/// for an `index.*` file.
fn js_ts_module_name(path: &str) -> &str {
    let without_ext = without_js_ts_extension(path);
    match target_dir_if_index(without_ext) {
        Some(dir) => dir.rsplit('/').next().unwrap_or(dir),
        None => without_ext.rsplit('/').next().unwrap_or(without_ext),
    }
}

/// The module a non-relative specifier names by its last meaningful segment
/// (`@acme/ui/button` -> `button`, `#lib/time` -> `time`, `@repo/calendar` ->
/// `calendar`, `firebase/app/index` -> `app`).
fn js_ts_specifier_tail_name(spec: &str) -> Option<&str> {
    let spec = spec.split('?').next().unwrap_or(spec).trim_end_matches('/');
    let mut segments = spec.rsplit('/').map(without_js_ts_extension);
    let mut last = segments.next()?;
    if last == "index" {
        last = segments.next()?;
    }
    let last = last.trim_start_matches(['@', '~', '#', '$']);
    (!last.is_empty()).then_some(last)
}

fn js_ts_parent_dir(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

fn js_ts_join(dir: &str, path: &str) -> String {
    if dir.is_empty() {
        path.to_string()
    } else {
        format!("{dir}/{path}")
    }
}

fn js_ts_relative_to<'p>(dir: &str, path: &'p str) -> Option<&'p str> {
    if dir.is_empty() {
        Some(path)
    } else {
        path.strip_prefix(dir)?.strip_prefix('/')
    }
}

/// Node.js built-in modules: always external, with or without `node:`
/// (`node:test`, `node:sqlite` and `node:sea` exist only with the prefix).
const NODE_BUILTIN_MODULES: &[&str] = &[
    "assert",
    "async_hooks",
    "buffer",
    "child_process",
    "cluster",
    "console",
    "constants",
    "crypto",
    "dgram",
    "diagnostics_channel",
    "dns",
    "domain",
    "events",
    "fs",
    "http",
    "http2",
    "https",
    "inspector",
    "module",
    "net",
    "os",
    "path",
    "perf_hooks",
    "process",
    "punycode",
    "querystring",
    "readline",
    "repl",
    "stream",
    "string_decoder",
    "sys",
    "timers",
    "tls",
    "trace_events",
    "tty",
    "url",
    "util",
    "v8",
    "vm",
    "wasi",
    "worker_threads",
    "zlib",
];

fn is_node_builtin_specifier(spec: &str) -> bool {
    if spec.starts_with("node:") {
        return true;
    }
    let first = spec.split('/').next().unwrap_or(spec);
    NODE_BUILTIN_MODULES.contains(&first)
}

/// A browser end-to-end spec: it imports Playwright or Cypress, or its path
/// marks it as one (`*.cy.*`, a `cypress/` or `playwright/` directory).
fn is_js_ts_browser_e2e_spec(test_path: &str, refs: &JsTsModuleRefs) -> bool {
    let imports_runner = refs.runtime_imports.iter().any(|spec| {
        spec == "@playwright/test"
            || spec.starts_with("@playwright/test/")
            || spec == "cypress"
            || spec.starts_with("cypress/")
    });
    let file_name = test_path.rsplit('/').next().unwrap_or(test_path);
    imports_runner
        || file_name.contains(".cy.")
        || test_path
            .split('/')
            .any(|seg| seg == "cypress" || seg == "playwright")
}

/// A `package.json` read at the reviewed revision. Only a parseable file with
/// a non-empty string `name` is a package boundary; a nameless or malformed
/// one still contributes the dependencies it declares.
struct JsTsPackage {
    name: Option<String>,
    /// The manifest's `version`, if it is a string.
    version: Option<String>,
    /// Declared dependencies that are not local (`workspace:`, `file:`,
    /// `link:` or `portal:` versions point into the repository), with the
    /// declared version range.
    dependencies: HashMap<String, String>,
    /// Entry modules relative to the package directory: the extension-less
    /// `index` and `src/index` defaults, then `main`, `module` and `source`
    /// as written, explicit extension included.
    entries: Vec<String>,
    /// npm/Yarn `workspaces` declaration (array or `{ "packages": [...] }`).
    workspaces: JsTsWorkspaces,
}

/// A manifest's `workspaces` field as far as it can be read.
#[derive(Debug, Clone, PartialEq, Eq)]
enum JsTsWorkspaces {
    /// No `workspaces` field: not a workspace root.
    Absent,
    /// Every glob, read in full.
    Globs(Vec<String>),
    /// Declared, but not every entry could be read (a non-string entry, an
    /// unexpected shape, or a glob beyond [`MAX_WORKSPACE_GLOBS`] or
    /// [`MAX_WORKSPACE_GLOB_LEN`]): a dropped `!exclusion` could hide that a
    /// package is not a member, so membership under this root is unknown.
    Unknown,
}

fn parse_js_ts_package(raw: &str) -> JsTsPackage {
    let value: serde_json::Value = serde_json::from_str(raw).unwrap_or(serde_json::Value::Null);
    if !value.is_object() {
        return JsTsPackage {
            name: None,
            version: None,
            dependencies: HashMap::new(),
            entries: Vec::new(),
            workspaces: JsTsWorkspaces::Absent,
        };
    }
    let name = value
        .get("name")
        .and_then(serde_json::Value::as_str)
        .filter(|name| !name.is_empty())
        .map(str::to_string);
    let version = value
        .get("version")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string);
    let mut dependencies = HashMap::new();
    for key in [
        "dependencies",
        "devDependencies",
        "peerDependencies",
        "optionalDependencies",
    ] {
        if let Some(deps) = value.get(key).and_then(serde_json::Value::as_object) {
            // `workspace:`, `file:`, `link:` and `portal:` point into the
            // repository: such a dependency is local, not proven external.
            for (dep_name, range) in deps {
                let range = range.as_str().unwrap_or("");
                if ["workspace:", "file:", "link:", "portal:"]
                    .iter()
                    .any(|protocol| range.starts_with(protocol))
                {
                    continue;
                }
                dependencies
                    .entry(dep_name.clone())
                    .or_insert_with(|| range.to_string());
            }
        }
    }
    let mut entries = vec!["index".to_string(), "src/index".to_string()];
    for key in ["main", "module", "source"] {
        if let Some(entry) = value.get(key).and_then(serde_json::Value::as_str) {
            let entry = entry.trim_start_matches("./").trim_end_matches('/');
            if !entry.is_empty() && !entry.split('/').any(|seg| seg == "..") {
                entries.push(entry.to_string());
            }
        }
    }
    let workspaces = match value.get("workspaces") {
        None => JsTsWorkspaces::Absent,
        Some(field) => {
            let globs = field
                .get("packages")
                .unwrap_or(field)
                .as_array()
                .filter(|globs| globs.len() <= MAX_WORKSPACE_GLOBS)
                .and_then(|globs| {
                    globs
                        .iter()
                        .map(|glob| {
                            glob.as_str()
                                .filter(|glob| glob.len() <= MAX_WORKSPACE_GLOB_LEN)
                                .map(|glob| {
                                    glob.trim_start_matches("./")
                                        .trim_end_matches('/')
                                        .to_string()
                                })
                        })
                        .collect::<Option<Vec<String>>>()
                });
            globs.map_or(JsTsWorkspaces::Unknown, JsTsWorkspaces::Globs)
        }
    };
    JsTsPackage {
        name,
        version,
        dependencies,
        entries,
        workspaces,
    }
}

/// Longest workspace glob read from a manifest. A manifest with a longer one
/// has [`JsTsWorkspaces::Unknown`] membership: no package under it is a
/// confirmed member, so a registry range there is never `Local`.
const MAX_WORKSPACE_GLOB_LEN: usize = 512;
/// Most workspace globs read from one manifest; more makes its membership
/// [`JsTsWorkspaces::Unknown`], as for [`MAX_WORKSPACE_GLOB_LEN`].
const MAX_WORKSPACE_GLOBS: usize = 256;
/// Longest npm version range read from a manifest.
const MAX_NPM_RANGE_LEN: usize = 1024;

/// One path segment against a pattern whose only wildcard is `*`: the
/// iterative two-pointer match, O(pattern x segment) in the worst case.
fn js_ts_segment_glob_matches(pattern: &[u8], segment: &[u8]) -> bool {
    let (mut p, mut s) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while s < segment.len() {
        if p < pattern.len() && pattern[p] == b'*' {
            star = Some((p, s));
            p += 1;
        } else if p < pattern.len() && pattern[p] == segment[s] {
            p += 1;
            s += 1;
        } else if let Some((star_p, star_s)) = star {
            p = star_p + 1;
            s = star_s + 1;
            star = Some((star_p, star_s + 1));
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|&byte| byte == b'*')
}

/// `path` (a directory relative to the workspace root) matches a workspace
/// glob: `*` within one path segment, `**` any number of segments. A
/// dynamic-programming match over segments, polynomial in the input; globs
/// longer than [`MAX_WORKSPACE_GLOB_LEN`] never match.
fn js_ts_workspace_glob_matches(glob: &str, path: &str) -> bool {
    if glob.len() > MAX_WORKSPACE_GLOB_LEN {
        return false;
    }
    let pattern: Vec<&str> = glob
        .split('/')
        .filter(|seg| !seg.is_empty() && *seg != ".")
        .collect();
    let path: Vec<&str> = path.split('/').filter(|seg| !seg.is_empty()).collect();
    if pattern.is_empty() {
        return false;
    }
    // reachable[j]: the pattern prefix consumed so far matches path[..j].
    let mut reachable = vec![false; path.len() + 1];
    reachable[0] = true;
    for segment_pattern in &pattern {
        let mut next = vec![false; path.len() + 1];
        if *segment_pattern == "**" {
            let mut seen = false;
            for (j, slot) in next.iter_mut().enumerate() {
                seen |= reachable[j];
                *slot = seen;
            }
        } else {
            for j in 0..path.len() {
                if reachable[j]
                    && js_ts_segment_glob_matches(segment_pattern.as_bytes(), path[j].as_bytes())
                {
                    next[j + 1] = true;
                }
            }
        }
        reachable = next;
    }
    reachable[path.len()]
}

/// Whether the npm version range `range` admits `version`. `Some(false)` only
/// when it provably does not (including a git, URL or tarball source, which
/// never installs a local copy); `None` when the range cannot be read (dist
/// tags, `npm:` aliases, hyphen ranges, a missing or unparseable version,
/// which only a wildcard range admits).
fn npm_range_admits(range: &str, version: Option<&str>) -> Option<bool> {
    let range = range.trim();
    // Ranges are read from reviewed manifests: an oversized one is unreadable.
    if range.len() > MAX_NPM_RANGE_LEN {
        return None;
    }
    if range.contains("://")
        || ["git+", "git:", "github:", "gitlab:", "bitbucket:"]
            .iter()
            .any(|prefix| range.starts_with(prefix))
    {
        return Some(false);
    }
    if range.is_empty() || range == "*" || range.eq_ignore_ascii_case("x") {
        return Some(true);
    }
    let version = semver::Version::parse(version?.trim().trim_start_matches(['v', '='])).ok()?;
    let mut undecided = false;
    for alternative in range.split("||") {
        match npm_comparator_set_admits(alternative.trim(), &version) {
            Some(true) => return Some(true),
            Some(false) => {}
            None => undecided = true,
        }
    }
    (!undecided).then_some(false)
}

/// One `||` alternative of an npm range, translated to Cargo's `semver`
/// syntax: a bare version is exact in npm (`1.2.3` is `=1.2.3`, while a
/// partial `1.2` and `=1.2` both mean `1.2.x`), and `x`/`X` are wildcards.
fn npm_comparator_set_admits(set: &str, version: &semver::Version) -> Option<bool> {
    if set.is_empty() || set == "*" || set.eq_ignore_ascii_case("x") {
        return Some(true);
    }
    if set.contains(" - ") {
        return None;
    }
    let mut comparators = Vec::new();
    for token in set.split_whitespace() {
        let op_len = token
            .find(|ch: char| !matches!(ch, '^' | '~' | '>' | '<' | '='))
            .unwrap_or(token.len());
        let (op, raw) = token.split_at(op_len);
        let raw = raw.trim_start_matches('v');
        if raw.is_empty() {
            return None;
        }
        let parts: Vec<&str> = raw.split('.').collect();
        let wildcard = parts
            .iter()
            .position(|part| matches!(*part, "x" | "X" | "*"));
        if let Some(position) = wildcard {
            if !op.is_empty() && op != "=" {
                return None;
            }
            if position == 0 {
                continue;
            }
            comparators.push(format!("={}", parts[..position].join(".")));
        } else if op.is_empty() {
            comparators.push(format!("={raw}"));
        } else {
            comparators.push(format!("{op}{raw}"));
        }
    }
    if comparators.is_empty() {
        return Some(true);
    }
    semver::VersionReq::parse(&comparators.join(", "))
        .ok()
        .map(|req| req.matches(version))
}

/// How an aliased specifier relates to a source file. Without reading
/// `tsconfig.json` `paths` an alias can be blocked but never disproved; only a
/// specifier proven external (see [`JsTsDependency`]) rules it out, and that
/// is decided before any reading in [`JsTsTestIndex::hop_reach`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JsTsAliasVerdict {
    /// No alias reading of the specifier ends at the source path.
    NoMatch,
    /// The alias names the source inside the importer's own package.
    Sound,
    /// The alias may name the source but cannot be confirmed: the source
    /// belongs to another named package than the importer, or the same
    /// subpath exists as another module under one of the importer's own
    /// directories (and the importer does not import that module itself).
    Blocked,
}

/// Whether a non-relative specifier, written in an importer, is a package
/// installed from outside the repository rather than a module of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JsTsDependency {
    /// Not a Node.js built-in and not a declared non-local dependency, or a
    /// declared range the local package satisfies while it is a member of
    /// an npm/Yarn `workspaces` glob, which links it locally.
    Local,
    /// A declared registry dependency named like the target's own package
    /// that may be the local copy: the range admits the local version (or
    /// cannot be read) but no npm/Yarn `workspaces` glob covers the package
    /// (pnpm links a semver range only with `link-workspace-packages`).
    Ambiguous,
    /// A Node.js built-in, or a declared dependency that cannot be the
    /// target's package: another name, a git/URL source, or a range the
    /// local version does not satisfy.
    External,
}

/// How strongly one import hop (or a chain of hops) reaches a module.
/// Ordered: a chain is as strong as its weakest hop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum JsTsReach {
    None,
    /// May reach the module but cannot be confirmed (`Low`).
    Weak,
    /// Reaches the module (`Medium`).
    Sound,
}

/// `(test index, link index)` pairs found for one source by
/// [`JsTsTestIndex::route_links`].
struct JsTsRouteLinks {
    /// Lead to the source soundly, mocked or not.
    resolved: Vec<(usize, usize)>,
    /// Sound and not mocked on the way.
    sound: Vec<(usize, usize)>,
    /// Weak and not mocked on the way.
    weak: Vec<(usize, usize)>,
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
/// once and indexed by the target path keys they can match, by package name,
/// and by the module name an unresolved specifier ends in, so pairing a source
/// looks up its own keys instead of scanning every test. Package identity is
/// the nearest ancestor `package.json`, read through the same reader as the
/// test contents (the reviewed revision) and cached per directory.
/// `__mocks__/` and `__fixtures__/` files are not indexed.
pub(super) struct JsTsTestIndex {
    cache: JsTsAnalysisCache,
    tests: Vec<IndexedJsTsTest>,
    by_path: HashMap<String, usize>,
    links_by_key: HashMap<String, Vec<(usize, usize)>>,
    package_links: HashMap<String, Vec<(usize, usize)>>,
    unresolved_by_name: HashMap<String, Vec<(usize, usize)>>,
    tests_by_ident: HashMap<String, Vec<usize>>,
    package_dir_of: HashMap<String, Option<String>>,
    manifests: HashMap<String, Option<JsTsPackage>>,
    declared_by_dir: HashMap<String, HashMap<String, String>>,
    direct_by_source: HashMap<String, Vec<usize>>,
    weak_by_source: HashMap<String, Vec<usize>>,
    resolved_links: HashSet<(usize, usize)>,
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
            package_links: HashMap::new(),
            unresolved_by_name: HashMap::new(),
            tests_by_ident: HashMap::new(),
            package_dir_of: HashMap::new(),
            manifests: HashMap::new(),
            declared_by_dir: HashMap::new(),
            direct_by_source: HashMap::new(),
            weak_by_source: HashMap::new(),
            resolved_links: HashSet::new(),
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
                let usable = !is_js_ts_specifier_fully_mocked(
                    &test.path,
                    &refs,
                    spec,
                    &mut index.cache,
                    read_file,
                );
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
                    && let Some(barrel_refs) = index
                        .cache
                        .get(barrel_path)
                        .map(|barrel| barrel.refs.clone())
                {
                    for re_spec in &barrel_refs.reexports {
                        // A barrel that itself fully mocks what it re-exports
                        // passes the mock through, not the module.
                        let re_usable = usable
                            && !is_js_ts_specifier_fully_mocked(
                                barrel_path,
                                &barrel_refs,
                                re_spec,
                                &mut index.cache,
                                read_file,
                            );
                        links.push(JsTsImportLink {
                            importer: barrel_path.to_string(),
                            spec: re_spec.clone(),
                            usable: re_usable,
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
                if is_relative_js_ts_specifier(&link.spec) {
                    continue;
                }
                if let Some((package_name, _)) = js_ts_package_specifier(&link.spec) {
                    index
                        .package_links
                        .entry(package_name.to_string())
                        .or_default()
                        .push((test_idx, link_idx));
                }
                if link.importer != test.path {
                    continue;
                }
                if let Some(name) = js_ts_specifier_tail_name(&link.spec) {
                    index
                        .unresolved_by_name
                        .entry(name.to_string())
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

    /// The `package.json` in `dir`, if any, read at the reviewed revision.
    fn manifest(
        &mut self,
        dir: &str,
        read_file: &dyn Fn(&str) -> Option<String>,
    ) -> Option<&JsTsPackage> {
        if !self.manifests.contains_key(dir) {
            let manifest =
                read_file(&js_ts_join(dir, "package.json")).map(|raw| parse_js_ts_package(&raw));
            self.manifests.insert(dir.to_string(), manifest);
        }
        self.manifests.get(dir).and_then(Option::as_ref)
    }

    /// Directory of the nearest ancestor package boundary of `path` (`""` for
    /// the repository root): a `package.json` with a non-empty string `name`.
    fn package_dir(
        &mut self,
        path: &str,
        read_file: &dyn Fn(&str) -> Option<String>,
    ) -> Option<String> {
        let mut dir = js_ts_parent_dir(path).to_string();
        let mut visited = Vec::new();
        let found = loop {
            if let Some(cached) = self.package_dir_of.get(&dir) {
                break cached.clone();
            }
            visited.push(dir.clone());
            if self
                .manifest(&dir, read_file)
                .is_some_and(|package| package.name.is_some())
            {
                break Some(dir);
            }
            if dir.is_empty() {
                break None;
            }
            dir = js_ts_parent_dir(&dir).to_string();
        };
        for visited_dir in visited {
            self.package_dir_of.insert(visited_dir, found.clone());
        }
        found
    }

    fn package_name_of(
        &mut self,
        path: &str,
        read_file: &dyn Fn(&str) -> Option<String>,
    ) -> Option<String> {
        let dir = self.package_dir(path, read_file)?;
        self.manifest(&dir, read_file)?.name.clone()
    }

    /// Dependencies (name -> declared range) declared by every `package.json`
    /// from the directory of `path` up to and including its package boundary
    /// (or the repository root), named or not; the nearest declaration wins.
    fn declared_dependencies(
        &mut self,
        path: &str,
        read_file: &dyn Fn(&str) -> Option<String>,
    ) -> HashMap<String, String> {
        let start = js_ts_parent_dir(path).to_string();
        if let Some(cached) = self.declared_by_dir.get(&start) {
            return cached.clone();
        }
        let boundary = self.package_dir(path, read_file);
        let mut declared = HashMap::new();
        let mut dir = start.clone();
        loop {
            if let Some(manifest) = self.manifest(&dir, read_file) {
                for (name, range) in &manifest.dependencies {
                    declared
                        .entry(name.clone())
                        .or_insert_with(|| range.clone());
                }
            }
            if dir.is_empty() || boundary.as_deref() == Some(dir.as_str()) {
                break;
            }
            dir = js_ts_parent_dir(&dir).to_string();
        }
        self.declared_by_dir.insert(start, declared.clone());
        declared
    }

    /// Classify a non-relative `spec` written in `importer` against `target`
    /// (see [`JsTsDependency`]). The one external check of every route.
    fn dependency_status(
        &mut self,
        importer: &str,
        spec: &str,
        target: &str,
        read_file: &dyn Fn(&str) -> Option<String>,
    ) -> JsTsDependency {
        if is_node_builtin_specifier(spec) {
            return JsTsDependency::External;
        }
        let Some((package_name, _)) = js_ts_package_specifier(spec) else {
            return JsTsDependency::Local;
        };
        let Some(range) = self
            .declared_dependencies(importer, read_file)
            .get(package_name)
            .cloned()
        else {
            return JsTsDependency::Local;
        };
        let Some(target_dir) = self.package_dir(target, read_file) else {
            return JsTsDependency::External;
        };
        let local_version = match self.manifest(&target_dir, read_file) {
            Some(package) if package.name.as_deref() == Some(package_name) => {
                package.version.clone()
            }
            _ => return JsTsDependency::External,
        };
        match npm_range_admits(&range, local_version.as_deref()) {
            Some(false) => JsTsDependency::External,
            Some(true) if self.share_workspace_root(importer, &target_dir, read_file) => {
                JsTsDependency::Local
            }
            _ => JsTsDependency::Ambiguous,
        }
    }

    /// The importer and the target package belong to the same npm/Yarn
    /// workspace root (the root package itself included), the only setup in
    /// which a satisfied registry range is linked to the local package.
    fn share_workspace_root(
        &mut self,
        importer: &str,
        target_package_dir: &str,
        read_file: &dyn Fn(&str) -> Option<String>,
    ) -> bool {
        let Some(target_root) = self.workspace_root_owning(target_package_dir, read_file) else {
            return false;
        };
        let importer_dir = self.importer_package_dir(importer, read_file);
        self.workspace_root_owning(&importer_dir, read_file)
            .is_some_and(|importer_root| importer_root == target_root)
    }

    /// Directory of the nearest `package.json` above `path` that is a package
    /// (non-empty `name`) or a workspace root (`workspaces`); `""` otherwise.
    fn importer_package_dir(
        &mut self,
        path: &str,
        read_file: &dyn Fn(&str) -> Option<String>,
    ) -> String {
        let mut dir = js_ts_parent_dir(path).to_string();
        loop {
            if self.manifest(&dir, read_file).is_some_and(|package| {
                package.name.is_some() || package.workspaces != JsTsWorkspaces::Absent
            }) || dir.is_empty()
            {
                return dir;
            }
            dir = js_ts_parent_dir(&dir).to_string();
        }
    }

    /// The workspace root owning `package_dir`: the directory itself when its
    /// manifest declares `workspaces`, else the nearest ancestor declaring
    /// them if one of its globs covers `package_dir` (npm and Yarn do not
    /// nest workspace roots).
    fn workspace_root_owning(
        &mut self,
        package_dir: &str,
        read_file: &dyn Fn(&str) -> Option<String>,
    ) -> Option<String> {
        match self
            .manifest(package_dir, read_file)
            .map(|package| package.workspaces.clone())
        {
            Some(JsTsWorkspaces::Globs(_)) => Some(package_dir.to_string()),
            Some(JsTsWorkspaces::Unknown) => None,
            _ => self.is_workspace_member(package_dir, read_file),
        }
    }

    /// The nearest ancestor declaring `workspaces`, if its globs cover
    /// `package_dir`; never when that declaration could not be read in full.
    fn is_workspace_member(
        &mut self,
        package_dir: &str,
        read_file: &dyn Fn(&str) -> Option<String>,
    ) -> Option<String> {
        let mut root = package_dir.to_string();
        while !root.is_empty() {
            root = js_ts_parent_dir(&root).to_string();
            let globs = match self
                .manifest(&root, read_file)
                .map(|package| package.workspaces.clone())
            {
                Some(JsTsWorkspaces::Globs(globs)) => globs,
                Some(JsTsWorkspaces::Unknown) => return None,
                _ => continue,
            };
            let Some(relative) = js_ts_relative_to(&root, package_dir) else {
                continue;
            };
            let included = globs
                .iter()
                .filter(|glob| !glob.starts_with('!'))
                .any(|glob| js_ts_workspace_glob_matches(glob, relative));
            let excluded = globs
                .iter()
                .filter_map(|glob| glob.strip_prefix('!'))
                .any(|glob| js_ts_workspace_glob_matches(glob, relative));
            return (included && !excluded).then_some(root);
        }
        None
    }

    /// Parsed module references of a changed test or of a file read at the
    /// reviewed revision.
    fn file_refs(
        &mut self,
        path: &str,
        read_file: &dyn Fn(&str) -> Option<String>,
    ) -> Option<JsTsModuleRefs> {
        if let Some(&idx) = self.by_path.get(path) {
            return Some(self.tests[idx].refs.clone());
        }
        if !self.cache.ensure_loaded(path, read_file) {
            return None;
        }
        self.cache.get(path).map(|file| file.refs.clone())
    }

    /// The one test for a single import hop: `spec`, written in `importer`,
    /// loads `target`. Every route (direct, barrel, package, package barrel,
    /// indirect) is a chain of these hops, so each applies, in order:
    /// - mocks: `importer` fully mocking `spec` (same specifier or relative
    ///   resolution) or the file `target` (any mock resolving to it through
    ///   [`Self::spec_names_file`]), unless a partial mock or `importActual`
    ///   keeps the original; entry barrels and relative barrels on the way
    ///   are checked the same way by their callers;
    /// - a relative specifier: resolution at the reviewed revision (an
    ///   existing file before a directory index, NodeNext extensions);
    /// - a non-relative one: external classification ([`JsTsDependency`]),
    ///   then the alias reading inside the importer's package and the
    ///   package-name reading (entries and subpaths, explicit extensions
    ///   honoured; the entry barrel only when `follow_package_barrel`).
    fn hop_reach(
        &mut self,
        importer: &str,
        spec: &str,
        target: &str,
        follow_package_barrel: bool,
        read_file: &dyn Fn(&str) -> Option<String>,
    ) -> JsTsReach {
        if self.hop_mocked(importer, spec, target, read_file) {
            return JsTsReach::None;
        }
        self.hop_resolution(importer, spec, target, follow_package_barrel, read_file)
    }

    /// The mock check of [`Self::hop_reach`].
    fn hop_mocked(
        &mut self,
        importer: &str,
        spec: &str,
        target: &str,
        read_file: &dyn Fn(&str) -> Option<String>,
    ) -> bool {
        let Some(refs) = self.file_refs(importer, read_file) else {
            return false;
        };
        (is_js_ts_specifier_fully_mocked(importer, &refs, spec, &mut self.cache, read_file)
            && !self.actual_keeps_file(importer, &refs, target, read_file))
            || self.mocks_file(importer, target, true, read_file)
    }

    /// The one resolver for mock and `importActual` specifiers, the same
    /// resolution an import gets: `spec`, written in `importer`, names
    /// `file` when it is a relative specifier resolving to it (or naming it
    /// when nothing resolves), or the specifier of a real local package
    /// (`name` or `name/sub`, not external for `importer`) whose import
    /// reading reaches it (any entry of a bare name, or the subpath).
    /// An alias spelling (`@/x`, `#x`, or an `@scope/x` that is no local
    /// package name) never names a local file, because the alias cannot be
    /// confirmed without `tsconfig.json` `paths`; the identical specifier is
    /// compared separately by [`is_js_ts_specifier_fully_mocked`].
    fn spec_names_file(
        &mut self,
        importer: &str,
        spec: &str,
        file: &str,
        read_file: &dyn Fn(&str) -> Option<String>,
    ) -> bool {
        if is_relative_js_ts_specifier(spec) {
            return js_ts_relative_spec_reaches(importer, spec, file, &mut self.cache, read_file);
        }
        // Exactly the package reading an import gets (any entry or subpath
        // naming the file), restricted to a local, real package name.
        js_ts_package_specifier(spec).is_some_and(|(package_name, _)| {
            self.package_name_of(file, read_file).as_deref() == Some(package_name)
        }) && self.dependency_status(importer, spec, file, read_file) == JsTsDependency::Local
            && self.package_reach(importer, spec, file, false, read_file) == JsTsReach::Sound
    }

    /// The existing files a package specifier can resolve to inside the
    /// local package containing `near`, when it names that package by its
    /// real `package.json` name and is a local import for `importer`: every
    /// entry for a bare name, the subpath relative to the package directory
    /// and to its `src/` otherwise.
    fn package_spec_files(
        &mut self,
        importer: &str,
        spec: &str,
        near: &str,
        read_file: &dyn Fn(&str) -> Option<String>,
    ) -> Vec<String> {
        let Some((package_name, subpath)) = js_ts_package_specifier(spec) else {
            return Vec::new();
        };
        if self.package_name_of(near, read_file).as_deref() != Some(package_name)
            || self.dependency_status(importer, spec, near, read_file) != JsTsDependency::Local
        {
            return Vec::new();
        }
        let Some(package_dir) = self.package_dir(near, read_file) else {
            return Vec::new();
        };
        let manifest_path = js_ts_join(&package_dir, "package.json");
        let candidates: Vec<String> = if subpath.is_empty() {
            self.manifest(&package_dir, read_file)
                .map(|package| package.entries.clone())
                .unwrap_or_default()
                .into_iter()
                .map(|entry| format!("./{entry}"))
                .collect()
        } else {
            vec![format!("./{subpath}"), format!("./src/{subpath}")]
        };
        let mut files = Vec::new();
        for candidate in candidates {
            if let Some(file) = resolve_existing_relative_js_ts_file(
                &manifest_path,
                &candidate,
                &mut self.cache,
                read_file,
            ) && !files.contains(&file)
            {
                files.push(file);
            }
        }
        files
    }

    /// `importer` replaces `file` wholesale: one of its mock specifiers names
    /// `file` ([`Self::spec_names_file`]), and, when `allow_actual_override`,
    /// no partial mock or `importActual`/`requireActual` of it keeps the
    /// original. An `importActual` through an alias that may name the file
    /// also keeps it (an override never invents a link).
    fn mocks_file(
        &mut self,
        importer: &str,
        file: &str,
        allow_actual_override: bool,
        read_file: &dyn Fn(&str) -> Option<String>,
    ) -> bool {
        let Some(refs) = self.file_refs(importer, read_file) else {
            return false;
        };
        let mut mocked = false;
        for spec in &refs.mocked_modules {
            if self.spec_names_file(importer, spec, file, read_file) {
                mocked = true;
                break;
            }
        }
        mocked
            && !(allow_actual_override && self.actual_keeps_file(importer, &refs, file, read_file))
    }

    /// A partial mock or `importActual`/`requireActual` in `importer` loads
    /// the original `file`: resolved like a mock, or an alias spelling that
    /// may name it (an override never invents a link).
    fn actual_keeps_file(
        &mut self,
        importer: &str,
        refs: &JsTsModuleRefs,
        file: &str,
        read_file: &dyn Fn(&str) -> Option<String>,
    ) -> bool {
        for spec in &refs.actual_imports {
            if self.spec_names_file(importer, spec, file, read_file) {
                return true;
            }
            // The alias fallback gets the external classification every
            // import gets first: `vi.importActual("fs/promises")` loads
            // Node's module, never a local `fs/promises.ts`.
            if !is_relative_js_ts_specifier(spec)
                && self.dependency_status(importer, spec, file, read_file)
                    != JsTsDependency::External
                && js_ts_specifier_matches_target(importer, spec, file)
            {
                return true;
            }
        }
        false
    }

    /// Like [`Self::mocks_file`], also counting a full mock of a 1-hop barrel
    /// (`index.*`) that re-exports `file`, the barrel resolved by the same
    /// resolver (relative path or the entry/subpath of `file`'s package).
    fn mocks_file_or_its_barrel(
        &mut self,
        importer: &str,
        file: &str,
        allow_actual_override: bool,
        read_file: &dyn Fn(&str) -> Option<String>,
    ) -> bool {
        if self.mocks_file(importer, file, allow_actual_override, read_file) {
            return true;
        }
        let Some(refs) = self.file_refs(importer, read_file) else {
            return false;
        };
        for mock_spec in &refs.mocked_modules {
            let barrels: Vec<String> = if is_relative_js_ts_specifier(mock_spec) {
                resolve_existing_relative_js_ts_file(
                    importer,
                    mock_spec,
                    &mut self.cache,
                    read_file,
                )
                .into_iter()
                .collect()
            } else {
                self.package_spec_files(importer, mock_spec, file, read_file)
            };
            for barrel in barrels {
                if !is_js_ts_barrel_path(&barrel)
                    || (allow_actual_override
                        && !self.mocks_file(importer, &barrel, true, read_file))
                {
                    continue;
                }
                let reexports = self
                    .cache
                    .get(&barrel)
                    .map(|analyzed| analyzed.refs.reexports.clone())
                    .unwrap_or_default();
                let mut reaches = false;
                for re_spec in &reexports {
                    if self.hop_resolution(&barrel, re_spec, file, false, read_file)
                        == JsTsReach::Sound
                    {
                        reaches = true;
                        break;
                    }
                }
                if reaches
                    && !(allow_actual_override
                        && self.actual_keeps_file(importer, &refs, file, read_file))
                {
                    return true;
                }
            }
        }
        false
    }

    /// [`Self::hop_reach`] without the mock check: where the specifier leads.
    fn hop_resolution(
        &mut self,
        importer: &str,
        spec: &str,
        target: &str,
        follow_package_barrel: bool,
        read_file: &dyn Fn(&str) -> Option<String>,
    ) -> JsTsReach {
        if is_relative_js_ts_specifier(spec) {
            return if js_ts_relative_spec_reaches(
                importer,
                spec,
                target,
                &mut self.cache,
                read_file,
            ) {
                JsTsReach::Sound
            } else {
                JsTsReach::None
            };
        }
        let dependency = self.dependency_status(importer, spec, target, read_file);
        if dependency == JsTsDependency::External {
            return JsTsReach::None;
        }
        let mut reach = match self.alias_verdict(importer, spec, target, read_file) {
            JsTsAliasVerdict::Sound => JsTsReach::Sound,
            JsTsAliasVerdict::Blocked => JsTsReach::Weak,
            JsTsAliasVerdict::NoMatch => JsTsReach::None,
        };
        if reach < JsTsReach::Sound
            && let Some((package_name, _)) = js_ts_package_specifier(spec)
            && self.package_name_of(target, read_file).as_deref() == Some(package_name)
        {
            reach = reach.max(self.package_reach(
                importer,
                spec,
                target,
                follow_package_barrel,
                read_file,
            ));
        }
        if dependency == JsTsDependency::Ambiguous {
            reach = reach.min(JsTsReach::Weak);
        }
        reach
    }

    fn existing_js_ts_module(
        &mut self,
        base: &str,
        read_file: &dyn Fn(&str) -> Option<String>,
    ) -> Option<String> {
        JS_TS_EXTENSIONS
            .iter()
            .map(|ext| format!("{base}.{ext}"))
            .chain(
                JS_TS_EXTENSIONS
                    .iter()
                    .map(|ext| js_ts_join(base, &format!("index.{ext}"))),
            )
            .find(|candidate| self.cache.ensure_loaded(candidate, read_file))
    }

    fn alias_verdict(
        &mut self,
        importer: &str,
        spec: &str,
        source_path: &str,
        read_file: &dyn Fn(&str) -> Option<String>,
    ) -> JsTsAliasVerdict {
        let subpaths = js_ts_alias_matches(spec, source_path);
        if subpaths.is_empty() {
            return JsTsAliasVerdict::NoMatch;
        }
        if self.package_dir(importer, read_file) != self.package_dir(source_path, read_file) {
            return JsTsAliasVerdict::Blocked;
        }
        let importer_imports: Vec<String> = self
            .by_path
            .get(importer)
            .map(|&idx| {
                self.tests[idx]
                    .relative_imports
                    .iter()
                    .filter_map(|import| import.resolved.clone())
                    .collect()
            })
            .unwrap_or_default();

        let source_module = without_js_ts_extension(source_path);
        let source_dir = target_dir_if_index(source_module);
        let importer_dir = js_ts_parent_dir(importer).to_string();
        for subpath in subpaths {
            let named = if source_module.ends_with(subpath) {
                source_module
            } else {
                source_dir.unwrap_or(source_module)
            };
            let alias_root = named
                .strip_suffix(subpath)
                .unwrap_or("")
                .trim_end_matches('/');
            let root_contains_importer =
                alias_root.is_empty() || importer.starts_with(&format!("{alias_root}/"));
            if root_contains_importer {
                return JsTsAliasVerdict::Sound;
            }
            // The alias root is outside the importer's tree: if the same
            // subpath exists under one of the importer's own directories, the
            // alias resolves there, not to `source_path`.
            let mut ancestor = importer_dir.clone();
            let competing = loop {
                if let Some(found) =
                    self.existing_js_ts_module(&js_ts_join(&ancestor, subpath), read_file)
                {
                    break Some(found);
                }
                if ancestor.is_empty() {
                    break None;
                }
                ancestor = js_ts_parent_dir(&ancestor).to_string();
            };
            // A competing module the importer also imports by a relative
            // specifier is a different import, not the alias target.
            if competing
                .is_none_or(|found| found == source_path || importer_imports.contains(&found))
            {
                return JsTsAliasVerdict::Sound;
            }
        }
        JsTsAliasVerdict::Blocked
    }

    /// How `spec`, a package specifier whose name is the real `package.json`
    /// `name` of `source_path`'s package, reaches it: a bare name through an
    /// entry (`index`, `src/index`, `main`, `module`, `source`, resolved like
    /// a relative import from the package directory, so an explicit extension
    /// is kept) or, when `follow_barrel`, through one hop of an entry barrel;
    /// a subpath as the source path relative to the package directory or its
    /// `src/`.
    fn package_reach(
        &mut self,
        importer: &str,
        spec: &str,
        source_path: &str,
        follow_barrel: bool,
        read_file: &dyn Fn(&str) -> Option<String>,
    ) -> JsTsReach {
        let Some((_, subpath)) = js_ts_package_specifier(spec) else {
            return JsTsReach::None;
        };
        let Some(package_dir) = self.package_dir(source_path, read_file) else {
            return JsTsReach::None;
        };
        let Some(relative) = js_ts_relative_to(&package_dir, source_path) else {
            return JsTsReach::None;
        };

        if subpath.is_empty() {
            let entries = self
                .manifest(&package_dir, read_file)
                .map(|package| package.entries.clone())
                .unwrap_or_default();
            let manifest_path = js_ts_join(&package_dir, "package.json");
            let entry_specs: Vec<String> =
                entries.iter().map(|entry| format!("./{entry}")).collect();
            for entry_spec in &entry_specs {
                if js_ts_relative_spec_reaches(
                    &manifest_path,
                    entry_spec,
                    source_path,
                    &mut self.cache,
                    read_file,
                ) {
                    return JsTsReach::Sound;
                }
            }
            if !follow_barrel {
                return JsTsReach::None;
            }
            let mut reach = JsTsReach::None;
            for entry_spec in &entry_specs {
                let Some(entry_path) = resolve_existing_relative_js_ts_file(
                    &manifest_path,
                    entry_spec,
                    &mut self.cache,
                    read_file,
                ) else {
                    continue;
                };
                // The importer's own mock of the entry barrel replaces it,
                // whatever specifier names it.
                if !is_js_ts_barrel_path(&entry_path)
                    || self.mocks_file(importer, &entry_path, true, read_file)
                {
                    continue;
                }
                let reexports = self
                    .cache
                    .get(&entry_path)
                    .map(|barrel| barrel.refs.reexports.clone())
                    .unwrap_or_default();
                for re_spec in reexports {
                    reach = reach.max(self.hop_reach(
                        &entry_path,
                        &re_spec,
                        source_path,
                        false,
                        read_file,
                    ));
                }
            }
            return reach;
        }

        // An explicit extension must be compatible with the source's and never
        // names a directory index; an extensionless subpath may.
        let matches = if strip_js_ts_extension(subpath).is_some() {
            js_ts_module_paths_compatible(subpath, relative)
                || relative
                    .strip_prefix("src/")
                    .is_some_and(|relative| js_ts_module_paths_compatible(subpath, relative))
        } else {
            let relative = without_js_ts_extension(relative);
            let relative_dir = target_dir_if_index(relative);
            [Some(relative), relative_dir]
                .into_iter()
                .flatten()
                .any(|candidate| {
                    candidate == subpath || candidate.strip_prefix("src/") == Some(subpath)
                })
        };
        if matches {
            JsTsReach::Sound
        } else {
            JsTsReach::None
        }
    }

    /// The unresolved specifier of `test_idx`'s link plausibly names
    /// `source_path` and is not proven external.
    fn unresolved_link_names_source(
        &mut self,
        test_idx: usize,
        link_idx: usize,
        source_path: &str,
        read_file: &dyn Fn(&str) -> Option<String>,
    ) -> bool {
        let test_path = self.tests[test_idx].path.clone();
        let link = &self.tests[test_idx].links[link_idx];
        if !link.usable {
            return false;
        }
        let resolved_elsewhere = self.resolved_links.contains(&(test_idx, link_idx));
        let spec = link.spec.clone();
        if js_ts_specifier_tail_name(&spec) != Some(js_ts_module_name(source_path)) {
            return false;
        }
        // An explicit extension on the last segment must be one the source's
        // can satisfy, as on every other route.
        let last = spec.rsplit('/').next().unwrap_or(&spec);
        if let (Some((_, spec_ext)), Some((_, source_ext))) = (
            strip_js_ts_extension(last),
            strip_js_ts_extension(source_path),
        ) && !js_ts_extensions_match_nodenext(spec_ext, source_ext)
        {
            return false;
        }
        // A specifier that soundly names another changed source still names
        // this one when an alias reading reaches it but is only blocked: an
        // alias cannot be disproved without tsconfig paths.
        if resolved_elsewhere
            && self.alias_verdict(&test_path, &spec, source_path, read_file)
                != JsTsAliasVerdict::Blocked
        {
            return false;
        }
        // Only a specifier proven external rules the hint out; a blocked
        // alias or an undeclared package stays a weak hint.
        self.dependency_status(&test_path, &spec, source_path, read_file)
            != JsTsDependency::External
    }

    /// Tests with weak evidence for `source_path`: a route whose weakest hop
    /// is [`JsTsReach::Weak`], or an unresolved specifier naming it. A test
    /// that fully mocks the source has neither.
    fn unresolved_candidates(
        &mut self,
        source_path: &str,
        read_file: &dyn Fn(&str) -> Option<String>,
    ) -> Vec<usize> {
        self.direct_matches(source_path, read_file);
        let mut matched = self
            .weak_by_source
            .get(source_path)
            .cloned()
            .unwrap_or_default();
        let entries = self
            .unresolved_by_name
            .get(js_ts_module_name(source_path))
            .cloned()
            .unwrap_or_default();
        for (test_idx, link_idx) in entries {
            if self.unresolved_link_names_source(test_idx, link_idx, source_path, read_file)
                && !self.test_mocks_source(test_idx, source_path, read_file)
            {
                matched.push(test_idx);
            }
        }
        matched.sort_unstable();
        matched.dedup();
        matched
    }

    /// The test itself fully mocks `source_path` (a mock resolving to it, no
    /// partial mock or `importActual`): no route of it is evidence.
    fn test_mocks_source(
        &mut self,
        test_idx: usize,
        source_path: &str,
        read_file: &dyn Fn(&str) -> Option<String>,
    ) -> bool {
        let test_path = self.tests[test_idx].path.clone();
        self.mocks_file(&test_path, source_path, true, read_file)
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

    /// Import links of the changed tests to `source_path`, by route strength:
    /// each candidate link (found by path key or by package name) is one hop
    /// from the test, or the second hop from a 1-hop relative barrel the test
    /// imports, judged by [`Self::hop_reach`].
    fn route_links(
        &mut self,
        source_path: &str,
        read_file: &dyn Fn(&str) -> Option<String>,
    ) -> JsTsRouteLinks {
        let mut entries: Vec<(usize, usize)> = Vec::new();
        for key in js_ts_target_index_keys(source_path) {
            if let Some(found) = self.links_by_key.get(key) {
                entries.extend(found.iter().copied());
            }
        }
        if let Some(package_name) = self.package_name_of(source_path, read_file)
            && let Some(found) = self.package_links.get(&package_name)
        {
            entries.extend(found.iter().copied());
        }
        entries.sort_unstable();
        entries.dedup();
        let mut resolved = Vec::new();
        let mut sound = Vec::new();
        let mut weak = Vec::new();
        for (test_idx, link_idx) in entries {
            // Mocks are judged per hop below, file-based, so a build-time
            // specifier match never hides an `importActual` override.
            let link = &self.tests[test_idx].links[link_idx];
            let from_test = link.importer == self.tests[test_idx].path;
            let (importer, spec) = (link.importer.clone(), link.spec.clone());
            let reach = self.hop_resolution(&importer, &spec, source_path, from_test, read_file);
            if reach == JsTsReach::None {
                continue;
            }
            if reach == JsTsReach::Sound {
                resolved.push((test_idx, link_idx));
            }
            if self.hop_mocked(&importer, &spec, source_path, read_file) {
                continue;
            }
            // A link from a 1-hop relative barrel also needs the test not to
            // mock that barrel file, under any specifier resolving to it.
            if !from_test {
                let test_path = self.tests[test_idx].path.clone();
                if self.mocks_file(&test_path, &importer, true, read_file) {
                    continue;
                }
            }
            if reach == JsTsReach::Sound {
                sound.push((test_idx, link_idx));
            } else {
                weak.push((test_idx, link_idx));
            }
        }
        JsTsRouteLinks {
            resolved,
            sound,
            weak,
        }
    }

    fn direct_matches(
        &mut self,
        source_path: &str,
        read_file: &dyn Fn(&str) -> Option<String>,
    ) -> Vec<usize> {
        if let Some(cached) = self.direct_by_source.get(source_path) {
            return cached.clone();
        }
        let JsTsRouteLinks {
            resolved,
            sound,
            weak,
        } = self.route_links(source_path, read_file);
        self.resolved_links.extend(resolved);
        let mut matched = Vec::new();
        let mut weak_matched = Vec::new();
        for (links, out) in [(sound, &mut matched), (weak, &mut weak_matched)] {
            let mut tests: Vec<usize> = links.into_iter().map(|(test_idx, _)| test_idx).collect();
            tests.dedup();
            for idx in tests {
                if !self.test_mocks_source(idx, source_path, read_file) {
                    out.push(idx);
                }
            }
        }
        self.weak_by_source
            .insert(source_path.to_string(), weak_matched);
        self.direct_by_source
            .insert(source_path.to_string(), matched.clone());
        matched
    }

    /// Resolve the sound links of every changed JS/TS source up front, so a
    /// specifier that resolves to one changed source is never read as an
    /// unresolved import naming another.
    pub(super) fn resolve_sources(
        &mut self,
        sources: &[&FileChange],
        read_file: &dyn Fn(&str) -> Option<String>,
    ) {
        if self.tests.is_empty() {
            return;
        }
        for source in sources {
            if is_js_ts_file(&source.path) {
                self.direct_matches(&source.path, read_file);
            }
        }
    }

    /// Find a changed JS/TS test with a sound import route to `source.path`
    /// that is not fully mocked (see [`Self::route_links`]). Prefers a test
    /// whose stem matches `source.path` over incidental importers.
    pub(super) fn find_direct_or_barrel_test<'a>(
        &mut self,
        source: &FileChange,
        test_files: &[&'a FileChange],
        read_file: &dyn Fn(&str) -> Option<String>,
    ) -> Option<&'a FileChange> {
        let matched = self.direct_matches(&source.path, read_file);
        self.pick(matched, &source.path, test_files)
    }

    /// Weak fallback: a changed test with a weak route to the source (a
    /// blocked alias, or a package import that a workspace may or may not
    /// link locally), or whose runtime, not fully mocked, non-relative
    /// specifier has no sound link to any changed source but ends in the
    /// source's module name (a last-segment match, not a resolution; relative
    /// specifiers never enter it). Only specifiers proven external are
    /// excluded, and a test that fully mocks the source never matches.
    pub(super) fn find_unresolved_import_test<'a>(
        &mut self,
        source: &FileChange,
        test_files: &[&'a FileChange],
        read_file: &dyn Fn(&str) -> Option<String>,
    ) -> Option<&'a FileChange> {
        let matched = self.unresolved_candidates(&source.path, read_file);
        self.pick(matched, &source.path, test_files)
    }

    /// Decide whether a `Low`-tier JS/TS filename pair (cross-module stem,
    /// path-mirrored, or keyword overlap) is vetoed after no sound link was
    /// found. Only two facts veto it:
    /// - the test fully mocks `source_path` (a mock resolving to it), or
    /// - the test relatively imports a different existing JS/TS module with
    ///   the same module name as `source_path` (directly or through a resolved
    ///   1-hop barrel) and no relative import of the test resolves to it. For a
    ///   browser E2E spec, same-named page objects and helpers in the test tree
    ///   are not twins.
    ///
    /// Differently named helpers, assets and packages never veto; a
    /// same-named helper does, except in a browser E2E spec. Weak evidence
    /// that the test may load the source (a weak route or an unresolved
    /// specifier naming it) blocks the veto.
    pub(super) fn should_veto_low_filename_match(
        &mut self,
        source_path: &str,
        test_path: &str,
        read_file: &dyn Fn(&str) -> Option<String>,
    ) -> bool {
        let Some(&test_idx) = self.by_path.get(test_path) else {
            return false;
        };
        if self
            .unresolved_candidates(source_path, read_file)
            .contains(&test_idx)
        {
            return false;
        }
        if self.test_mocks_source(test_idx, source_path, read_file) {
            return true;
        }
        let test = &self.tests[test_idx];
        // A browser E2E spec's page objects and helpers live in the test tree;
        // a same-named one there is not a twin of the application module.
        let browser_e2e = is_js_ts_browser_e2e_spec(&test.path, &test.refs);
        let counts_as_twin = |path: &str| !(browser_e2e && is_test_file(path));
        let source_name = js_ts_module_name(source_path).to_string();
        let resolved: Vec<String> = test
            .relative_imports
            .iter()
            .filter_map(|import| import.resolved.clone())
            .collect();

        let mut twin = false;
        for path in resolved {
            if path == source_path {
                return false;
            }
            if js_ts_module_name(&path) == source_name && counts_as_twin(&path) {
                twin = true;
            }
            if !is_js_ts_barrel_path(&path) {
                continue;
            }
            let reexports = self
                .cache
                .get(&path)
                .map(|barrel| barrel.refs.reexports.clone())
                .unwrap_or_default();
            for re_spec in reexports {
                let Some(target) = resolve_existing_relative_js_ts_file(
                    &path,
                    &re_spec,
                    &mut self.cache,
                    read_file,
                ) else {
                    continue;
                };
                if target == source_path {
                    return false;
                }
                if js_ts_module_name(&target) == source_name && counts_as_twin(&target) {
                    twin = true;
                }
            }
        }
        twin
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
            let intermediates: Vec<String> = test
                .relative_imports
                .iter()
                .filter(|import| import.usable)
                .filter_map(|import| import.resolved.clone())
                .filter(|resolved| *resolved != source.path)
                .collect();

            // (c) test must NOT mock `source` (directly or via barrel)
            if self.mocks_file_or_its_barrel(&test_path, &source.path, false, read_file) {
                continue;
            }

            // (a) & (b) test -> intermediate -> source (strictly 1 hop, neither
            // link mocked); the intermediate's import is judged like any other
            // hop, so an external specifier is no link. The route is `Low`
            // already, so a weak hop (a blocked alias) still counts.
            let mut links_via_intermediate = false;
            for intermediate_path in &intermediates {
                if self.mocks_file_or_its_barrel(&test_path, intermediate_path, true, read_file) {
                    continue;
                }
                let Some(intermediate_refs) =
                    self.cache.get(intermediate_path).map(|a| a.refs.clone())
                else {
                    continue;
                };
                if self.mocks_file_or_its_barrel(intermediate_path, &source.path, false, read_file)
                {
                    continue;
                }
                for int_spec in &intermediate_refs.runtime_imports {
                    if self.hop_reach(intermediate_path, int_spec, &source.path, false, read_file)
                        >= JsTsReach::Weak
                    {
                        links_via_intermediate = true;
                        break;
                    }
                }
                if links_via_intermediate {
                    break;
                }
            }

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
    fn js_ts_package_and_alias_specifiers_split_without_directory_guesses() {
        assert_eq!(
            js_ts_package_specifier("@repo/calendar/logic/itemsModel"),
            Some(("@repo/calendar", "logic/itemsModel"))
        );
        assert_eq!(
            js_ts_package_specifier("@repo/calendar"),
            Some(("@repo/calendar", ""))
        );
        assert_eq!(
            js_ts_package_specifier("lodash/debounce"),
            Some(("lodash", "debounce"))
        );
        assert_eq!(js_ts_package_specifier("react"), Some(("react", "")));
        for not_package in [
            "@/x",
            "#lib/time",
            "$lib/time",
            "~/x",
            "./x",
            "../x",
            "node:fs",
        ] {
            assert_eq!(js_ts_package_specifier(not_package), None, "{not_package}");
        }

        assert_eq!(
            js_ts_alias_subpaths("@/components/Button"),
            vec!["components/Button"]
        );
        assert_eq!(
            js_ts_alias_subpaths("@utils/time"),
            vec!["utils/time", "time"]
        );
        assert_eq!(js_ts_alias_subpaths("#lib/time"), vec!["lib/time", "time"]);
        assert_eq!(
            js_ts_alias_subpaths("components/Button"),
            vec!["components/Button"]
        );
        assert!(js_ts_alias_subpaths("react").is_empty());
        assert!(js_ts_alias_subpaths("../x").is_empty());

        // A scoped specifier never matches another package's directory by a
        // shared component.
        assert!(!js_ts_specifier_matches_target(
            "packages/billing/src/__tests__/itemsModel.test.ts",
            "@repo/billing/logic/itemsModel",
            "packages/calendar/src/logic/itemsModel.ts",
        ));
        assert!(!js_ts_specifier_matches_target(
            "packages/billing/src/__tests__/index.test.ts",
            "@repo/billing/scheduler",
            "packages/calendar/src/scheduler/index.ts",
        ));

        // Syntactic matching only: package scoping is applied by the index.
        assert!(js_ts_specifier_matches_target(
            "apps/web/src/__tests__/a.test.ts",
            "@helpers/time",
            "web/shared/time.ts",
        ));
        assert!(!js_ts_specifier_matches_target(
            "apps/web/src/__tests__/a.test.ts",
            "@/legacy/time",
            "src/utils/time.ts",
        ));
    }

    #[test]
    fn js_ts_partial_mock_requires_a_call_of_the_unshadowed_parameter_or_spy_option() {
        let (refs, _) = extract_js_ts_module_refs_and_exports(
            "sample.test.ts",
            "vi.mock(\"./called\", async (orig) => ({ ...(await orig()) }));\n\
             vi.mock(\"./shadowed\", (importOriginal) => ({ f: (importOriginal: number) => String(importOriginal) }));\n\
             vi.mock(\"./touched\", (importOriginal) => { expect(importOriginal).toBeTypeOf(\"function\"); return {}; });\n\
             vi.mock(\"./nested-shadow\", (orig) => ({ g: function (orig: () => void) { return orig(); } }));\n\
             vi.mock(\"./spy\", { spy: true });\n\
             vi.mock(import(\"./spy-import\"), { spy: true });\n\
             vi.mock(\"./spy-false\", { spy: false });\n\
             vi.mock(\"./passed\", async (io) => ({ ...(await loadActual(io)) }));\n\
             vi.mock(\"./stored\", (io) => ({ keep: { io } }));\n",
        );
        assert_eq!(
            refs.mocked_modules,
            vec![
                "./called",
                "./shadowed",
                "./touched",
                "./nested-shadow",
                "./spy",
                "./spy-import",
                "./spy-false",
                "./passed",
                "./stored"
            ]
        );
        assert_eq!(
            refs.actual_imports,
            vec!["./called", "./spy", "./spy-import", "./passed"]
        );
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
    fn js_ts_ast_malformed_syntax_returns_empty_without_panicking() {
        let broken = "import { from {{{ => export default ((( ???";
        let analyzed = analyze_js_ts_source("broken.tsx", broken);
        assert!(analyzed.refs.runtime_imports.is_empty());
        assert!(analyzed.refs.reexports.is_empty());
        assert!(analyzed.refs.mocked_modules.is_empty());
        assert!(analyzed.exported_symbols.is_empty());
    }

    #[test]
    fn npm_range_admits_reads_npm_syntax_and_refuses_to_guess() {
        for (range, version, expected) in [
            ("^1.2.0", "1.4.0", Some(true)),
            ("^1.2.0", "2.0.0", Some(false)),
            ("~1.2.3", "1.2.9", Some(true)),
            ("~1.2.3", "1.3.0", Some(false)),
            ("1.2.3", "1.2.3", Some(true)),
            ("1.2.3", "1.2.4", Some(false)),
            ("1.2", "1.2.7", Some(true)),
            ("1.x", "1.9.0", Some(true)),
            ("1.x", "2.0.0", Some(false)),
            (">=1.0.0 <2", "1.5.0", Some(true)),
            (">=1.0.0 <2", "2.1.0", Some(false)),
            ("^0.2.0 || ^1.0.0", "1.1.0", Some(true)),
            ("^0.2.0 || ^1.0.0", "3.0.0", Some(false)),
            ("*", "9.9.9", Some(true)),
            ("", "0.1.0", Some(true)),
            ("github:acme/clock", "1.0.0", Some(false)),
            ("https://example.com/clock.tgz", "1.0.0", Some(false)),
            ("latest", "1.0.0", None),
            ("npm:other@^1", "1.0.0", None),
            ("1.0.0 - 2.0.0", "1.5.0", None),
            ("^1.0.0", "not-a-version", None),
            ("^2.0.0 || latest", "1.0.0", None),
        ] {
            assert_eq!(
                npm_range_admits(range, Some(version)),
                expected,
                "{range} admits {version}"
            );
        }
        // A wildcard admits a package without a `version`; nothing else does.
        assert_eq!(npm_range_admits("*", None), Some(true));
        assert_eq!(npm_range_admits("^1.0.0", None), None);
        assert_eq!(npm_range_admits("github:acme/clock", None), Some(false));

        for (glob, path, expected) in [
            ("packages/*", "packages/clock", true),
            ("packages/*", "packages/clock/sub", false),
            ("packages/**", "packages/clock/sub", true),
            ("apps/web-*", "apps/web-admin", true),
            ("apps/web-*", "apps/api", false),
            ("libs/clock", "libs/clock", true),
        ] {
            assert_eq!(
                js_ts_workspace_glob_matches(glob, path),
                expected,
                "{glob} ~ {path}"
            );
        }
    }

    #[test]
    fn workspace_glob_matching_stays_polynomial_on_pathological_patterns() {
        let start = std::time::Instant::now();
        let deep_path = vec!["a"; 60].join("/");
        let long_segment = "a".repeat(64);
        for (glob, path) in [
            (format!("{}b", "*a".repeat(30)), long_segment.clone()),
            (
                format!("packages/{}b", "*a".repeat(30)),
                format!("packages/{long_segment}"),
            ),
            (format!("{}b", "**/".repeat(40)), deep_path.clone()),
            (
                format!("{}/b", vec!["**/*a*"; 30].join("/")),
                deep_path.clone(),
            ),
        ] {
            assert!(!js_ts_workspace_glob_matches(&glob, &path), "{glob}");
        }
        assert!(
            start.elapsed() < std::time::Duration::from_millis(250),
            "{:?}",
            start.elapsed()
        );
        // Oversized globs are ignored, not matched.
        assert!(!js_ts_workspace_glob_matches(
            &format!("{}*", "x".repeat(600)),
            "x"
        ));
        // Wildcards still work.
        assert!(js_ts_workspace_glob_matches(
            "**/b",
            &format!("{deep_path}/b")
        ));
        assert!(js_ts_workspace_glob_matches("*a*a*b", "xaayab"));
        assert!(!js_ts_workspace_glob_matches("*a*a*b", "xab"));
        // An oversized npm range is unreadable, not parsed.
        assert_eq!(npm_range_admits(&"1.0.0 ".repeat(400), Some("1.0.0")), None);
    }
}
