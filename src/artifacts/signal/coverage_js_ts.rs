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
    ExportSpecifier, Expression, IdentifierReference, ImportDeclaration,
    ImportDeclarationSpecifier, ImportExpression, ImportSpecifier, JSXIdentifier,
    ObjectPropertyKind, StaticMemberExpression, TSImportEqualsDeclaration, TSImportType,
    TSInterfaceDeclaration, TSModuleDeclarationName, TSModuleReference, TSType,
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

fn is_local_js_ts_specifier(spec: &str) -> bool {
    is_relative_js_ts_specifier(spec) || spec.starts_with("@/") || spec.starts_with("~/")
}

fn local_specifier_stem(spec: &str) -> Option<&str> {
    if spec.is_empty() || spec.contains('?') || spec.contains('#') {
        return None;
    }
    let trimmed = spec.trim_end_matches('/');
    let last = trimmed.rsplit('/').next()?;
    if last.is_empty() || last == "." || last == ".." {
        return None;
    }
    Some(strip_js_ts_extension(last).map_or(last, |(stem, _)| stem))
}

fn shares_app_tree_prefix(source_path: &str, test_path: &str) -> bool {
    let mut src_segs = source_path.split('/');
    let mut test_segs = test_path.split('/');
    match (
        src_segs.next(),
        src_segs.next(),
        test_segs.next(),
        test_segs.next(),
    ) {
        (Some(s1), Some(s2), Some(t1), Some(t2)) => s1 == t1 && s2 == t2,
        _ => false,
    }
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

fn alias_candidate_matches(
    candidate: &str,
    subpath_without_ext: &str,
    scoped_pkg: Option<&str>,
) -> bool {
    let prefix = if candidate == subpath_without_ext {
        ""
    } else if let Some(prefix) = candidate.strip_suffix(subpath_without_ext)
        && prefix.ends_with('/')
    {
        prefix
    } else {
        return false;
    };

    // Scoped package aliases (`@scope/pkg/a/b`) always require `pkg` to appear
    // as a path component owning the subpath regardless of subpath depth.
    if let Some(pkg) = scoped_pkg {
        return prefix.split('/').any(|seg| seg == pkg);
    }

    subpath_without_ext.contains('/')
        || prefix.is_empty()
        || prefix == "src/"
        || prefix.ends_with("/src/")
}

fn js_ts_alias_specifier_matches_target(
    spec: &str,
    target_without_ext: &str,
    target_ext: &str,
) -> bool {
    if !spec.contains('/') || spec.contains("..") {
        return false;
    }

    let (raw_subpath, scoped_pkg): (&str, Option<&str>) =
        if let Some(rest) = spec.strip_prefix("@/").or_else(|| spec.strip_prefix("~/")) {
            (rest, None)
        } else if let Some(after_at) = spec.strip_prefix('@') {
            let mut segments = after_at.splitn(3, '/');
            let scope = segments.next().unwrap_or("");
            let pkg = segments.next().unwrap_or("");
            let subpath = segments.next().unwrap_or("");
            if scope.is_empty() || pkg.is_empty() || subpath.is_empty() {
                return false;
            }
            (subpath, Some(pkg))
        } else {
            (spec, None)
        };

    let raw_subpath = raw_subpath.trim_matches('/');
    if raw_subpath.is_empty() {
        return false;
    }

    let (subpath_without_ext, had_explicit_ext) =
        if let Some((stem, spec_ext)) = strip_js_ts_extension(raw_subpath) {
            if !js_ts_extensions_match_nodenext(spec_ext, target_ext) {
                return false;
            }
            (stem, true)
        } else {
            (raw_subpath, false)
        };

    if subpath_without_ext.is_empty() {
        return false;
    }

    if alias_candidate_matches(target_without_ext, subpath_without_ext, scoped_pkg) {
        return true;
    }

    !had_explicit_ext
        && target_dir_if_index(target_without_ext).is_some_and(|dir| {
            !dir.is_empty() && alias_candidate_matches(dir, subpath_without_ext, scoped_pkg)
        })
}

pub(super) fn js_ts_specifier_matches_target(
    importer_path: &str,
    spec: &str,
    target_path: &str,
) -> bool {
    if spec.is_empty() || spec.contains('?') || spec.contains('#') {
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
        js_ts_alias_specifier_matches_target(spec, target_without_ext, target_ext)
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct JsTsModuleRefs {
    pub(super) runtime_imports: Vec<String>,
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
    pub(super) fn from_test_contents(test_contents: &HashMap<String, String>) -> Self {
        let mut files = HashMap::new();
        for (path, content) in test_contents {
            if is_js_ts_file(path) {
                files.insert(path.clone(), Some(analyze_js_ts_source(path, content)));
            }
        }
        Self { files }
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
                if let Some(spec) = extract_static_string(first_expr) {
                    self.refs.mocked_modules.push(spec);
                    walk::walk_call_expression(self, it);
                    return;
                }
                if let Expression::ImportExpression(imp) = first_expr.without_parentheses() {
                    if let Some(spec) = extract_static_string(&imp.source) {
                        self.refs.mocked_modules.push(spec);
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

fn is_js_ts_target_mocked(
    importer_path: &str,
    refs: &JsTsModuleRefs,
    target_path: &str,
    allow_actual_override: bool,
) -> bool {
    let mocked = refs
        .mocked_modules
        .iter()
        .any(|spec| js_ts_specifier_matches_target(importer_path, spec, target_path));
    mocked
        && !(allow_actual_override
            && refs
                .actual_imports
                .iter()
                .any(|spec| js_ts_specifier_matches_target(importer_path, spec, target_path)))
}

fn is_js_ts_target_mocked_directly_or_via_barrel(
    importer_path: &str,
    refs: &JsTsModuleRefs,
    target_path: &str,
    allow_actual_override: bool,
    cache: &mut JsTsAnalysisCache,
    read_file: &dyn Fn(&str) -> Option<String>,
) -> bool {
    if is_js_ts_target_mocked(importer_path, refs, target_path, allow_actual_override) {
        return true;
    }
    for mock_spec in &refs.mocked_modules {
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
                        || js_ts_specifier_matches_target(importer_path, actual_spec, &barrel_path)
                })
            {
                continue;
            }
            return true;
        }
    }
    false
}

/// Decide whether a Strategy 3 (`KeywordOverlap`) `Low`-tier JS/TS filename match
/// should be vetoed when `matched_test_path` is readable and has no direct/barrel
/// link to `src_path`.
///
/// Preserves E2E browser specs (e.g. `e2e/vista_calendar_time.spec.ts` driving
/// Playwright/Cypress with zero local imports), while vetoing:
/// - tests importing a conflicting local module with the same stem as `src_path`,
/// - tests living in a unit-test `__tests__/` directory,
/// - tests in `src/` or the same app tree (outside E2E directories) that import
///   other local modules.
pub(super) fn should_veto_js_ts_keyword_low_match(
    src_path: &str,
    matched_test_path: &str,
    test_refs: &JsTsModuleRefs,
) -> bool {
    let src_stem = Path::new(src_path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let local_imports: Vec<&str> = test_refs
        .runtime_imports
        .iter()
        .map(String::as_str)
        .filter(|spec| is_local_js_ts_specifier(spec))
        .collect();

    let imports_conflicting_same_stem = !src_stem.is_empty()
        && local_imports.iter().any(|spec| {
            !js_ts_specifier_matches_target(matched_test_path, spec, src_path)
                && local_specifier_stem(spec).is_some_and(|stem| stem == src_stem)
        });
    if imports_conflicting_same_stem {
        return true;
    }

    if matched_test_path.split('/').any(|seg| seg == "__tests__") {
        return true;
    }

    let is_e2e_dir = matched_test_path.split('/').any(|seg| {
        matches!(
            seg.to_ascii_lowercase().as_str(),
            "e2e" | "cypress" | "playwright"
        )
    });
    let in_unit_tree = !is_e2e_dir
        && (matched_test_path.starts_with("src/")
            || matched_test_path.contains("/src/")
            || shares_app_tree_prefix(src_path, matched_test_path));

    in_unit_tree && !local_imports.is_empty()
}

/// Find a changed JS/TS test that directly runtime-imports `source.path` or
/// imports it through a 1-hop barrel (`index.{ts,tsx,js,jsx,mts,cts,mjs,cjs}`).
/// Prefers a test whose stem matches `source.path` over incidental importers.
pub(super) fn find_js_ts_direct_or_barrel_test<'a>(
    source: &FileChange,
    test_files: &[&'a FileChange],
    cache: &mut JsTsAnalysisCache,
    read_file: &dyn Fn(&str) -> Option<String>,
) -> Option<&'a FileChange> {
    let src_stem = Path::new(&source.path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let mut fallback: Option<&'a FileChange> = None;

    for test in test_files {
        if !is_js_ts_file(&test.path) {
            continue;
        }
        let Some(test_refs) = cache.get(&test.path).map(|a| a.refs.clone()) else {
            continue;
        };

        if is_js_ts_target_mocked_directly_or_via_barrel(
            &test.path,
            &test_refs,
            &source.path,
            true,
            cache,
            read_file,
        ) {
            continue;
        }

        let direct_match = test_refs
            .runtime_imports
            .iter()
            .any(|spec| js_ts_specifier_matches_target(&test.path, spec, &source.path));

        let barrel_match = !direct_match
            && test_refs.runtime_imports.iter().any(|spec| {
                let Some(barrel_path) =
                    resolve_existing_relative_js_ts_file(&test.path, spec, cache, read_file)
                else {
                    return false;
                };
                if !is_js_ts_barrel_path(&barrel_path) {
                    return false;
                }
                if is_js_ts_target_mocked(&test.path, &test_refs, &barrel_path, true) {
                    return false;
                }
                cache.get(&barrel_path).is_some_and(|barrel| {
                    barrel.refs.reexports.iter().any(|re_spec| {
                        js_ts_specifier_matches_target(&barrel_path, re_spec, &source.path)
                    })
                })
            });

        if direct_match || barrel_match {
            if !src_stem.is_empty() && stripped_test_stem(&test.path) == src_stem {
                return Some(test);
            }
            if fallback.is_none() {
                fallback = Some(test);
            }
        }
    }

    fallback
}

/// Strict, zero-fan-out 1-hop indirect JS/TS link (`CoverageMatchTier::Low`):
/// matches ONLY when ALL of the following hold:
/// (a) `test` directly runtime-imports `intermediate` (path-resolved, not mocked),
/// (b) `intermediate` directly runtime-imports `source` (path-resolved, not mocked),
/// (c) neither `test` nor `intermediate` mocks `source` (directly or via barrel),
/// (d) `test` references at least one non-generic exported runtime identifier from
///     `source` in runtime AST positions (identifier len >= 4).
pub(super) fn find_js_ts_indirect_test<'a>(
    source: &FileChange,
    test_files: &[&'a FileChange],
    cache: &mut JsTsAnalysisCache,
    read_file: &dyn Fn(&str) -> Option<String>,
) -> Option<&'a FileChange> {
    if !cache.ensure_loaded(&source.path, read_file) {
        return None;
    }
    let exported_symbols = cache
        .get(&source.path)
        .map(|a| a.exported_symbols.clone())
        .unwrap_or_default();
    if exported_symbols.is_empty() {
        return None;
    }

    let src_stem = Path::new(&source.path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let mut fallback: Option<&'a FileChange> = None;

    for test in test_files {
        if !is_js_ts_file(&test.path) {
            continue;
        }
        let Some((test_refs, references_exported_symbol)) = cache.get(&test.path).map(|a| {
            let has_sym = exported_symbols
                .iter()
                .any(|sym| a.code_idents.contains(sym));
            (a.refs.clone(), has_sym)
        }) else {
            continue;
        };

        // (d) test must reference a non-generic exported runtime identifier from `source`
        if !references_exported_symbol {
            continue;
        }

        // (c) test must NOT mock `source` (directly or via barrel)
        if is_js_ts_target_mocked_directly_or_via_barrel(
            &test.path,
            &test_refs,
            &source.path,
            false,
            cache,
            read_file,
        ) {
            continue;
        }

        // (a) & (b) test -> intermediate -> source (strictly 1 hop, neither link mocked)
        let links_via_intermediate = test_refs.runtime_imports.iter().any(|spec| {
            let Some(intermediate_path) =
                resolve_existing_relative_js_ts_file(&test.path, spec, cache, read_file)
            else {
                return false;
            };
            if intermediate_path == source.path {
                return false;
            }
            if is_js_ts_target_mocked_directly_or_via_barrel(
                &test.path,
                &test_refs,
                &intermediate_path,
                true,
                cache,
                read_file,
            ) {
                return false;
            }
            let Some(intermediate_refs) = cache.get(&intermediate_path).map(|a| a.refs.clone())
            else {
                return false;
            };
            if is_js_ts_target_mocked_directly_or_via_barrel(
                &intermediate_path,
                &intermediate_refs,
                &source.path,
                false,
                cache,
                read_file,
            ) {
                return false;
            }
            intermediate_refs.runtime_imports.iter().any(|int_spec| {
                js_ts_specifier_matches_target(&intermediate_path, int_spec, &source.path)
            })
        });

        if links_via_intermediate {
            if !src_stem.is_empty() && stripped_test_stem(&test.path) == src_stem {
                return Some(test);
            }
            if fallback.is_none() {
                fallback = Some(test);
            }
        }
    }

    fallback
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
            "apps/desktop/src/vista-calendar/__tests__/index.test.ts",
            "..",
            "apps/desktop/src/vista-calendar/index.ts",
        ));
        assert!(js_ts_specifier_matches_target(
            "apps/desktop/src/vista-calendar/index.test.ts",
            ".",
            "apps/desktop/src/vista-calendar/index.ts",
        ));
        assert!(js_ts_specifier_matches_target(
            "index.test.ts",
            ".",
            "index.ts",
        ));
        assert!(js_ts_specifier_matches_target(
            "apps/desktop/src/vista-calendar-ui/consumer.test.tsx",
            "../vista-calendar",
            "apps/desktop/src/vista-calendar/index.ts",
        ));
        assert!(js_ts_specifier_matches_target(
            "apps/desktop/src/vista-calendar-ui/consumer.test.tsx",
            "@/vista-calendar",
            "apps/desktop/src/vista-calendar/index.ts",
        ));
        // Explicit file extension must NOT match directory index.ts
        assert!(!js_ts_specifier_matches_target(
            "apps/desktop/src/vista-calendar-ui/consumer.test.tsx",
            "../vista-calendar.ts",
            "apps/desktop/src/vista-calendar/index.ts",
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
            "packages/billing/src/__tests__/tasksModel.test.ts",
            "@repo/billing/logic/tasksModel",
            "packages/calendar/src/logic/tasksModel.ts",
        ));
        assert!(js_ts_specifier_matches_target(
            "packages/web/src/__tests__/tasksModel.test.ts",
            "@repo/calendar/logic/tasksModel",
            "packages/calendar/src/logic/tasksModel.ts",
        ));
        assert!(!js_ts_specifier_matches_target(
            "packages/billing/src/__tests__/index.test.ts",
            "@repo/billing/vista-calendar",
            "packages/calendar/src/vista-calendar/index.ts",
        ));
        assert!(js_ts_specifier_matches_target(
            "packages/web/src/__tests__/index.test.ts",
            "@repo/calendar/vista-calendar",
            "packages/calendar/src/vista-calendar/index.ts",
        ));
    }

    #[test]
    fn js_ts_ast_extracts_semicolon_free_default_const_enum_and_cjs_without_arg_leakage() {
        let esm = "export default submitRodoConsent\nexport const x = 1\nexport const enum Mode { Fast, Slow }\n";
        let (_, esm_exports) = extract_js_ts_module_refs_and_exports("consent.ts", esm);
        assert!(
            esm_exports.contains(&"submitRodoConsent".to_string()),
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
    fn js_ts_keyword_low_veto_preserves_e2e_and_vetoes_conflicting_or_unit_tree_tests() {
        let src = "apps/desktop/src/vista_calendar/time.ts";

        // E2E Playwright spec with zero local imports -> preserved
        let e2e_refs = JsTsModuleRefs {
            runtime_imports: vec!["@playwright/test".to_string()],
            ..Default::default()
        };
        assert!(!should_veto_js_ts_keyword_low_match(
            src,
            "e2e/vista_calendar_time.spec.ts",
            &e2e_refs
        ));

        // Conflicting same-stem local import -> vetoed
        let conflicting_refs = JsTsModuleRefs {
            runtime_imports: vec!["../other-module/time".to_string()],
            ..Default::default()
        };
        assert!(should_veto_js_ts_keyword_low_match(
            src,
            "tests/vista_calendar_time.test.ts",
            &conflicting_refs
        ));

        // Unrelated `__tests__/` unit directory -> vetoed
        assert!(should_veto_js_ts_keyword_low_match(
            src,
            "apps/desktop/src/other-module/__tests__/vista_calendar_time.test.ts",
            &e2e_refs
        ));

        // Same app `src/` tree importing a different local module -> vetoed
        let other_local_refs = JsTsModuleRefs {
            runtime_imports: vec!["./unrelatedHelper".to_string()],
            ..Default::default()
        };
        assert!(should_veto_js_ts_keyword_low_match(
            src,
            "apps/desktop/src/other-module/vista_calendar_time.test.ts",
            &other_local_refs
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
