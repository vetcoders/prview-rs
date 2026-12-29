//! AST-backed TypeScript / TSX / JavaScript public-API header reconstruction
//! and call-compatibility analysis.
//!
//! Uses `oxc_parser` (already in the dependency graph) to parse reconstructed
//! single-line and multi-line exported JS/TS declarations, distinguish
//! backwards-compatible extensions (optional trailing parameters, defaulted or
//! optional destructured component props, equivalent arrow ↔ `async function`
//! refactors) from breaking API changes, and track same-file / same-patch
//! `Props` interface/type definitions.

use super::common::{
    JsLexKind, JsTsExport, LegacyPatchHeader, LegacyPatchSides, ReviewFileCategory,
    classify_review_file, compact_js, is_js_identifier_char, is_js_ts_export_line, is_js_ts_path,
    js_arrow_end, js_function_has_body, js_initializers, js_lex, js_next_declarator, js_ts_export,
    js_ts_export_is_nested, strip_js_function_body, strip_js_keyword, strip_js_modifiers,
    strip_js_trailing_comments,
};
use oxc_allocator::Allocator;
use oxc_ast::ast::{
    BindingPattern, Declaration, ExportDefaultDeclarationKind, Expression, FormalParameter,
    FormalParameters, Function, FunctionBody, ImportDeclarationSpecifier, ObjectPattern,
    PropertyKey, Statement, TSInterfaceBody, TSSignature, TSType, TSTypeName,
    TSTypeParameterInstantiation, UnaryOperator, VariableDeclarationKind,
};
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType, Span};
use std::collections::{BTreeMap, HashMap};

/// Maximum continuation lines a single JS/TS export header or Props type block
/// may absorb within one diff hunk.
const MAX_JS_TS_CONTINUATION_LINES: usize = 48;

/// Maximum continuation lines a multi-line JS/TS `import` statement may absorb.
const MAX_JS_TS_IMPORT_LINES: usize = 16;

/// Which promise-producing bindings are proven safe to infer on one side of a
/// file. `invoke` is trusted only when explicitly imported from Tauri; global
/// `fetch` and `Promise` are trusted unless shadowed by an import or top-level
/// binding.
#[derive(Debug, Clone, Default)]
pub(super) struct PromiseProducerScope {
    invoke_from_tauri: bool,
    invoke_shadowed: bool,
    fetch_shadowed: bool,
    promise_shadowed: bool,
}

impl PromiseProducerScope {
    fn shadow(&mut self, name: &str) {
        match name {
            "invoke" => self.invoke_shadowed = true,
            "fetch" => self.fetch_shadowed = true,
            "Promise" => self.promise_shadowed = true,
            _ => {}
        }
    }

    fn allows_invoke(&self) -> bool {
        self.invoke_from_tauri && !self.invoke_shadowed
    }

    fn allows_fetch(&self) -> bool {
        !self.fetch_shadowed
    }

    fn allows_promise(&self) -> bool {
        !self.promise_shadowed
    }
}

/// Per-file before/after import and top-level binding visibility collected from
/// a unified patch.
#[derive(Debug, Clone, Default)]
pub(super) struct PromiseProducerContext {
    before_by_file: HashMap<String, PromiseProducerScope>,
    after_by_file: HashMap<String, PromiseProducerScope>,
}

impl PromiseProducerContext {
    fn before_mut(&mut self, file: &str) -> &mut PromiseProducerScope {
        self.before_by_file.entry(file.to_owned()).or_default()
    }

    fn after_mut(&mut self, file: &str) -> &mut PromiseProducerScope {
        self.after_by_file.entry(file.to_owned()).or_default()
    }

    fn pair(&self, file: &str) -> (&PromiseProducerScope, &PromiseProducerScope) {
        static DEFAULT_SCOPE: PromiseProducerScope = PromiseProducerScope {
            invoke_from_tauri: false,
            invoke_shadowed: false,
            fetch_shadowed: false,
            promise_shadowed: false,
        };
        (
            self.before_by_file.get(file).unwrap_or(&DEFAULT_SCOPE),
            self.after_by_file.get(file).unwrap_or(&DEFAULT_SCOPE),
        )
    }
}

#[derive(Debug, Clone)]
struct PendingJsImport {
    file: String,
    raw_source: String,
    lines: usize,
}

fn feed_import_line(
    pending: &mut Option<PendingJsImport>,
    file: &str,
    content: &str,
    trimmed: &str,
    scope: &mut PromiseProducerScope,
) {
    if let Some(open) = pending.as_mut() {
        open.raw_source.push('\n');
        open.raw_source.push_str(content);
        open.lines += 1;
        if parsed_single_import(&open.file, &open.raw_source, scope)
            || trimmed.ends_with(';')
            || open.lines >= MAX_JS_TS_IMPORT_LINES
        {
            pending.take();
        }
        return;
    }
    if content.starts_with([' ', '\t'])
        || (!trimmed.starts_with("import ") && trimmed != "import")
        || trimmed.starts_with("import(")
    {
        return;
    }
    if !parsed_single_import(file, content, scope) && !trimmed.ends_with(';') {
        *pending = Some(PendingJsImport {
            file: file.to_owned(),
            raw_source: content.to_owned(),
            lines: 1,
        });
    }
}

fn parsed_single_import(file: &str, raw: &str, scope: &mut PromiseProducerScope) -> bool {
    let allocator = Allocator::default();
    let source_type = js_ts_source_type(file);
    let ret = Parser::new(&allocator, raw, source_type).parse();
    if ret.panicked || !ret.errors.is_empty() || ret.program.body.len() != 1 {
        return false;
    }
    let Statement::ImportDeclaration(decl) = &ret.program.body[0] else {
        return true;
    };
    if decl.import_kind.is_type() {
        return true;
    }
    let is_tauri_source = matches!(
        decl.source.value.as_str(),
        "@tauri-apps/api/core" | "@tauri-apps/api/tauri" | "@tauri-apps/api"
    );
    let Some(specifiers) = &decl.specifiers else {
        return true;
    };
    for specifier in specifiers {
        match specifier {
            ImportDeclarationSpecifier::ImportSpecifier(spec) => {
                if spec.import_kind.is_type() {
                    continue;
                }
                let local_name = spec.local.name.as_str();
                if local_name == "invoke" {
                    if is_tauri_source && spec.imported.name().as_str() == "invoke" {
                        scope.invoke_from_tauri = true;
                    } else {
                        scope.invoke_shadowed = true;
                    }
                } else {
                    scope.shadow(local_name);
                }
            }
            ImportDeclarationSpecifier::ImportDefaultSpecifier(spec) => {
                scope.shadow(spec.local.name.as_str());
            }
            ImportDeclarationSpecifier::ImportNamespaceSpecifier(spec) => {
                scope.shadow(spec.local.name.as_str());
            }
        }
    }
    true
}

fn record_top_level_binding_for_scope(file: &str, raw: &str, scope: &mut PromiseProducerScope) {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("//")
        || trimmed.starts_with("/*")
        || trimmed.starts_with('*')
        || !["invoke", "fetch", "Promise"]
            .iter()
            .any(|name| trimmed.contains(*name))
    {
        return;
    }
    let stripped = strip_js_keyword(trimmed, "export").unwrap_or(trimmed);
    let stripped = strip_js_modifiers(stripped, &["default", "declare", "async"]);
    let after_kw = strip_js_keyword(stripped, "const")
        .or_else(|| strip_js_keyword(stripped, "let"))
        .or_else(|| strip_js_keyword(stripped, "var"))
        .or_else(|| strip_js_keyword(stripped, "function"))
        .or_else(|| strip_js_keyword(stripped, "class"));
    let Some(after_kw) = after_kw else {
        return;
    };
    let candidate = if trimmed.ends_with('{') {
        format!("{trimmed} }}")
    } else {
        trimmed.to_owned()
    };
    let allocator = Allocator::default();
    let source_type = js_ts_source_type(file);
    let ret = Parser::new(&allocator, &candidate, source_type).parse();
    if !ret.panicked && ret.errors.is_empty() {
        for stmt in &ret.program.body {
            match stmt {
                Statement::ExportNamedDeclaration(export) if !export.export_kind.is_type() => {
                    if let Some(decl) = export.declaration.as_ref() {
                        match decl {
                            Declaration::VariableDeclaration(var) => {
                                for declarator in &var.declarations {
                                    for id in declarator.id.get_binding_identifiers() {
                                        scope.shadow(id.name.as_str());
                                    }
                                }
                            }
                            Declaration::FunctionDeclaration(func) => {
                                if let Some(id) = &func.id {
                                    scope.shadow(id.name.as_str());
                                }
                            }
                            Declaration::ClassDeclaration(class) => {
                                if let Some(id) = &class.id {
                                    scope.shadow(id.name.as_str());
                                }
                            }
                            _ => {}
                        }
                    }
                }
                Statement::ExportDefaultDeclaration(export) => match &export.declaration {
                    ExportDefaultDeclarationKind::FunctionDeclaration(func) => {
                        if let Some(id) = &func.id {
                            scope.shadow(id.name.as_str());
                        }
                    }
                    ExportDefaultDeclarationKind::ClassDeclaration(class) => {
                        if let Some(id) = &class.id {
                            scope.shadow(id.name.as_str());
                        }
                    }
                    _ => {}
                },
                Statement::VariableDeclaration(var) => {
                    for declarator in &var.declarations {
                        for id in declarator.id.get_binding_identifiers() {
                            scope.shadow(id.name.as_str());
                        }
                    }
                }
                Statement::FunctionDeclaration(func) => {
                    if let Some(id) = &func.id {
                        scope.shadow(id.name.as_str());
                    }
                }
                Statement::ClassDeclaration(class) => {
                    if let Some(id) = &class.id {
                        scope.shadow(id.name.as_str());
                    }
                }
                _ => {}
            }
        }
    } else {
        let ident_end = after_kw
            .find(|ch: char| !is_js_identifier_char(ch))
            .unwrap_or(after_kw.len());
        let name = &after_kw[..ident_end];
        if is_promise_producer_name(name) {
            scope.shadow(name);
        }
    }
}

/// One exported JS/TS declaration collected from one side of a unified diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct JsTsCollectedExport {
    pub(super) file: String,
    /// Human-readable single-line display form (trimmed line for single-line
    /// exports; trimmed continuation lines joined with spaces for multi-line
    /// declarations).
    pub(super) display_text: String,
    /// Raw lines joined with `'\n'` so `//` comments remain terminated at
    /// physical line breaks when parsed by `oxc_parser` or `js_lex`.
    pub(super) raw_source: String,
    pub(super) nested: bool,
}

/// Property or method member extracted from a TS interface / object type literal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ObjectTypeMember {
    pub(super) name: String,
    pub(super) optional: bool,
    pub(super) readonly: bool,
    pub(super) canonical_type: String,
}

/// Before/after property snapshot for a named `interface` or `type = { ... }`
/// observed in the reviewed patch.
#[derive(Debug, Clone, Default)]
pub(super) struct PropsTypeDelta {
    pub(super) before_members: BTreeMap<String, ObjectTypeMember>,
    pub(super) after_members: BTreeMap<String, ObjectTypeMember>,
    pub(super) before_has_non_property: bool,
    pub(super) after_has_non_property: bool,
    pub(super) modified: bool,
}

impl PropsTypeDelta {
    fn merge(&mut self, other: PropsTypeDelta) {
        self.before_members.extend(other.before_members);
        self.after_members.extend(other.after_members);
        self.before_has_non_property |= other.before_has_non_property;
        self.after_has_non_property |= other.after_has_non_property;
        self.modified |= other.modified;
    }

    /// True if all observed changes to this Props type are backwards-compatible
    /// for callers passing an object of this type (no existing property removed,
    /// mutated incompatibly, or tightened from optional to required; every
    /// newly added property is optional).
    fn is_compatible_for_callers(&self) -> bool {
        if !self.modified {
            return true;
        }
        if self.before_has_non_property || self.after_has_non_property {
            return false;
        }
        for (name, before) in &self.before_members {
            let Some(after) = self.after_members.get(name) else {
                return false;
            };
            if before.canonical_type != after.canonical_type
                || before.readonly != after.readonly
                || (before.optional && !after.optional)
            {
                return false;
            }
        }
        for (name, after) in &self.after_members {
            if !self.before_members.contains_key(name) && !after.optional {
                return false;
            }
        }
        true
    }
}

/// Collected `interface` / object `type` definitions across files in a patch.
#[derive(Debug, Clone, Default)]
pub(super) struct PropsTypeContext {
    by_file: HashMap<(String, String), PropsTypeDelta>,
}

impl PropsTypeContext {
    pub(super) fn merge(&mut self, other: PropsTypeContext) {
        for (key, delta) in other.by_file {
            self.by_file
                .entry(key)
                .and_modify(|existing| existing.merge(delta.clone()))
                .or_insert(delta);
        }
    }

    fn record(&mut self, file: &str, name: &str, delta: PropsTypeDelta) {
        let key = (file.to_owned(), name.to_owned());
        self.by_file
            .entry(key)
            .and_modify(|existing| existing.merge(delta.clone()))
            .or_insert(delta);
    }

    /// Look up `type_name` in `file`, falling back to a unique match across
    /// other files in the same patch (e.g., `types.ts` imported by `Comp.tsx`).
    fn get(&self, file: &str, type_name: &str) -> Option<&PropsTypeDelta> {
        if let Some(local) = self.by_file.get(&(file.to_owned(), type_name.to_owned())) {
            return Some(local);
        }
        let mut cross_file = self
            .by_file
            .iter()
            .filter(|((_, name), _)| name == type_name)
            .map(|(_, delta)| delta);
        let first = cross_file.next()?;
        if cross_file.next().is_some() {
            return None;
        }
        Some(first)
    }
}

/// Result of scanning a unified diff patch for JS/TS exports and Props context.
#[derive(Debug, Default)]
pub(super) struct JsTsPatchData {
    pub(super) removed_exports: Vec<JsTsCollectedExport>,
    pub(super) added_exports: Vec<JsTsCollectedExport>,
    pub(super) props_context: PropsTypeContext,
    pub(super) promise_context: PromiseProducerContext,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExportAccumKind {
    Function,
    ArrowBinding,
    ObjectType,
}

#[derive(Debug, Clone)]
struct PendingJsExport {
    file: String,
    kind: ExportAccumKind,
    is_binding_arrow: bool,
    display_text: String,
    raw_source: String,
    lines: usize,
    completed: bool,
    awaiting_optional_tail: bool,
    function_body_started: bool,
    awaiting_expression_tail: bool,
}

impl PendingJsExport {
    fn new(file: &str, kind: ExportAccumKind, is_binding_arrow: bool, first_line: &str) -> Self {
        let trimmed = first_line.trim();
        let mut pending = Self {
            file: file.to_owned(),
            kind,
            is_binding_arrow,
            display_text: trimmed.to_owned(),
            raw_source: first_line.to_owned(),
            lines: 1,
            completed: false,
            awaiting_optional_tail: false,
            function_body_started: false,
            awaiting_expression_tail: false,
        };
        pending.update_completion();
        pending
    }

    fn push_line(&mut self, line: &str) {
        let trimmed = line.trim();
        if !trimmed.is_empty() && !self.function_body_started {
            if !self.display_text.ends_with('(') && !trimmed.starts_with(')') {
                self.display_text.push(' ');
            }
            self.display_text.push_str(trimmed);
        }
        self.raw_source.push('\n');
        self.raw_source.push_str(line);
        self.lines += 1;
        self.update_completion();
    }

    /// True if `next_line` should NOT be absorbed by this pending declaration
    /// and instead should force this declaration to finalize first.
    fn should_finalize_before(&self, next_trimmed: &str) -> bool {
        if self.completed {
            return true;
        }
        if self.awaiting_optional_tail {
            // After a balanced `export function f(...)` without `{` or `;`,
            // only a return-type continuation (`:`) or opening `{` belongs to
            // this header; anything else (such as the next ASI overload line)
            // starts a new statement.
            return !next_trimmed.starts_with('{') && !next_trimmed.starts_with(':');
        }
        if self.awaiting_expression_tail && !next_trimmed.is_empty() {
            // A balanced expression can still continue across a newline before
            // a member access, an operator, a call, or another declarator.
            let continues_expression = next_trimmed.starts_with([
                '.', '?', '(', '[', '<', '>', '+', '-', '*', '/', '%', '&', '|', '^', '=', '!',
                ',', ';', '`',
            ]) || ["as", "satisfies", "in", "instanceof"]
                .iter()
                .any(|keyword| strip_js_keyword(next_trimmed, keyword).is_some());
            return !continues_expression;
        }
        // A top-level `export ` inside an unclosed object-type or header means
        // the hunk truncated the earlier declaration before its closing token.
        is_js_ts_export_line(&self.file, next_trimmed)
    }

    fn update_completion(&mut self) {
        if self.lines >= MAX_JS_TS_CONTINUATION_LINES {
            self.completed = true;
            self.awaiting_optional_tail = false;
            return;
        }
        match self.kind {
            ExportAccumKind::Function => {
                let balance = delimiter_balance(&self.raw_source);
                let balanced = balance.paren == 0
                    && balance.brace == 0
                    && balance.bracket == 0
                    && balance.angle == 0;
                self.function_body_started |= js_function_has_body(&self.raw_source);
                if self.function_body_started {
                    self.completed = balance.brace == 0;
                    self.awaiting_optional_tail = false;
                    return;
                }
                let clean = strip_js_trailing_comments(&self.raw_source).trim_end();
                if balanced && clean.ends_with(';') {
                    self.completed = true;
                    self.awaiting_optional_tail = false;
                    return;
                }
                self.awaiting_optional_tail = balance.seen_paren && balanced;
            }
            ExportAccumKind::ArrowBinding => {
                let clean = strip_js_trailing_comments(&self.raw_source).trim_end();
                let balance = delimiter_balance(&self.raw_source);
                let balanced = balance.paren == 0 && balance.brace == 0 && balance.bracket == 0;
                self.completed = balanced && clean.ends_with(';');
                self.awaiting_expression_tail = !self.completed
                    && balanced
                    && js_arrow_end(&self.raw_source, self.is_binding_arrow).is_some()
                    && parse_callable_snippet(
                        &self.file,
                        &self.raw_source,
                        false,
                        &PromiseProducerScope::default(),
                    )
                    .is_some();
            }
            ExportAccumKind::ObjectType => {
                let balance = delimiter_balance(&self.raw_source);
                if balance.seen_brace && balance.brace == 0 {
                    self.completed = true;
                    self.awaiting_optional_tail = false;
                }
            }
        }
    }

    fn into_collected(self) -> JsTsCollectedExport {
        JsTsCollectedExport {
            file: self.file,
            display_text: self.display_text,
            raw_source: self.raw_source,
            nested: false,
        }
    }
}

/// Paired before/after accumulators for a multi-line export whose opening line
/// appeared as diff context (` `). Emitted only if at least one `-` or `+`
/// line modified the header.
struct PendingContextExportPair {
    before: PendingJsExport,
    after: PendingJsExport,
    had_diff: bool,
}

impl PendingContextExportPair {
    fn is_done(&self) -> bool {
        self.before.completed && self.after.completed
    }

    fn finalize(
        self,
        removed: &mut Vec<JsTsCollectedExport>,
        added: &mut Vec<JsTsCollectedExport>,
    ) {
        if self.had_diff {
            removed.push(self.before.into_collected());
            added.push(self.after.into_collected());
        }
    }
}

/// Stateful per-side tracker for a `interface Name { ... }` or `type Name = { ... }`
/// block within one diff hunk (exported or non-exported). Keeping one tracker per
/// side ensures interleaved `-`/`+` edits inside a replaced interface never drop
/// lines from either side.
struct SidePropsBlock {
    file: String,
    name: String,
    lines: Vec<String>,
    depth: i32,
    modified: bool,
    is_after: bool,
}

impl SidePropsBlock {
    fn from_opener(file: &str, name: String, line: &str, modified: bool, is_after: bool) -> Self {
        let mut block = Self {
            file: file.to_owned(),
            name,
            lines: Vec::new(),
            depth: 0,
            modified,
            is_after,
        };
        block.feed(line, modified);
        block
    }

    fn from_hunk_header(file: &str, name: String, is_after: bool) -> Self {
        Self {
            file: file.to_owned(),
            name,
            lines: Vec::new(),
            depth: 1,
            modified: false,
            is_after,
        }
    }

    fn feed(&mut self, line: &str, is_diff_line: bool) -> bool {
        if is_diff_line {
            self.modified = true;
        }
        self.lines.push(line.to_owned());
        self.depth += brace_delta(line);
        self.depth <= 0 || self.lines.len() >= MAX_JS_TS_CONTINUATION_LINES * 2
    }

    fn finalize(self, ctx: &mut PropsTypeContext) {
        let (members, has_non_prop) = parse_props_block_side(&self.file, &self.lines);
        if members.is_empty() && !has_non_prop {
            return;
        }
        let delta = if self.is_after {
            PropsTypeDelta {
                before_members: BTreeMap::new(),
                after_members: members,
                before_has_non_property: false,
                after_has_non_property: has_non_prop,
                modified: self.modified,
            }
        } else {
            PropsTypeDelta {
                before_members: members,
                after_members: BTreeMap::new(),
                before_has_non_property: has_non_prop,
                after_has_non_property: false,
                modified: self.modified,
            }
        };
        ctx.record(&self.file, &self.name, delta);
    }
}

/// Extract all JS/TS export declarations (including multi-line headers and
/// context-started headers modified inside their parameter list) and same-file
/// `interface`/`type` Props context from a unified Git patch.
pub(super) fn extract_js_ts_patch_data(
    patch: &str,
    scan_predicate: fn(&str) -> bool,
) -> JsTsPatchData {
    let mut data = JsTsPatchData::default();
    let mut sides = LegacyPatchSides::default();
    let mut scan_old = false;
    let mut scan_new = false;
    let mut collect_props_old = false;
    let mut collect_props_new = false;

    let mut pending_removed: Option<PendingJsExport> = None;
    let mut pending_added: Option<PendingJsExport> = None;
    let mut pending_ctx: Option<PendingContextExportPair> = None;
    let mut props_before: Option<SidePropsBlock> = None;
    let mut props_after: Option<SidePropsBlock> = None;
    let mut pending_import_old: Option<PendingJsImport> = None;
    let mut pending_import_new: Option<PendingJsImport> = None;

    let flush_all = |pending_removed: &mut Option<PendingJsExport>,
                     pending_added: &mut Option<PendingJsExport>,
                     pending_ctx: &mut Option<PendingContextExportPair>,
                     props_before: &mut Option<SidePropsBlock>,
                     props_after: &mut Option<SidePropsBlock>,
                     pending_import_old: &mut Option<PendingJsImport>,
                     pending_import_new: &mut Option<PendingJsImport>,
                     data: &mut JsTsPatchData| {
        if let Some(p) = pending_removed.take() {
            data.removed_exports.push(p.into_collected());
        }
        if let Some(p) = pending_added.take() {
            data.added_exports.push(p.into_collected());
        }
        if let Some(ctx_pair) = pending_ctx.take() {
            ctx_pair.finalize(&mut data.removed_exports, &mut data.added_exports);
        }
        if let Some(props) = props_before.take() {
            props.finalize(&mut data.props_context);
        }
        if let Some(props) = props_after.take() {
            props.finalize(&mut data.props_context);
        }
        if let Some(import) = pending_import_old.take() {
            parsed_single_import(
                &import.file,
                &import.raw_source,
                data.promise_context.before_mut(&import.file),
            );
        }
        if let Some(import) = pending_import_new.take() {
            parsed_single_import(
                &import.file,
                &import.raw_source,
                data.promise_context.after_mut(&import.file),
            );
        }
    };

    for line in patch.lines() {
        if let Some(header) = sides.read(line) {
            if header == LegacyPatchHeader::Section {
                flush_all(
                    &mut pending_removed,
                    &mut pending_added,
                    &mut pending_ctx,
                    &mut props_before,
                    &mut props_after,
                    &mut pending_import_old,
                    &mut pending_import_new,
                    &mut data,
                );
            }
            scan_old = !sides.copy && is_js_ts_path(&sides.old) && scan_predicate(&sides.old);
            scan_new = is_js_ts_path(&sides.new) && scan_predicate(&sides.new);
            collect_props_old = !sides.copy
                && is_js_ts_path(&sides.old)
                && classify_review_file(&sides.old) != ReviewFileCategory::Test;
            collect_props_new = is_js_ts_path(&sides.new)
                && classify_review_file(&sides.new) != ReviewFileCategory::Test;
            continue;
        }

        if !scan_old && !scan_new && !collect_props_old && !collect_props_new {
            continue;
        }

        if line.starts_with("@@") {
            flush_all(
                &mut pending_removed,
                &mut pending_added,
                &mut pending_ctx,
                &mut props_before,
                &mut props_after,
                &mut pending_import_old,
                &mut pending_import_new,
                &mut data,
            );
            // Seed Props block from hunk section header when a hunk edits inside
            // a long `interface FooProps {` or `type FooProps = {`.
            if collect_props_old
                && collect_props_new
                && sides.old == sides.new
                && let Some(section_tail) = hunk_section_header(line)
                && let Some(props_name) = parse_props_type_opener(section_tail)
            {
                props_before = Some(SidePropsBlock::from_hunk_header(
                    &sides.old,
                    props_name.clone(),
                    false,
                ));
                props_after = Some(SidePropsBlock::from_hunk_header(
                    &sides.new, props_name, true,
                ));
            }
            continue;
        }

        if line == "\\ No newline at end of file" {
            continue;
        }

        let removed_content = if line.starts_with("---") {
            None
        } else {
            line.strip_prefix('-')
        };
        let added_content = if line.starts_with("+++") {
            None
        } else {
            line.strip_prefix('+')
        };

        if let Some(content) = removed_content {
            let trimmed = content.trim();

            if collect_props_old {
                let scope = data.promise_context.before_mut(&sides.old);
                feed_import_line(&mut pending_import_old, &sides.old, content, trimmed, scope);
                if !content.starts_with([' ', '\t']) {
                    record_top_level_binding_for_scope(&sides.old, content, scope);
                }
            }

            // Feed or start Props tracker on before-side (even for `types.ts`).
            if collect_props_old {
                if let Some(props) = props_before.as_mut() {
                    if props.feed(content, true) {
                        props_before
                            .take()
                            .expect("props before")
                            .finalize(&mut data.props_context);
                    }
                } else if let Some(name) = parse_props_type_opener(trimmed) {
                    let block = SidePropsBlock::from_opener(&sides.old, name, content, true, false);
                    if block.depth <= 0 {
                        block.finalize(&mut data.props_context);
                    } else {
                        props_before = Some(block);
                    }
                }
            }

            if !scan_old {
                continue;
            }

            // Feed context-started export before-side if active.
            if let Some(ctx_pair) = pending_ctx.as_mut() {
                if ctx_pair.before.should_finalize_before(trimmed) {
                    pending_ctx
                        .take()
                        .expect("pending ctx")
                        .finalize(&mut data.removed_exports, &mut data.added_exports);
                } else {
                    ctx_pair.had_diff = true;
                    ctx_pair.before.push_line(content);
                    if ctx_pair.is_done() {
                        pending_ctx
                            .take()
                            .expect("pending ctx")
                            .finalize(&mut data.removed_exports, &mut data.added_exports);
                    }
                    continue;
                }
            }

            // Feed pending removed export if active.
            if let Some(open) = pending_removed.as_mut() {
                if open.should_finalize_before(trimmed) {
                    data.removed_exports.push(
                        pending_removed
                            .take()
                            .expect("pending removed")
                            .into_collected(),
                    );
                } else {
                    open.push_line(content);
                    if open.completed {
                        data.removed_exports.push(
                            pending_removed
                                .take()
                                .expect("pending removed")
                                .into_collected(),
                        );
                    }
                    continue;
                }
            }

            if is_js_ts_export_line(&sides.old, trimmed) {
                let nested = js_ts_export_is_nested(content);
                if nested {
                    data.removed_exports.push(JsTsCollectedExport {
                        file: sides.old.clone(),
                        display_text: trimmed.to_owned(),
                        raw_source: trimmed.to_owned(),
                        nested: true,
                    });
                } else if let Some((kind, is_binding_arrow)) =
                    classify_multiline_export_opener(trimmed)
                {
                    let pending = PendingJsExport::new(&sides.old, kind, is_binding_arrow, content);
                    if pending.completed {
                        data.removed_exports.push(pending.into_collected());
                    } else {
                        pending_removed = Some(pending);
                    }
                } else {
                    data.removed_exports.push(JsTsCollectedExport {
                        file: sides.old.clone(),
                        display_text: trimmed.to_owned(),
                        raw_source: trimmed.to_owned(),
                        nested: false,
                    });
                }
            }
            continue;
        }

        if let Some(content) = added_content {
            let trimmed = content.trim();

            if collect_props_new {
                let scope = data.promise_context.after_mut(&sides.new);
                feed_import_line(&mut pending_import_new, &sides.new, content, trimmed, scope);
                if !content.starts_with([' ', '\t']) {
                    record_top_level_binding_for_scope(&sides.new, content, scope);
                }
            }

            // Feed or start Props tracker on after-side (even for `types.ts`).
            if collect_props_new {
                if let Some(props) = props_after.as_mut() {
                    if props.feed(content, true) {
                        props_after
                            .take()
                            .expect("props after")
                            .finalize(&mut data.props_context);
                    }
                } else if let Some(name) = parse_props_type_opener(trimmed) {
                    let block = SidePropsBlock::from_opener(&sides.new, name, content, true, true);
                    if block.depth <= 0 {
                        block.finalize(&mut data.props_context);
                    } else {
                        props_after = Some(block);
                    }
                }
            }

            if !scan_new {
                continue;
            }

            // Feed context-started export after-side if active.
            if let Some(ctx_pair) = pending_ctx.as_mut() {
                if ctx_pair.after.should_finalize_before(trimmed) {
                    pending_ctx
                        .take()
                        .expect("pending ctx")
                        .finalize(&mut data.removed_exports, &mut data.added_exports);
                } else {
                    ctx_pair.had_diff = true;
                    ctx_pair.after.push_line(content);
                    if ctx_pair.is_done() {
                        pending_ctx
                            .take()
                            .expect("pending ctx")
                            .finalize(&mut data.removed_exports, &mut data.added_exports);
                    }
                    continue;
                }
            }

            // Feed pending added export if active.
            if let Some(open) = pending_added.as_mut() {
                if open.should_finalize_before(trimmed) {
                    data.added_exports.push(
                        pending_added
                            .take()
                            .expect("pending added")
                            .into_collected(),
                    );
                } else {
                    open.push_line(content);
                    if open.completed {
                        data.added_exports.push(
                            pending_added
                                .take()
                                .expect("pending added")
                                .into_collected(),
                        );
                    }
                    continue;
                }
            }

            if is_js_ts_export_line(&sides.new, trimmed) {
                let nested = js_ts_export_is_nested(content);
                if nested {
                    data.added_exports.push(JsTsCollectedExport {
                        file: sides.new.clone(),
                        display_text: trimmed.to_owned(),
                        raw_source: trimmed.to_owned(),
                        nested: true,
                    });
                } else if let Some((kind, is_binding_arrow)) =
                    classify_multiline_export_opener(trimmed)
                {
                    let pending = PendingJsExport::new(&sides.new, kind, is_binding_arrow, content);
                    if pending.completed {
                        data.added_exports.push(pending.into_collected());
                    } else {
                        pending_added = Some(pending);
                    }
                } else {
                    data.added_exports.push(JsTsCollectedExport {
                        file: sides.new.clone(),
                        display_text: trimmed.to_owned(),
                        raw_source: trimmed.to_owned(),
                        nested: false,
                    });
                }
            }
            continue;
        }

        // Context line: belongs to both sides.
        let content = line.strip_prefix(' ').unwrap_or(line);
        let trimmed = content.trim();

        if collect_props_old {
            let scope = data.promise_context.before_mut(&sides.old);
            feed_import_line(&mut pending_import_old, &sides.old, content, trimmed, scope);
            if !content.starts_with([' ', '\t']) {
                record_top_level_binding_for_scope(&sides.old, content, scope);
            }
        }
        if collect_props_new {
            let scope = data.promise_context.after_mut(&sides.new);
            feed_import_line(&mut pending_import_new, &sides.new, content, trimmed, scope);
            if !content.starts_with([' ', '\t']) {
                record_top_level_binding_for_scope(&sides.new, content, scope);
            }
        }

        // Feed or start Props trackers on both sides.
        if collect_props_old {
            if let Some(props) = props_before.as_mut() {
                if props.feed(content, false) {
                    props_before
                        .take()
                        .expect("props before")
                        .finalize(&mut data.props_context);
                }
            } else if collect_props_new
                && sides.old == sides.new
                && let Some(name) = parse_props_type_opener(trimmed)
            {
                let block = SidePropsBlock::from_opener(&sides.old, name, content, false, false);
                if block.depth <= 0 {
                    block.finalize(&mut data.props_context);
                } else {
                    props_before = Some(block);
                }
            }
        }
        if collect_props_new {
            if let Some(props) = props_after.as_mut() {
                if props.feed(content, false) {
                    props_after
                        .take()
                        .expect("props after")
                        .finalize(&mut data.props_context);
                }
            } else if collect_props_old
                && sides.old == sides.new
                && let Some(name) = parse_props_type_opener(trimmed)
            {
                let block = SidePropsBlock::from_opener(&sides.new, name, content, false, true);
                if block.depth <= 0 {
                    block.finalize(&mut data.props_context);
                } else {
                    props_after = Some(block);
                }
            }
        }

        if !scan_old && !scan_new {
            continue;
        }

        // Feed any pending removed/added exports from `-`/`+` lines.
        let mut fed_side_pending = false;
        if let Some(open) = pending_removed.as_mut() {
            if open.should_finalize_before(trimmed) {
                data.removed_exports.push(
                    pending_removed
                        .take()
                        .expect("pending removed")
                        .into_collected(),
                );
            } else {
                open.push_line(content);
                fed_side_pending = true;
                if open.completed {
                    data.removed_exports.push(
                        pending_removed
                            .take()
                            .expect("pending removed")
                            .into_collected(),
                    );
                }
            }
        }
        if let Some(open) = pending_added.as_mut() {
            if open.should_finalize_before(trimmed) {
                data.added_exports.push(
                    pending_added
                        .take()
                        .expect("pending added")
                        .into_collected(),
                );
            } else {
                open.push_line(content);
                fed_side_pending = true;
                if open.completed {
                    data.added_exports.push(
                        pending_added
                            .take()
                            .expect("pending added")
                            .into_collected(),
                    );
                }
            }
        }

        if let Some(ctx_pair) = pending_ctx.as_mut() {
            let stop_before = ctx_pair.before.should_finalize_before(trimmed);
            let stop_after = ctx_pair.after.should_finalize_before(trimmed);
            if stop_before && stop_after {
                pending_ctx
                    .take()
                    .expect("pending ctx")
                    .finalize(&mut data.removed_exports, &mut data.added_exports);
            } else {
                if !stop_before {
                    ctx_pair.before.push_line(content);
                } else {
                    ctx_pair.before.completed = true;
                }
                if !stop_after {
                    ctx_pair.after.push_line(content);
                } else {
                    ctx_pair.after.completed = true;
                }
                if ctx_pair.is_done() {
                    pending_ctx
                        .take()
                        .expect("pending ctx")
                        .finalize(&mut data.removed_exports, &mut data.added_exports);
                }
                continue;
            }
        }

        // Start a context-based multi-line export pair when an incomplete
        // export header starts on a context line (e.g. `export function useItemCounts(`
        // or `export function ProfileCard({`).
        if !fed_side_pending
            && scan_old
            && scan_new
            && sides.old == sides.new
            && !js_ts_export_is_nested(content)
            && is_js_ts_export_line(&sides.new, trimmed)
            && let Some((kind, is_binding_arrow)) = classify_multiline_export_opener(trimmed)
        {
            let before = PendingJsExport::new(&sides.old, kind, is_binding_arrow, content);
            if !before.completed && !before.awaiting_optional_tail {
                let after = before.clone();
                pending_ctx = Some(PendingContextExportPair {
                    before,
                    after,
                    had_diff: false,
                });
            }
        }
    }

    flush_all(
        &mut pending_removed,
        &mut pending_added,
        &mut pending_ctx,
        &mut props_before,
        &mut props_after,
        &mut pending_import_old,
        &mut pending_import_new,
        &mut data,
    );

    data
}

/// Classify whether an export opening line can legitimately span multiple lines
/// as a callable signature or exported interface/object-type header.
///
/// Returns `Some((kind, is_binding_arrow))` or `None` for non-callable single
/// exports (e.g., `export default\n createStore();`, `export const ITEMS = [`,
/// `export * from ...`).
fn classify_multiline_export_opener(trimmed: &str) -> Option<(ExportAccumKind, bool)> {
    let decl = strip_js_keyword(trimmed, "export")?;
    if let Some(after_default) = strip_js_keyword(decl, "default") {
        let rest = strip_js_modifiers(after_default, &["async"]);
        if strip_js_keyword(rest, "function").is_some() {
            return Some((ExportAccumKind::Function, false));
        }
        if rest.starts_with('(') || rest.starts_with('<') {
            return Some((ExportAccumKind::ArrowBinding, false));
        }
        return None;
    }

    let rest = strip_js_modifiers(decl, &["declare", "async"]);
    if strip_js_keyword(rest, "function").is_some() {
        return Some((ExportAccumKind::Function, false));
    }
    if strip_js_keyword(rest, "interface").is_some() {
        let bal = delimiter_balance(trimmed);
        if bal.seen_brace {
            return Some((ExportAccumKind::ObjectType, false));
        }
        return None;
    }
    if let Some(after_type) = strip_js_keyword(rest, "type") {
        if after_type.contains('=') && delimiter_balance(trimmed).seen_brace {
            return Some((ExportAccumKind::ObjectType, false));
        }
        return None;
    }
    if strip_js_keyword(rest, "const")
        .or_else(|| strip_js_keyword(rest, "let"))
        .or_else(|| strip_js_keyword(rest, "var"))
        .is_some()
    {
        if strip_js_keyword(rest, "const")
            .and_then(|after| strip_js_keyword(after, "enum"))
            .is_some()
        {
            return None;
        }
        if looks_like_callable_binding_opener(trimmed) {
            return Some((ExportAccumKind::ArrowBinding, true));
        }
    }
    None
}

/// True if an `export const/let/var ...` line opens an arrow function or
/// function-expression binding (either already containing `=>` in its
/// initializer, or starting its initializer with `(`, `<`, `async`, or
/// `function`). Excludes plain data objects/arrays and ordinary calls.
fn looks_like_callable_binding_opener(trimmed: &str) -> bool {
    if js_arrow_end(trimmed, true).is_some() {
        return true;
    }
    let lexemes = js_lex(trimmed);
    let initializers = js_initializers(trimmed, &lexemes);
    let Some(init) = initializers.first() else {
        return false;
    };
    let mut tokens = lexemes[init.clone()].iter().filter(|l| !l.is_gap());
    let Some(first) = tokens.next() else {
        return false;
    };
    match first.kind {
        JsLexKind::Code('(' | '<') => true,
        JsLexKind::Code(ch) if is_js_identifier_char(ch) => {
            let tail = &trimmed[first.start..];
            if let Some(after_async) = strip_js_keyword(tail, "async") {
                return after_async.starts_with('(')
                    || after_async.starts_with('<')
                    || strip_js_keyword(after_async, "function").is_some();
            }
            strip_js_keyword(tail, "function").is_some()
        }
        _ => false,
    }
}

/// Parse `[export] [declare] interface Name ... {` or `[export] type Name = {`
/// and return `Name` if this line opens a named object-like Props type.
fn parse_props_type_opener(trimmed: &str) -> Option<String> {
    let mut rest = trimmed.trim();
    if let Some(after) = strip_js_keyword(rest, "export") {
        rest = after;
    }
    rest = strip_js_modifiers(rest, &["declare"]);
    if let Some(after_iface) = strip_js_keyword(rest, "interface") {
        let name: String = after_iface
            .chars()
            .take_while(|c| is_js_identifier_char(*c))
            .collect();
        if !name.is_empty()
            && !name.chars().next().is_some_and(|c| c.is_ascii_digit())
            && delimiter_balance(rest).seen_brace
        {
            return Some(name);
        }
        return None;
    }
    if let Some(after_type) = strip_js_keyword(rest, "type") {
        let name: String = after_type
            .chars()
            .take_while(|c| is_js_identifier_char(*c))
            .collect();
        if name.is_empty() || name.chars().next().is_some_and(|c| c.is_ascii_digit()) {
            return None;
        }
        let after_name = after_type[name.len()..].trim_start();
        // Skip optional generic type parameters `<...>`, then expect `= {`.
        let after_eq = after_name
            .find('=')
            .map(|idx| after_name[idx + 1..].trim_start())?;
        if after_eq.starts_with('{') {
            return Some(name);
        }
    }
    None
}

fn hunk_section_header(hunk_line: &str) -> Option<&str> {
    let rest = hunk_line.strip_prefix("@@")?;
    let end = rest.find("@@")?;
    let tail = rest[end + 2..].trim();
    (!tail.is_empty()).then_some(tail)
}

#[derive(Default)]
struct DelimiterBalance {
    paren: usize,
    brace: usize,
    bracket: usize,
    angle: usize,
    seen_paren: bool,
    seen_brace: bool,
}

fn delimiter_balance(text: &str) -> DelimiterBalance {
    let mut bal = DelimiterBalance::default();
    let bytes = text.as_bytes();
    for lexeme in js_lex(text) {
        let JsLexKind::Code(ch) = lexeme.kind else {
            continue;
        };
        match ch {
            '(' => {
                bal.paren += 1;
                bal.seen_paren = true;
            }
            ')' => bal.paren = bal.paren.saturating_sub(1),
            '{' => {
                bal.brace += 1;
                bal.seen_brace = true;
            }
            '}' => bal.brace = bal.brace.saturating_sub(1),
            '[' => bal.bracket += 1,
            ']' => bal.bracket = bal.bracket.saturating_sub(1),
            '<' => bal.angle += 1,
            '>' => {
                // Ignore `=>` arrow token when counting type parameter angles.
                let is_arrow = lexeme.start > 0 && bytes[lexeme.start - 1] == b'=';
                if !is_arrow {
                    bal.angle = bal.angle.saturating_sub(1);
                }
            }
            _ => {}
        }
    }
    bal
}

fn brace_delta(line: &str) -> i32 {
    let mut delta = 0_i32;
    for lexeme in js_lex(line) {
        match lexeme.kind {
            JsLexKind::Code('{') => delta += 1,
            JsLexKind::Code('}') => delta -= 1,
            _ => {}
        }
    }
    delta
}

fn parse_props_block_side(
    file: &str,
    lines: &[String],
) -> (BTreeMap<String, ObjectTypeMember>, bool) {
    if lines.is_empty() {
        return (BTreeMap::new(), false);
    }
    let joined = lines.join("\n");
    if let Some((members, has_non_prop)) = parse_object_members_from_snippet(file, &joined) {
        return (members, has_non_prop);
    }
    // Partial hunk lines inside an interface/type body: wrap in a synthetic
    // interface declaration and parse with `oxc_parser`.
    let body_only = strip_outer_type_wrapper_lines(lines);
    if !body_only.is_empty() {
        let wrapped = format!("interface __Props {{\n{}\n}}", body_only.join("\n"));
        if let Some((members, has_non_prop)) = parse_object_members_from_snippet(file, &wrapped) {
            return (members, has_non_prop);
        }
        // Fallback: parse each intact property line individually so a partial
        // multi-line member at a hunk edge cannot discard sibling properties.
        let mut combined = BTreeMap::new();
        let mut any_non_prop = false;
        for line in &body_only {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed == "}" || trimmed == "};" {
                continue;
            }
            let one = format!("interface __Props {{\n{trimmed}\n}}");
            if let Some((members, non_prop)) = parse_object_members_from_snippet(file, &one) {
                combined.extend(members);
                any_non_prop |= non_prop;
            }
        }
        return (combined, any_non_prop);
    }
    (BTreeMap::new(), false)
}

fn strip_outer_type_wrapper_lines(lines: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(lines.len());
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if idx == 0 && parse_props_type_opener(trimmed).is_some() {
            if let Some(open) = trimmed.find('{') {
                let after = trimmed[open + 1..].trim();
                let after = after.trim_end_matches(';').trim_end_matches('}').trim();
                if !after.is_empty() {
                    out.push(after.to_owned());
                }
            }
            continue;
        }
        if trimmed == "}" || trimmed == "};" {
            continue;
        }
        out.push(line.clone());
    }
    out
}

fn parse_object_members_from_snippet(
    file: &str,
    snippet: &str,
) -> Option<(BTreeMap<String, ObjectTypeMember>, bool)> {
    let allocator = Allocator::default();
    let source_type = js_ts_source_type(file);
    let mut candidate = snippet.to_owned();
    let mut ret = Parser::new(&allocator, &candidate, source_type).parse();
    if ret.panicked || !ret.errors.is_empty() {
        // Close an unclosed `{` from a truncated hunk.
        let bal = delimiter_balance(&candidate);
        if bal.brace > 0 {
            candidate.push('\n');
            for _ in 0..bal.brace {
                candidate.push('}');
            }
            ret = Parser::new(&allocator, &candidate, source_type).parse();
        }
    }
    if ret.panicked || !ret.errors.is_empty() {
        return None;
    }
    let stmt = ret.program.body.first()?;
    match stmt {
        Statement::TSInterfaceDeclaration(iface) => {
            Some(extract_interface_body_members(&iface.body, &candidate))
        }
        Statement::TSTypeAliasDeclaration(alias) => match &alias.type_annotation {
            TSType::TSTypeLiteral(lit) => {
                Some(extract_signatures_members(&lit.members, &candidate))
            }
            _ => None,
        },
        Statement::ExportNamedDeclaration(export) => match export.declaration.as_ref()? {
            Declaration::TSInterfaceDeclaration(iface) => {
                Some(extract_interface_body_members(&iface.body, &candidate))
            }
            Declaration::TSTypeAliasDeclaration(alias) => match &alias.type_annotation {
                TSType::TSTypeLiteral(lit) => {
                    Some(extract_signatures_members(&lit.members, &candidate))
                }
                _ => None,
            },
            _ => None,
        },
        _ => None,
    }
}

fn extract_interface_body_members(
    body: &TSInterfaceBody<'_>,
    source: &str,
) -> (BTreeMap<String, ObjectTypeMember>, bool) {
    extract_signatures_members(&body.body, source)
}

fn extract_signatures_members(
    members: &[TSSignature<'_>],
    source: &str,
) -> (BTreeMap<String, ObjectTypeMember>, bool) {
    let mut map = BTreeMap::new();
    let mut has_non_property = false;
    for sig in members {
        match sig {
            TSSignature::TSPropertySignature(prop) if !prop.computed => {
                let Some(name) = property_key_name(&prop.key) else {
                    has_non_property = true;
                    continue;
                };
                let canonical_type = prop
                    .type_annotation
                    .as_ref()
                    .map(|ann| compact_span(source, ann.type_annotation.span()))
                    .unwrap_or_default();
                map.insert(
                    name.clone(),
                    ObjectTypeMember {
                        name,
                        optional: prop.optional,
                        readonly: prop.readonly,
                        canonical_type,
                    },
                );
            }
            TSSignature::TSMethodSignature(method) if !method.computed => {
                let Some(name) = property_key_name(&method.key) else {
                    has_non_property = true;
                    continue;
                };
                let canonical_type = compact_span(source, method.span);
                map.insert(
                    name.clone(),
                    ObjectTypeMember {
                        name,
                        optional: method.optional,
                        readonly: false,
                        canonical_type,
                    },
                );
            }
            _ => {
                has_non_property = true;
            }
        }
    }
    (map, has_non_property)
}

fn property_key_name(key: &PropertyKey<'_>) -> Option<String> {
    match key {
        PropertyKey::StaticIdentifier(id) => Some(id.name.to_string()),
        PropertyKey::StringLiteral(lit) => Some(lit.value.to_string()),
        PropertyKey::NumericLiteral(lit) => Some(lit.raw.as_ref()?.to_string()),
        _ => None,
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

fn compact_span(source: &str, span: Span) -> String {
    let start = span.start as usize;
    let end = span.end as usize;
    source.get(start..end).map(compact_js).unwrap_or_default()
}

// ---------------------------------------------------------------------------
// AST Callable & Object-Type Signature Models
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct ReturnTypeInfo {
    canonical: String,
    is_promise: bool,
    inferred: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ParamType {
    Named(String),
    InlineObject {
        members: BTreeMap<String, ObjectTypeMember>,
        has_non_property: bool,
    },
    Other(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DestructuredProp {
    key: String,
    has_default: bool,
    default_literal_type: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ParamPatternKind {
    Identifier(String),
    Object {
        props: BTreeMap<String, DestructuredProp>,
        has_rest: bool,
        has_computed: bool,
    },
    Other(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TsParam {
    kind: ParamPatternKind,
    optional: bool,
    has_default: bool,
    default_literal_type: Option<String>,
    type_ann: Option<ParamType>,
}

#[derive(Debug, Clone)]
struct CallableSig {
    name: String,
    is_async: bool,
    is_generator: bool,
    type_params: Option<String>,
    this_param: Option<String>,
    binding_type_ann: Option<String>,
    fc_props_type: Option<ParamType>,
    params: Vec<TsParam>,
    rest: Option<String>,
    return_type: Option<ReturnTypeInfo>,
}

#[derive(Debug, Clone)]
struct ExportedObjectType {
    name: String,
    type_params: Option<String>,
    extends: Option<String>,
    members: BTreeMap<String, ObjectTypeMember>,
    has_non_property: bool,
}

/// True when two paired JS/TS export declarations have an **identical** external
/// callable contract (e.g., refactoring `export const portalLogout = (): Promise<PortalStatus> => ...`
/// to `export async function portalLogout(): Promise<PortalStatus> {` or
/// adding default values to destructured bindings of an unmodified named `Props`
/// parameter).
///
/// Used by both `PUBLIC_API_DIFF` and `BREAKING_CHANGES` so pure internal
/// refactors produce zero API-change noise.
pub(super) fn js_ts_export_contracts_equivalent(
    file: &str,
    before_raw: &str,
    after_raw: &str,
    props_ctx: &PropsTypeContext,
    promise_ctx: &PromiseProducerContext,
) -> bool {
    let (before_bindings, after_bindings) = promise_ctx.pair(file);
    let (Some(before), Some(after)) = (
        parse_exported_callable(file, before_raw, before_bindings),
        parse_exported_callable(file, after_raw, after_bindings),
    ) else {
        return false;
    };
    is_callable_contract_identical(file, &before, &after, props_ctx)
}

/// True when changing a single JS/TS export from `before_raw` to `after_raw`
/// is proven backwards-compatible for existing callers (AST-verified via
/// `oxc_parser`).
///
/// Covers:
/// - Appending one or more optional (`?:`) or defaulted (`= value`) trailing
///   parameters (single-line or multi-line).
/// - Loosening an existing parameter from required to optional/defaulted.
/// - Adding default values (`limitReached = false`, `uiLanguage = 'pl'`) or
///   optional properties (`onDeleteItem?: ...`) in destructured component
///   props (named `Props` interface/type or inline object type literal).
/// - Refactoring exported arrow expression ↔ async arrow block ↔
///   `export async function` when parameter & `Promise<...>` return contract
///   remain compatible.
/// - Adding optional (`?:`) properties to an exported `interface` or object
///   `type` alias.
///
/// Overloads, ambient `declare function`, multi-declarator `export const a, b`,
/// return-type changes, sync↔async without `Promise<...>`, required parameter
/// or property additions, parameter removals/reorderings, and unparseable
/// snippets all return `false` (conservative).
pub(super) fn js_ts_export_change_is_compatible(
    file: &str,
    before_raw: &str,
    after_raw: &str,
    props_ctx: &PropsTypeContext,
    promise_ctx: &PromiseProducerContext,
) -> bool {
    let (before_bindings, after_bindings) = promise_ctx.pair(file);
    if let (Some(before), Some(after)) = (
        parse_exported_callable(file, before_raw, before_bindings),
        parse_exported_callable(file, after_raw, after_bindings),
    ) {
        return is_callable_compatible(file, &before, &after, props_ctx);
    }
    if let (Some(before), Some(after)) = (
        parse_exported_object_type(file, before_raw),
        parse_exported_object_type(file, after_raw),
    ) {
        return is_exported_object_type_compatible(&before, &after);
    }
    false
}

fn prepare_callable_parse_snippet(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let decl = strip_js_keyword(trimmed, "export")?;
    let (is_default, after_export) = match strip_js_keyword(decl, "default") {
        Some(rest) => (true, rest),
        None => (false, decl),
    };

    // Ambient `declare` declarations are never bodyful implementations.
    if strip_js_keyword(after_export, "declare").is_some() {
        return None;
    }

    let after_async = strip_js_modifiers(after_export, &["async"]);
    if strip_js_keyword(after_async, "function").is_some() {
        // Must have a real function body — bodyless TypeScript overloads must
        // stay conservative.
        let header_source = function_header_source(trimmed);
        if !js_function_has_body(header_source) {
            return None;
        }
        let no_comment = strip_js_trailing_comments(header_source).trim_end();
        let no_semi = no_comment
            .strip_suffix(';')
            .map_or(no_comment, |s| strip_js_trailing_comments(s).trim_end());
        let header = strip_js_function_body(no_semi);
        return Some(format!("{header} {{}}"));
    }

    let is_binding = !is_default
        && strip_js_keyword(after_export, "const")
            .or_else(|| strip_js_keyword(after_export, "let"))
            .or_else(|| strip_js_keyword(after_export, "var"))
            .is_some();

    if is_binding || is_default {
        if let Some(arrow_end) = js_arrow_end(trimmed, is_binding) {
            // Multiple declarators (`export const a = () => x, legacy = 1;`)
            // must not be reduced to a single callable.
            if is_binding && js_next_declarator(trimmed, arrow_end).is_some() {
                return None;
            }
            return Some(format!("{} {{}};", &trimmed[..arrow_end]));
        }
        // Handle `export const f = function(...) {` or `export default function...`
        let clean = strip_js_trailing_comments(trimmed).trim_end();
        if clean.ends_with('{') {
            return Some(format!("{clean} }}"));
        }
        return Some(trimmed.to_owned());
    }

    None
}

// Diff hunks often end inside a function. Reuse its last complete header for
// legacy matching and header-only AST checks, without synthesizing return facts.
fn function_header_source(raw: &str) -> &str {
    if js_function_has_body(raw) {
        return raw;
    }
    raw.match_indices('\n')
        .map(|(end, _)| &raw[..end])
        .find(|prefix| js_function_has_body(prefix))
        .unwrap_or(raw)
}

pub(super) fn js_ts_export_for_pairing(file: &str, raw: &str) -> Option<JsTsExport> {
    let declaration = strip_js_keyword(raw.trim(), "export")?;
    let declaration = strip_js_modifiers(declaration, &["default", "async", "declare"]);
    let source = if strip_js_keyword(declaration, "function").is_some() {
        function_header_source(raw)
    } else {
        raw
    };
    js_ts_export(file, source)
}

/// Equal legacy headers leave out implementations. Flag a conflict only when
/// both sides establish a return type and disagree (or asyncness changes), so
/// a body-only edit under an unchanged header that turns one side unknown does
/// not manufacture a breaking change.
pub(super) fn js_ts_inferred_returns_conflict(
    file: &str,
    before: &str,
    after: &str,
    promise_ctx: &PromiseProducerContext,
) -> bool {
    if before == after {
        return false;
    }
    let (before_bindings, after_bindings) = promise_ctx.pair(file);
    let (Some(before), Some(after)) = (
        parse_exported_callable(file, before, before_bindings),
        parse_exported_callable(file, after, after_bindings),
    ) else {
        return false;
    };
    if before.is_async != after.is_async {
        return true;
    }
    let (Some(b_ret), Some(a_ret)) = (&before.return_type, &after.return_type) else {
        return false;
    };
    (b_ret.inferred || a_ret.inferred) && !return_and_async_compatible(&before, &after)
}

fn parse_exported_callable(
    file: &str,
    raw: &str,
    bindings: &PromiseProducerScope,
) -> Option<CallableSig> {
    parse_callable_snippet(file, raw, true, bindings).or_else(|| {
        let header = prepare_callable_parse_snippet(raw)?;
        parse_callable_snippet(file, &header, false, bindings)
    })
}

fn parse_callable_snippet(
    file: &str,
    snippet: &str,
    infer_body: bool,
    bindings: &PromiseProducerScope,
) -> Option<CallableSig> {
    let allocator = Allocator::default();
    let source_type = js_ts_source_type(file);
    let ret = Parser::new(&allocator, snippet, source_type).parse();
    if ret.panicked || !ret.errors.is_empty() || ret.program.body.len() != 1 {
        return None;
    }
    match &ret.program.body[0] {
        Statement::ExportNamedDeclaration(export) => {
            if !export.specifiers.is_empty() || export.source.is_some() {
                return None;
            }
            match export.declaration.as_ref()? {
                Declaration::FunctionDeclaration(func) => {
                    if func.declare || func.body.is_none() {
                        return None;
                    }
                    let name = func.id.as_ref()?.name.to_string();
                    Some(callable_from_function(
                        name, func, snippet, None, None, infer_body, bindings,
                    ))
                }
                Declaration::VariableDeclaration(var_decl) => {
                    if var_decl.declare || var_decl.declarations.len() != 1 {
                        return None;
                    }
                    let declarator = &var_decl.declarations[0];
                    let BindingPattern::BindingIdentifier(ident) = &declarator.id else {
                        return None;
                    };
                    let name = ident.name.to_string();
                    let binding_type_ann = declarator
                        .type_annotation
                        .as_ref()
                        .map(|ann| compact_span(snippet, ann.type_annotation.span()));
                    let fc_props_type = declarator
                        .type_annotation
                        .as_ref()
                        .and_then(|ann| extract_fc_props_type(&ann.type_annotation, snippet));
                    let init = declarator.init.as_ref()?.without_parentheses();
                    callable_from_expr(
                        name,
                        init,
                        snippet,
                        binding_type_ann,
                        fc_props_type,
                        infer_body,
                        bindings,
                    )
                }
                _ => None,
            }
        }
        Statement::ExportDefaultDeclaration(export) => match &export.declaration {
            ExportDefaultDeclarationKind::FunctionDeclaration(func) => {
                if func.declare || func.body.is_none() {
                    return None;
                }
                Some(callable_from_function(
                    "default".to_owned(),
                    func,
                    snippet,
                    None,
                    None,
                    infer_body,
                    bindings,
                ))
            }
            other => {
                let expr = other.as_expression()?.without_parentheses();
                callable_from_expr(
                    "default".to_owned(),
                    expr,
                    snippet,
                    None,
                    None,
                    infer_body,
                    bindings,
                )
            }
        },
        _ => None,
    }
}

fn callable_from_expr(
    name: String,
    expr: &Expression<'_>,
    source: &str,
    binding_type_ann: Option<String>,
    fc_props_type: Option<ParamType>,
    infer_body: bool,
    bindings: &PromiseProducerScope,
) -> Option<CallableSig> {
    let infer_body = infer_body && binding_type_ann.is_none();
    match expr {
        Expression::ArrowFunctionExpression(arrow) => Some(CallableSig {
            name,
            is_async: arrow.r#async,
            is_generator: false,
            type_params: arrow
                .type_parameters
                .as_ref()
                .map(|tp| compact_span(source, tp.span)),
            this_param: None,
            binding_type_ann,
            fc_props_type,
            params: extract_params(&arrow.params, source),
            rest: arrow
                .params
                .rest
                .as_ref()
                .map(|r| compact_span(source, r.span)),
            return_type: arrow
                .return_type
                .as_ref()
                .map(|rt| extract_return_type(&rt.type_annotation, source))
                .or_else(|| {
                    if !infer_body {
                        return None;
                    }
                    infer_promise_return(
                        &arrow.body,
                        &arrow.params,
                        arrow.expression,
                        arrow.r#async,
                        source,
                        bindings,
                    )
                }),
        }),
        Expression::FunctionExpression(func) => {
            func.body.as_ref()?;
            Some(callable_from_function(
                name,
                func,
                source,
                binding_type_ann,
                fc_props_type,
                infer_body,
                bindings,
            ))
        }
        _ => None,
    }
}

fn callable_from_function(
    name: String,
    func: &Function<'_>,
    source: &str,
    binding_type_ann: Option<String>,
    fc_props_type: Option<ParamType>,
    infer_body: bool,
    bindings: &PromiseProducerScope,
) -> CallableSig {
    CallableSig {
        name,
        is_async: func.r#async,
        is_generator: func.generator,
        type_params: func
            .type_parameters
            .as_ref()
            .map(|tp| compact_span(source, tp.span)),
        this_param: func
            .this_param
            .as_ref()
            .map(|tp| compact_span(source, tp.span)),
        binding_type_ann,
        fc_props_type,
        params: extract_params(&func.params, source),
        rest: func
            .params
            .rest
            .as_ref()
            .map(|r| compact_span(source, r.span)),
        return_type: func
            .return_type
            .as_ref()
            .map(|rt| extract_return_type(&rt.type_annotation, source))
            .or_else(|| {
                if !infer_body || func.generator {
                    return None;
                }
                infer_promise_return(
                    func.body.as_ref()?,
                    &func.params,
                    false,
                    func.r#async,
                    source,
                    bindings,
                )
            }),
    }
}

fn extract_return_type(ty: &TSType<'_>, source: &str) -> ReturnTypeInfo {
    ReturnTypeInfo {
        canonical: compact_span(source, ty.span()),
        is_promise: is_promise_ts_type(ty),
        inferred: false,
    }
}

fn infer_promise_return(
    body: &FunctionBody<'_>,
    params: &FormalParameters<'_>,
    expression_body: bool,
    is_async: bool,
    source: &str,
    bindings: &PromiseProducerScope,
) -> Option<ReturnTypeInfo> {
    if params
        .iter_bindings()
        .flat_map(BindingPattern::get_binding_identifiers)
        .any(|id| is_promise_producer_name(id.name.as_str()))
    {
        return None;
    }
    let returned = match (expression_body, body.statements.as_slice()) {
        (true, [Statement::ExpressionStatement(expr)]) => &expr.expression,
        (false, [Statement::ReturnStatement(ret)]) => ret.argument.as_ref()?,
        (
            false,
            [
                Statement::VariableDeclaration(var),
                Statement::ReturnStatement(ret),
            ],
        ) if is_async
            && matches!(
                var.kind,
                VariableDeclarationKind::Const
                    | VariableDeclarationKind::Let
                    | VariableDeclarationKind::Var
            ) =>
        {
            let [decl] = var.declarations.as_slice() else {
                return None;
            };
            let BindingPattern::BindingIdentifier(binding) = &decl.id else {
                return None;
            };
            let Expression::Identifier(reference) = ret.argument.as_ref()?.without_parentheses()
            else {
                return None;
            };
            if binding.name != reference.name
                || is_promise_producer_name(binding.name.as_str())
                || decl.type_annotation.is_some()
            {
                return None;
            }
            let init = decl.init.as_ref()?;
            if !matches!(init.without_parentheses(), Expression::AwaitExpression(_)) {
                return None;
            }
            init
        }
        (false, statements)
            if is_async
                && !statements.is_empty()
                && statements.iter().all(|stmt| {
                    matches!(
                        stmt,
                        Statement::ExpressionStatement(_)
                            | Statement::VariableDeclaration(_)
                            | Statement::EmptyStatement(_)
                    )
                }) =>
        {
            return Some(ReturnTypeInfo {
                canonical: "Promise<void>".to_owned(),
                is_promise: true,
                inferred: true,
            });
        }
        _ => return None,
    };
    let value = match returned.without_parentheses() {
        Expression::AwaitExpression(awaited) if is_async => {
            promise_value_type(&awaited.argument, source, bindings)?
        }
        expr => promise_value_type(expr, source, bindings)?,
    };
    Some(ReturnTypeInfo {
        canonical: format!("Promise<{value}>"),
        is_promise: true,
        inferred: true,
    })
}

fn is_promise_producer_name(name: &str) -> bool {
    matches!(name, "invoke" | "fetch" | "Promise")
}

// Diff snippets carry no TypeScript symbol table. Recognize global `fetch` and
// `Promise` only when unshadowed, and `invoke` only when explicitly imported
// from Tauri in the visible patch scope.
fn promise_value_type(
    expr: &Expression<'_>,
    source: &str,
    bindings: &PromiseProducerScope,
) -> Option<String> {
    match expr.without_parentheses() {
        Expression::CallExpression(call) if !call.optional => {
            match call.callee.without_parentheses() {
                Expression::Identifier(id) if id.name == "invoke" && bindings.allows_invoke() => {
                    promise_type_argument(call.type_arguments.as_deref()?, source)
                }
                Expression::Identifier(id)
                    if id.name == "fetch"
                        && bindings.allows_fetch()
                        && call.type_arguments.is_none() =>
                {
                    Some("Response".to_owned())
                }
                Expression::StaticMemberExpression(member)
                    if !member.optional
                        && bindings.allows_promise()
                        && matches!(member.object.without_parentheses(), Expression::Identifier(id) if id.name == "Promise") =>
                {
                    match (member.property.name.as_str(), call.arguments.as_slice()) {
                        ("resolve", []) if call.type_arguments.is_none() => Some("void".to_owned()),
                        ("resolve", [arg]) => {
                            let arg = arg.as_expression()?;
                            if let Some(types) = call.type_arguments.as_deref() {
                                promise_type_argument(types, source)
                            } else {
                                promise_input_type(arg, source, bindings)
                            }
                        }
                        ("all", [arg]) if call.type_arguments.is_none() => {
                            let Expression::ArrayExpression(array) =
                                arg.as_expression()?.without_parentheses()
                            else {
                                return None;
                            };
                            let values = array
                                .elements
                                .iter()
                                .map(|element| {
                                    promise_input_type(element.as_expression()?, source, bindings)
                                })
                                .collect::<Option<Vec<_>>>()?;
                            Some(format!("[{}]", values.join(",")))
                        }
                        _ => None,
                    }
                }
                _ => None,
            }
        }
        Expression::NewExpression(new)
            if bindings.allows_promise()
                && matches!(new.callee.without_parentheses(), Expression::Identifier(id) if id.name == "Promise") =>
        {
            promise_type_argument(new.type_arguments.as_deref()?, source)
        }
        _ => None,
    }
}

fn promise_input_type(
    expr: &Expression<'_>,
    source: &str,
    bindings: &PromiseProducerScope,
) -> Option<String> {
    let primitive = match expr.without_parentheses() {
        Expression::StringLiteral(_) => "string",
        Expression::NumericLiteral(_) => "number",
        Expression::BooleanLiteral(_) => "boolean",
        Expression::BigIntLiteral(_) => "bigint",
        _ => return promise_value_type(expr, source, bindings),
    };
    Some(primitive.to_owned())
}

fn promise_type_argument(types: &TSTypeParameterInstantiation<'_>, source: &str) -> Option<String> {
    let [ty] = types.params.as_slice() else {
        return None;
    };
    // An async wrapper can flatten an explicitly nested promise. An opaque
    // conditional or union type can also hide a thenable, so leave it unresolved.
    let mut ty = ty;
    while let TSType::TSParenthesizedType(paren) = ty {
        ty = &paren.type_annotation;
    }
    if matches!(
        ty,
        TSType::TSConditionalType(_) | TSType::TSUnionType(_) | TSType::TSIntersectionType(_)
    ) || matches!(ty, TSType::TSTypeReference(reference)
        if matches!(&reference.type_name, TSTypeName::IdentifierReference(id)
            if matches!(id.name.as_str(), "Promise" | "PromiseLike")))
    {
        return None;
    }
    Some(compact_span(source, ty.span()))
}

fn is_promise_ts_type(ty: &TSType<'_>) -> bool {
    match ty {
        TSType::TSTypeReference(tr) => match &tr.type_name {
            TSTypeName::IdentifierReference(id) => id.name == "Promise",
            _ => false,
        },
        TSType::TSParenthesizedType(paren) => is_promise_ts_type(&paren.type_annotation),
        _ => false,
    }
}

fn extract_fc_props_type(ty: &TSType<'_>, source: &str) -> Option<ParamType> {
    let TSType::TSTypeReference(tr) = ty else {
        return None;
    };
    let is_fc = match &tr.type_name {
        TSTypeName::IdentifierReference(id) => {
            matches!(id.name.as_str(), "FC" | "FunctionComponent")
        }
        TSTypeName::QualifiedName(qn) => {
            matches!(qn.right.name.as_str(), "FC" | "FunctionComponent")
        }
        _ => false,
    };
    if !is_fc {
        return None;
    }
    let type_args = tr.type_arguments.as_ref()?;
    if type_args.params.len() != 1 {
        return None;
    }
    Some(extract_param_type(&type_args.params[0], source))
}

fn extract_params(params: &FormalParameters<'_>, source: &str) -> Vec<TsParam> {
    params
        .items
        .iter()
        .map(|param| extract_param(param, source))
        .collect()
}

fn default_value_literal_type(expr: &Expression<'_>) -> Option<String> {
    match expr.without_parentheses() {
        Expression::StringLiteral(_) | Expression::TemplateLiteral(_) => Some("string".to_owned()),
        Expression::NumericLiteral(_) => Some("number".to_owned()),
        Expression::BooleanLiteral(_) => Some("boolean".to_owned()),
        Expression::BigIntLiteral(_) => Some("bigint".to_owned()),
        Expression::NullLiteral(_) => Some("null".to_owned()),
        Expression::ArrayExpression(_) => Some("array".to_owned()),
        Expression::ObjectExpression(_) => Some("object".to_owned()),
        Expression::Identifier(id) if id.name == "undefined" => Some("undefined".to_owned()),
        Expression::UnaryExpression(unary)
            if matches!(
                unary.operator,
                UnaryOperator::UnaryNegation | UnaryOperator::UnaryPlus
            ) =>
        {
            match unary.argument.without_parentheses() {
                Expression::NumericLiteral(_) => Some("number".to_owned()),
                Expression::BigIntLiteral(_) => Some("bigint".to_owned()),
                _ => None,
            }
        }
        _ => None,
    }
}

fn default_literal_types_conflict(before: Option<&str>, after: Option<&str>) -> bool {
    matches!((before, after), (Some(b), Some(a)) if b != a)
}

fn extract_param(param: &FormalParameter<'_>, source: &str) -> TsParam {
    let has_default = param.initializer.is_some();
    let default_literal_type = param
        .initializer
        .as_deref()
        .and_then(default_value_literal_type);
    let optional = param.optional || has_default;
    let type_ann = param
        .type_annotation
        .as_ref()
        .map(|ann| extract_param_type(&ann.type_annotation, source));
    let kind = match &param.pattern {
        BindingPattern::BindingIdentifier(id) => ParamPatternKind::Identifier(id.name.to_string()),
        BindingPattern::ObjectPattern(obj) => extract_object_pattern(obj),
        other => ParamPatternKind::Other(compact_span(source, other.span())),
    };
    TsParam {
        kind,
        optional,
        has_default,
        default_literal_type,
        type_ann,
    }
}

fn extract_object_pattern(obj: &ObjectPattern<'_>) -> ParamPatternKind {
    let mut props = BTreeMap::new();
    let mut has_computed = false;
    for prop in &obj.properties {
        if prop.computed {
            has_computed = true;
            continue;
        }
        let Some(key) = property_key_name(&prop.key) else {
            has_computed = true;
            continue;
        };
        let (has_default, default_literal_type) = match &prop.value {
            BindingPattern::AssignmentPattern(assign) => {
                (true, default_value_literal_type(&assign.right))
            }
            _ => (false, None),
        };
        props.insert(
            key.clone(),
            DestructuredProp {
                key,
                has_default,
                default_literal_type,
            },
        );
    }
    ParamPatternKind::Object {
        props,
        has_rest: obj.rest.is_some(),
        has_computed,
    }
}

fn extract_param_type(ty: &TSType<'_>, source: &str) -> ParamType {
    match ty {
        TSType::TSTypeReference(tr) if tr.type_arguments.is_none() => match &tr.type_name {
            TSTypeName::IdentifierReference(id) => ParamType::Named(id.name.to_string()),
            _ => ParamType::Other(compact_span(source, ty.span())),
        },
        TSType::TSTypeLiteral(lit) => {
            let (members, has_non_property) = extract_signatures_members(&lit.members, source);
            ParamType::InlineObject {
                members,
                has_non_property,
            }
        }
        TSType::TSParenthesizedType(paren) => extract_param_type(&paren.type_annotation, source),
        _ => ParamType::Other(compact_span(source, ty.span())),
    }
}

fn parse_exported_object_type(file: &str, raw: &str) -> Option<ExportedObjectType> {
    let trimmed = raw.trim();
    let decl = strip_js_keyword(trimmed, "export")?;
    let rest = strip_js_modifiers(decl, &["declare"]);
    if strip_js_keyword(rest, "interface").is_none() && strip_js_keyword(rest, "type").is_none() {
        return None;
    }

    let allocator = Allocator::default();
    let source_type = js_ts_source_type(file);
    let mut candidate = trimmed.to_owned();
    let mut ret = Parser::new(&allocator, &candidate, source_type).parse();
    if ret.panicked || !ret.errors.is_empty() {
        let bal = delimiter_balance(&candidate);
        if bal.brace > 0 {
            candidate.push('\n');
            for _ in 0..bal.brace {
                candidate.push('}');
            }
            ret = Parser::new(&allocator, &candidate, source_type).parse();
        }
    }
    if ret.panicked || !ret.errors.is_empty() || ret.program.body.len() != 1 {
        return None;
    }
    let Statement::ExportNamedDeclaration(export) = &ret.program.body[0] else {
        return None;
    };
    match export.declaration.as_ref()? {
        Declaration::TSInterfaceDeclaration(iface) => {
            let (members, has_non_property) =
                extract_interface_body_members(&iface.body, &candidate);
            let extends = if iface.extends.is_empty() {
                None
            } else {
                Some(
                    iface
                        .extends
                        .iter()
                        .map(|h| compact_span(&candidate, h.span))
                        .collect::<Vec<_>>()
                        .join(","),
                )
            };
            Some(ExportedObjectType {
                name: iface.id.name.to_string(),
                type_params: iface
                    .type_parameters
                    .as_ref()
                    .map(|tp| compact_span(&candidate, tp.span)),
                extends,
                members,
                has_non_property,
            })
        }
        Declaration::TSTypeAliasDeclaration(alias) => {
            let TSType::TSTypeLiteral(lit) = &alias.type_annotation else {
                return None;
            };
            let (members, has_non_property) = extract_signatures_members(&lit.members, &candidate);
            Some(ExportedObjectType {
                name: alias.id.name.to_string(),
                type_params: alias
                    .type_parameters
                    .as_ref()
                    .map(|tp| compact_span(&candidate, tp.span)),
                extends: None,
                members,
                has_non_property,
            })
        }
        _ => None,
    }
}

fn is_exported_object_type_compatible(
    before: &ExportedObjectType,
    after: &ExportedObjectType,
) -> bool {
    if before.name != after.name
        || before.type_params != after.type_params
        || before.extends != after.extends
        || before.has_non_property
        || after.has_non_property
    {
        return false;
    }
    for (name, bf) in &before.members {
        let Some(af) = after.members.get(name) else {
            return false;
        };
        if bf.canonical_type != af.canonical_type
            || bf.readonly != af.readonly
            || (bf.optional && !af.optional)
        {
            return false;
        }
    }
    for (name, af) in &after.members {
        if !before.members.contains_key(name) && !af.optional {
            return false;
        }
    }
    true
}

// ---------------------------------------------------------------------------
// Compatibility & Equivalence Verifiers
// ---------------------------------------------------------------------------

fn return_and_async_compatible(before: &CallableSig, after: &CallableSig) -> bool {
    match (&before.return_type, &after.return_type) {
        (Some(b_ret), Some(a_ret)) => {
            if b_ret.canonical != a_ret.canonical {
                return false;
            }
            if before.is_async == after.is_async {
                true
            } else {
                // Adding or removing `async` preserves an equal Promise contract.
                b_ret.is_promise && a_ret.is_promise
            }
        }
        (Some(ret), None) | (None, Some(ret)) if ret.inferred => before.is_async == after.is_async,
        (None, None) => before.is_async == after.is_async,
        // One side carries an explicit return annotation while the other could
        // not be established.
        _ => false,
    }
}

fn is_callable_contract_identical(
    file: &str,
    before: &CallableSig,
    after: &CallableSig,
    props_ctx: &PropsTypeContext,
) -> bool {
    if before.name != after.name
        || before.is_generator != after.is_generator
        || before.type_params != after.type_params
        || before.this_param != after.this_param
        || before.binding_type_ann != after.binding_type_ann
        || before.rest != after.rest
        || before.params.len() != after.params.len()
        || !return_and_async_compatible(before, after)
    {
        return false;
    }

    for (idx, (bp, ap)) in before.params.iter().zip(after.params.iter()).enumerate() {
        if bp.optional != ap.optional {
            return false;
        }
        let b_ty = effective_param_type(before, bp, idx);
        let a_ty = effective_param_type(after, ap, idx);
        if b_ty != a_ty {
            return false;
        }
        if b_ty.is_none()
            && default_literal_types_conflict(
                bp.default_literal_type.as_deref(),
                ap.default_literal_type.as_deref(),
            )
        {
            return false;
        }
        match (&bp.kind, &ap.kind) {
            (ParamPatternKind::Identifier(b_name), ParamPatternKind::Identifier(a_name)) => {
                if b_name != a_name {
                    return false;
                }
            }
            (
                ParamPatternKind::Object {
                    props: b_props,
                    has_computed: b_comp,
                    ..
                },
                ParamPatternKind::Object {
                    props: a_props,
                    has_computed: a_comp,
                    ..
                },
            ) => {
                if *b_comp || *a_comp {
                    return false;
                }
                match a_ty {
                    Some(ParamType::Named(type_name)) => {
                        // Destructuring local defaults on an UNMODIFIED named
                        // `Props` parameter does not change the external
                        // signature, provided every newly destructured binding
                        // has a default value (or is known optional in `Props`).
                        if let Some(delta) = props_ctx.get(file, type_name) {
                            if delta.modified {
                                return false;
                            }
                            if !newly_destructured_are_safe(b_props, a_props, Some(delta)) {
                                return false;
                            }
                        } else if !newly_destructured_are_safe(b_props, a_props, None) {
                            return false;
                        }
                    }
                    _ => {
                        if b_props != a_props {
                            return false;
                        }
                    }
                }
            }
            _ => return false,
        }
    }
    true
}

fn is_callable_compatible(
    file: &str,
    before: &CallableSig,
    after: &CallableSig,
    props_ctx: &PropsTypeContext,
) -> bool {
    if before.name != after.name
        || before.is_generator != after.is_generator
        || before.type_params != after.type_params
        || before.this_param != after.this_param
        || before.binding_type_ann != after.binding_type_ann
        || before.rest != after.rest
        || !return_and_async_compatible(before, after)
    {
        return false;
    }

    // Removing parameters is breaking in TypeScript (excess-argument error).
    if after.params.len() < before.params.len() {
        return false;
    }

    // Every existing parameter must remain call-compatible in place.
    for (idx, (bp, ap)) in before.params.iter().zip(after.params.iter()).enumerate() {
        if !is_existing_param_compatible(file, before, after, bp, ap, idx, props_ctx) {
            return false;
        }
    }

    // Every appended trailing parameter must be optional (`?:`) or defaulted (`= ...`).
    for trailing in &after.params[before.params.len()..] {
        if !trailing.optional {
            return false;
        }
    }

    true
}

fn effective_param_type<'a>(
    sig: &'a CallableSig,
    param: &'a TsParam,
    idx: usize,
) -> Option<&'a ParamType> {
    if let Some(ty) = param.type_ann.as_ref() {
        return Some(ty);
    }
    if idx == 0 {
        return sig.fc_props_type.as_ref();
    }
    None
}

fn is_existing_param_compatible(
    file: &str,
    before_sig: &CallableSig,
    after_sig: &CallableSig,
    bp: &TsParam,
    ap: &TsParam,
    idx: usize,
    props_ctx: &PropsTypeContext,
) -> bool {
    // Tightening an optional parameter to required is breaking.
    if bp.optional && !ap.optional {
        return false;
    }

    let b_ty = effective_param_type(before_sig, bp, idx);
    let a_ty = effective_param_type(after_sig, ap, idx);

    match (&bp.kind, &ap.kind) {
        (ParamPatternKind::Identifier(b_name), ParamPatternKind::Identifier(a_name)) => {
            // Require identical identifier name + type annotation so swapping
            // same-typed required parameters `(a: string, b: string)` -> `(b: string, a: string)`
            // is still caught as breaking. When unannotated, a changed literal
            // default changes the inferred parameter type (`limit = 10` -> `'10'`).
            if b_name != a_name || b_ty != a_ty {
                return false;
            }
            if b_ty.is_none()
                && default_literal_types_conflict(
                    bp.default_literal_type.as_deref(),
                    ap.default_literal_type.as_deref(),
                )
            {
                return false;
            }
            true
        }
        (
            ParamPatternKind::Object {
                props: b_props,
                has_computed: b_comp,
                ..
            },
            ParamPatternKind::Object {
                props: a_props,
                has_computed: a_comp,
                ..
            },
        ) => {
            if *b_comp || *a_comp {
                return false;
            }
            match (b_ty, a_ty) {
                // Inline object type: `{ summary: TrendSummary }` ->
                // `{ summary: TrendSummary; onDeleteItem?: (id: string) => void }`.
                (
                    Some(ParamType::InlineObject {
                        members: b_members,
                        has_non_property: b_non_prop,
                    }),
                    Some(ParamType::InlineObject {
                        members: a_members,
                        has_non_property: a_non_prop,
                    }),
                ) => {
                    if *b_non_prop || *a_non_prop {
                        return false;
                    }
                    if !inline_object_type_compatible(b_members, a_members) {
                        return false;
                    }
                    // Every destructured key in `after` must exist in `a_members`
                    // (or carry a default value).
                    a_props
                        .values()
                        .all(|prop| a_members.contains_key(&prop.key) || prop.has_default)
                }
                // Named `Props` type: `: ProfileCardProps` or `: TrendChartProps`.
                (Some(ParamType::Named(b_name)), Some(ParamType::Named(a_name)))
                    if b_name == a_name =>
                {
                    if let Some(delta) = props_ctx.get(file, a_name) {
                        if !delta.is_compatible_for_callers() {
                            return false;
                        }
                        newly_destructured_are_safe(b_props, a_props, Some(delta))
                    } else {
                        // Named `Props` definition is not in the diff: allow
                        // adding default values in destructuring (`limitReached = false`)
                        // while staying conservative if a non-defaulted binding
                        // is added with no proof of optionality.
                        newly_destructured_are_safe(b_props, a_props, None)
                    }
                }
                // Untyped JS destructuring: every newly destructured prop must
                // carry a default value, and existing defaults cannot be
                // dropped or change literal type.
                (None, None) => {
                    if !newly_destructured_are_safe(b_props, a_props, None) {
                        return false;
                    }
                    for (key, b_prop) in b_props {
                        if let Some(a_prop) = a_props.get(key) {
                            if b_prop.has_default && !a_prop.has_default {
                                return false;
                            }
                            if default_literal_types_conflict(
                                b_prop.default_literal_type.as_deref(),
                                a_prop.default_literal_type.as_deref(),
                            ) {
                                return false;
                            }
                        }
                    }
                    true
                }
                _ => false,
            }
        }
        // Refactoring `(props: Props)` <-> `({ a, b = false }: Props)` on the
        // same named `Props` type (when `Props` itself stayed compatible).
        (ParamPatternKind::Identifier(_), ParamPatternKind::Object { has_computed, .. })
        | (ParamPatternKind::Object { has_computed, .. }, ParamPatternKind::Identifier(_)) => {
            if *has_computed {
                return false;
            }
            match (b_ty, a_ty) {
                (Some(ParamType::Named(b_name)), Some(ParamType::Named(a_name)))
                    if b_name == a_name =>
                {
                    props_ctx
                        .get(file, a_name)
                        .is_none_or(PropsTypeDelta::is_compatible_for_callers)
                }
                _ => false,
            }
        }
        _ => false,
    }
}

fn inline_object_type_compatible(
    before: &BTreeMap<String, ObjectTypeMember>,
    after: &BTreeMap<String, ObjectTypeMember>,
) -> bool {
    for (name, bf) in before {
        let Some(af) = after.get(name) else {
            return false;
        };
        if bf.canonical_type != af.canonical_type
            || bf.readonly != af.readonly
            || (bf.optional && !af.optional)
        {
            return false;
        }
    }
    for (name, af) in after {
        if !before.contains_key(name) && !af.optional {
            return false;
        }
    }
    true
}

/// Check that every newly destructured property in `after` (not present in
/// `before`) is safe for existing callers:
/// - If `props_delta` is known: either `key` was already present in
///   `before_members`, or `key` is present in `after_members` with
///   `optional == true`, or (`prop.has_default` and `key` was not added as a
///   required member in `after_members`).
/// - If `props_delta` is unknown: `prop.has_default` must be `true`.
fn newly_destructured_are_safe(
    before: &BTreeMap<String, DestructuredProp>,
    after: &BTreeMap<String, DestructuredProp>,
    props_delta: Option<&PropsTypeDelta>,
) -> bool {
    for (key, prop) in after {
        if before.contains_key(key) {
            continue;
        }
        if let Some(delta) = props_delta {
            if delta.before_members.contains_key(key) {
                continue;
            }
            if let Some(member) = delta.after_members.get(key) {
                if member.optional {
                    continue;
                }
                // Added as a required field in `Props`: breaking even with a
                // destructuring default, because TS callers must still pass it.
                return false;
            }
            if prop.has_default {
                continue;
            }
            return false;
        } else if !prop.has_default {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::super::breaking::{BreakingKind, analyze_js_ts_breaking_changes};
    use super::super::public_api::analyze_js_ts_public_api_diff;

    fn has_breaking_signature_change(patch: &str) -> bool {
        analyze_js_ts_breaking_changes(&[patch.to_owned()])
            .iter()
            .any(|f| matches!(f.kind, BreakingKind::ChangedSignature { .. }))
    }

    // -----------------------------------------------------------------------
    // Case 1: ProfileCard — destructured default props on exported component
    // -----------------------------------------------------------------------

    #[test]
    fn profile_card_destructured_default_props_with_optional_interface_is_non_breaking() {
        let patch = "\
diff --git a/apps/pwa/src/screens/ProfileCard.tsx b/apps/pwa/src/screens/ProfileCard.tsx
--- a/apps/pwa/src/screens/ProfileCard.tsx
+++ b/apps/pwa/src/screens/ProfileCard.tsx
@@ -12,6 +12,8 @@ interface ProfileCardProps {
   profile: Profile;
   onBack: () => void;
+  limitReached?: boolean;
+  uiLanguage?: 'pl' | 'en';
 }
@@ -64,6 +66,8 @@ export function ProfileCard({
 export function ProfileCard({
   profile,
   onBack,
+  limitReached = false,
+  uiLanguage = 'pl',
 }: ProfileCardProps) {
   return <div />;
 }
";
        let findings = analyze_js_ts_breaking_changes(&[patch.to_owned()]);
        assert!(
            findings.is_empty(),
            "adding optional Props + destructured defaults must not alarm: {findings:#?}"
        );
    }

    #[test]
    fn profile_card_destructured_defaults_single_to_multiline_without_interface_hunk() {
        let patch = "\
diff --git a/apps/pwa/src/screens/ProfileCard.tsx b/apps/pwa/src/screens/ProfileCard.tsx
--- a/apps/pwa/src/screens/ProfileCard.tsx
+++ b/apps/pwa/src/screens/ProfileCard.tsx
@@ -64,2 +64,7 @@
-export function ProfileCard({ profile, onBack }: ProfileCardProps) {
+export function ProfileCard({
+  profile,
+  onBack,
+  limitReached = false,
+  uiLanguage = 'pl',
+}: ProfileCardProps) {
   return <div />;
 }
";
        let findings = analyze_js_ts_breaking_changes(&[patch.to_owned()]);
        assert!(
            findings.is_empty(),
            "single-line -> multiline with defaulted destructured props must not alarm: {findings:#?}"
        );

        let public = analyze_js_ts_public_api_diff(&[patch.to_owned()]);
        assert!(
            public.changed.is_empty() && public.removed.is_empty() && public.added.is_empty(),
            "destructuring defaults on an unchanged Props type leave external signature unchanged: {public:#?}"
        );
    }

    #[test]
    fn profile_card_arrow_and_react_fc_variants_are_non_breaking() {
        let arrow_patch = "\
diff --git a/apps/pwa/src/screens/ProfileCard.tsx b/apps/pwa/src/screens/ProfileCard.tsx
--- a/apps/pwa/src/screens/ProfileCard.tsx
+++ b/apps/pwa/src/screens/ProfileCard.tsx
@@ -64,4 +64,6 @@
 export const ProfileCard = ({
   profile,
   onBack,
+  limitReached = false,
+  uiLanguage = 'pl',
 }: ProfileCardProps) => {
   return <div />;
 };
";
        assert!(
            !has_breaking_signature_change(arrow_patch),
            "arrow component adding destructured defaults must not alarm"
        );

        let fc_patch = "\
diff --git a/apps/pwa/src/screens/ProfileCard.tsx b/apps/pwa/src/screens/ProfileCard.tsx
--- a/apps/pwa/src/screens/ProfileCard.tsx
+++ b/apps/pwa/src/screens/ProfileCard.tsx
@@ -64,4 +64,6 @@
 export const ProfileCard: React.FC<ProfileCardProps> = ({
   profile,
   onBack,
+  limitReached = false,
+  uiLanguage = 'pl',
 }) => {
   return <div />;
 };
";
        assert!(
            !has_breaking_signature_change(fc_patch),
            "React.FC component adding destructured defaults must not alarm"
        );
    }

    // -----------------------------------------------------------------------
    // Case 2: useItemCounts — multiline function adding optional trailing param
    // -----------------------------------------------------------------------

    #[test]
    fn use_item_counts_multiline_optional_trailing_parameter_is_non_breaking() {
        let context_opener_patch = "\
diff --git a/apps/desktop/src/support-panel/useItemCounts.ts b/apps/desktop/src/support-panel/useItemCounts.ts
--- a/apps/desktop/src/support-panel/useItemCounts.ts
+++ b/apps/desktop/src/support-panel/useItemCounts.ts
@@ -10,5 +10,6 @@
 export function useItemCounts(
   a: Foo,
   b: Bar,
+  refreshTrigger?: string,
 ): ItemCounts {
   return { pending: 0 };
 }
";
        let findings = analyze_js_ts_breaking_changes(&[context_opener_patch.to_owned()]);
        assert!(
            findings.is_empty(),
            "multiline function adding optional trailing param (context opener) must not alarm: {findings:#?}"
        );
        let public = analyze_js_ts_public_api_diff(&[context_opener_patch.to_owned()]);
        assert_eq!(
            public.changed.len(),
            1,
            "PUBLIC_API_DIFF still observes the new optional parameter: {public:#?}"
        );

        let single_to_multiline_patch = "\
diff --git a/apps/desktop/src/support-panel/useItemCounts.ts b/apps/desktop/src/support-panel/useItemCounts.ts
--- a/apps/desktop/src/support-panel/useItemCounts.ts
+++ b/apps/desktop/src/support-panel/useItemCounts.ts
@@ -10,2 +10,6 @@
-export function useItemCounts(a: Foo, b: Bar): ItemCounts {
+export function useItemCounts(
+  a: Foo,
+  b: Bar,
+  refreshTrigger?: string,
+): ItemCounts {
   return { pending: 0 };
 }
";
        assert!(
            !has_breaking_signature_change(single_to_multiline_patch),
            "single-line -> multiline adding optional trailing param must not alarm"
        );

        let default_param_patch = "\
diff --git a/apps/desktop/src/support-panel/useItemCounts.ts b/apps/desktop/src/support-panel/useItemCounts.ts
--- a/apps/desktop/src/support-panel/useItemCounts.ts
+++ b/apps/desktop/src/support-panel/useItemCounts.ts
@@ -10,5 +10,6 @@
 export function useItemCounts(
   a: Foo,
   b: Bar,
+  refreshTrigger = '',
 ): ItemCounts {
   return { pending: 0 };
 }
";
        assert!(
            !has_breaking_signature_change(default_param_patch),
            "multiline function adding defaulted trailing param must not alarm"
        );
    }

    // -----------------------------------------------------------------------
    // Case 3: portalLogout — arrow <-> async arrow <-> export async function
    // -----------------------------------------------------------------------

    #[test]
    fn portal_logout_arrow_to_async_arrow_and_async_function_is_non_breaking() {
        let to_async_arrow = "\
diff --git a/apps/desktop/src/auth/ipc.ts b/apps/desktop/src/auth/ipc.ts
--- a/apps/desktop/src/auth/ipc.ts
+++ b/apps/desktop/src/auth/ipc.ts
@@ -137,2 +137,4 @@
-export const portalLogout = (): Promise<PortalStatus> =>
-  invoke<PortalStatus>('portal_logout');
+export const portalLogout = async (): Promise<PortalStatus> => {
+  const status = await invoke<PortalStatus>('portal_logout');
+  return status;
+};
";
        assert!(
            analyze_js_ts_breaking_changes(&[to_async_arrow.to_owned()]).is_empty(),
            "arrow -> async arrow with identical Promise<PortalStatus> return must not alarm"
        );
        let pub_arrow = analyze_js_ts_public_api_diff(&[to_async_arrow.to_owned()]);
        assert!(
            pub_arrow.changed.is_empty()
                && pub_arrow.removed.is_empty()
                && pub_arrow.added.is_empty(),
            "identical Promise<PortalStatus> arrow refactor produces no public API diff: {pub_arrow:#?}"
        );

        let to_async_function = "\
diff --git a/apps/desktop/src/auth/ipc.ts b/apps/desktop/src/auth/ipc.ts
--- a/apps/desktop/src/auth/ipc.ts
+++ b/apps/desktop/src/auth/ipc.ts
@@ -137,2 +137,4 @@
-export const portalLogout = (): Promise<PortalStatus> =>
-  invoke<PortalStatus>('portal_logout');
+export async function portalLogout(): Promise<PortalStatus> {
+  const status = await invoke<PortalStatus>('portal_logout');
+  return status;
+}
";
        assert!(
            analyze_js_ts_breaking_changes(&[to_async_function.to_owned()]).is_empty(),
            "arrow -> export async function with identical Promise<PortalStatus> return must not alarm"
        );
        let pub_fn = analyze_js_ts_public_api_diff(&[to_async_function.to_owned()]);
        assert!(
            pub_fn.changed.is_empty() && pub_fn.removed.is_empty() && pub_fn.added.is_empty(),
            "identical Promise<PortalStatus> arrow -> async function refactor produces no public API diff: {pub_fn:#?}"
        );
    }

    // -----------------------------------------------------------------------
    // Case 4: TrendChart — optional callback property in Props / inline type
    // -----------------------------------------------------------------------

    #[test]
    fn trend_chart_optional_prop_in_interface_and_inline_type_is_non_breaking() {
        let same_file_interface = "\
diff --git a/apps/pwa/src/components/TrendChart.tsx b/apps/pwa/src/components/TrendChart.tsx
--- a/apps/pwa/src/components/TrendChart.tsx
+++ b/apps/pwa/src/components/TrendChart.tsx
@@ -8,4 +8,5 @@
 interface TrendChartProps {
   summary: TrendSummary;
+  onDeleteItem?: (itemId: string) => void;
 }
@@ -30,2 +31,2 @@
-export function TrendChart({ summary }: TrendChartProps) {
+export function TrendChart({ summary, onDeleteItem }: TrendChartProps) {
   return <svg />;
 }
";
        let findings = analyze_js_ts_breaking_changes(&[same_file_interface.to_owned()]);
        assert!(
            findings.is_empty(),
            "adding optional callback to TrendChartProps + destructuring must not alarm: {findings:#?}"
        );

        let exported_interface = same_file_interface.replace(
            " interface TrendChartProps {",
            " export interface TrendChartProps {",
        );
        let findings = analyze_js_ts_breaking_changes(&[exported_interface]);
        assert!(
            findings.is_empty(),
            "adding optional callback to exported TrendChartProps + component must not alarm: {findings:#?}"
        );

        let inline_type = "\
diff --git a/apps/pwa/src/components/TrendChart.tsx b/apps/pwa/src/components/TrendChart.tsx
--- a/apps/pwa/src/components/TrendChart.tsx
+++ b/apps/pwa/src/components/TrendChart.tsx
@@ -30,2 +30,9 @@
-export function TrendChart({ summary }: { summary: TrendSummary }) {
+export function TrendChart({
+  summary,
+  onDeleteItem,
+}: {
+  summary: TrendSummary;
+  onDeleteItem?: (itemId: string) => void;
+}) {
   return <svg />;
 }
";
        let findings = analyze_js_ts_breaking_changes(&[inline_type.to_owned()]);
        assert!(
            findings.is_empty(),
            "adding optional property to inline Props type literal must not alarm: {findings:#?}"
        );

        // Cross-file Props interface in `types.ts` + component in `TrendChart.tsx`
        let types_patch = "\
diff --git a/apps/pwa/src/components/types.ts b/apps/pwa/src/components/types.ts
--- a/apps/pwa/src/components/types.ts
+++ b/apps/pwa/src/components/types.ts
@@ -1,3 +1,4 @@
 export interface TrendChartProps {
   summary: TrendSummary;
+  onDeleteItem?: (itemId: string) => void;
 }
"
        .to_owned();
        let comp_patch = "\
diff --git a/apps/pwa/src/components/TrendChart.tsx b/apps/pwa/src/components/TrendChart.tsx
--- a/apps/pwa/src/components/TrendChart.tsx
+++ b/apps/pwa/src/components/TrendChart.tsx
@@ -10,2 +10,2 @@
-export function TrendChart({ summary }: TrendChartProps) {
+export function TrendChart({ summary, onDeleteItem }: TrendChartProps) {
   return <svg />;
 }
"
        .to_owned();
        let findings = analyze_js_ts_breaking_changes(&[types_patch, comp_patch]);
        assert!(
            findings.is_empty(),
            "cross-file optional TrendChartProps + component destructuring must not alarm: {findings:#?}"
        );
    }

    // -----------------------------------------------------------------------
    // Positive Controls — REAL breaking changes MUST still be detected!
    // -----------------------------------------------------------------------

    #[test]
    fn positive_control_adding_required_parameter_single_and_multiline_is_breaking() {
        let single_line = "\
diff --git a/src/useItemCounts.ts b/src/useItemCounts.ts
--- a/src/useItemCounts.ts
+++ b/src/useItemCounts.ts
@@ -1,3 +1,3 @@
-export function useItemCounts(a: Foo, b: Bar): ItemCounts {
+export function useItemCounts(a: Foo, b: Bar, requiredFlag: boolean): ItemCounts {
   return { pending: 0 };
 }
";
        assert!(
            has_breaking_signature_change(single_line),
            "single-line added required parameter must be breaking"
        );

        let multiline_context_opener = "\
diff --git a/src/useItemCounts.ts b/src/useItemCounts.ts
--- a/src/useItemCounts.ts
+++ b/src/useItemCounts.ts
@@ -1,5 +1,6 @@
 export function useItemCounts(
   a: Foo,
   b: Bar,
+  requiredFlag: boolean,
 ): ItemCounts {
   return { pending: 0 };
 }
";
        assert!(
            has_breaking_signature_change(multiline_context_opener),
            "multiline added required parameter (context opener) must be breaking"
        );

        let multiline_replaced = "\
diff --git a/src/useItemCounts.ts b/src/useItemCounts.ts
--- a/src/useItemCounts.ts
+++ b/src/useItemCounts.ts
@@ -1,4 +1,5 @@
-export function useItemCounts(a: Foo, b: Bar): ItemCounts {
+export function useItemCounts(
+  a: Foo,
+  b: Bar,
+  requiredFlag: boolean,
+): ItemCounts {
   return { pending: 0 };
 }
";
        assert!(
            has_breaking_signature_change(multiline_replaced),
            "single-line -> multiline added required parameter must be breaking"
        );
    }

    #[test]
    fn positive_control_adding_required_prop_to_component_is_breaking() {
        let inline_required = "\
diff --git a/src/TrendChart.tsx b/src/TrendChart.tsx
--- a/src/TrendChart.tsx
+++ b/src/TrendChart.tsx
@@ -1,2 +1,9 @@
-export function TrendChart({ summary }: { summary: TrendSummary }) {
+export function TrendChart({
+  summary,
+  onDeleteItem,
+}: {
+  summary: TrendSummary;
+  onDeleteItem: (itemId: string) => void;
+}) {
   return <svg />;
 }
";
        assert!(
            has_breaking_signature_change(inline_required),
            "inline required property on component Props must be breaking"
        );

        let interface_required = "\
diff --git a/src/TrendChart.tsx b/src/TrendChart.tsx
--- a/src/TrendChart.tsx
+++ b/src/TrendChart.tsx
@@ -1,4 +1,5 @@
 interface TrendChartProps {
   summary: TrendSummary;
+  onDeleteItem: (itemId: string) => void;
 }
@@ -10,2 +11,2 @@
-export function TrendChart({ summary }: TrendChartProps) {
+export function TrendChart({ summary, onDeleteItem }: TrendChartProps) {
   return <svg />;
 }
";
        assert!(
            has_breaking_signature_change(interface_required),
            "required property added to Props interface must be breaking"
        );

        let interface_required_even_with_default = "\
diff --git a/src/ProfileCard.tsx b/src/ProfileCard.tsx
--- a/src/ProfileCard.tsx
+++ b/src/ProfileCard.tsx
@@ -1,4 +1,5 @@
 interface ProfileCardProps {
   profile: Profile;
+  limitReached: boolean;
 }
@@ -10,2 +11,2 @@
-export function ProfileCard({ profile }: ProfileCardProps) {
+export function ProfileCard({ profile, limitReached = false }: ProfileCardProps) {
   return <div />;
 }
";
        assert!(
            has_breaking_signature_change(interface_required_even_with_default),
            "required field (without `?`) on Props interface breaks TS callers even with a destructuring default"
        );

        let untyped_no_default = "\
diff --git a/src/Widget.jsx b/src/Widget.jsx
--- a/src/Widget.jsx
+++ b/src/Widget.jsx
@@ -1,2 +1,2 @@
-export function Widget({ title }) {
+export function Widget({ title, subtitle }) {
   return <div />;
 }
";
        assert!(
            has_breaking_signature_change(untyped_no_default),
            "untyped destructured prop without default must remain breaking"
        );

        let unknown_props_no_default = "\
diff --git a/src/Widget.tsx b/src/Widget.tsx
--- a/src/Widget.tsx
+++ b/src/Widget.tsx
@@ -1,2 +1,2 @@
-export function Widget({ title }: WidgetProps) {
+export function Widget({ title, requiredProp }: WidgetProps) {
   return <div />;
 }
";
        assert!(
            has_breaking_signature_change(unknown_props_no_default),
            "newly destructured prop without default or visible optionality in Props must remain breaking"
        );
    }

    #[test]
    fn positive_control_removing_reordering_or_changing_parameter_types_is_breaking() {
        for (label, patch) in [
            (
                "removed parameter",
                "\
diff --git a/src/api.ts b/src/api.ts
--- a/src/api.ts
+++ b/src/api.ts
@@ -1,2 +1,2 @@
-export function compute(a: Foo, b: Bar): number {
+export function compute(a: Foo): number {
   return 0;
 }
",
            ),
            (
                "reordered distinct-type parameters",
                "\
diff --git a/src/api.ts b/src/api.ts
--- a/src/api.ts
+++ b/src/api.ts
@@ -1,2 +1,2 @@
-export function compute(a: Foo, b: Bar): number {
+export function compute(b: Bar, a: Foo): number {
   return 0;
 }
",
            ),
            (
                "reordered same-type parameters",
                "\
diff --git a/src/api.ts b/src/api.ts
--- a/src/api.ts
+++ b/src/api.ts
@@ -1,2 +1,2 @@
-export function copyRange(from: string, to: string): void {
+export function copyRange(to: string, from: string): void {
 }
",
            ),
            (
                "changed parameter type",
                "\
diff --git a/src/api.ts b/src/api.ts
--- a/src/api.ts
+++ b/src/api.ts
@@ -1,2 +1,2 @@
-export function load(id: string): Promise<Item> {
+export function load(id: number): Promise<Item> {
   return fetchItem(id);
 }
",
            ),
            (
                "tightened optional parameter to required",
                "\
diff --git a/src/api.ts b/src/api.ts
--- a/src/api.ts
+++ b/src/api.ts
@@ -1,2 +1,2 @@
-export function load(id: string, force?: boolean): Promise<Item> {
+export function load(id: string, force: boolean): Promise<Item> {
   return fetchItem(id);
 }
",
            ),
        ] {
            assert!(
                has_breaking_signature_change(patch),
                "{label} must be detected as breaking"
            );
        }
    }

    #[test]
    fn positive_control_changing_return_type_or_sync_to_async_is_breaking() {
        for (label, patch) in [
            (
                "Promise<PortalStatus> -> Promise<void>",
                "\
diff --git a/apps/desktop/src/auth/ipc.ts b/apps/desktop/src/auth/ipc.ts
--- a/apps/desktop/src/auth/ipc.ts
+++ b/apps/desktop/src/auth/ipc.ts
@@ -1,2 +1,3 @@
-export const portalLogout = (): Promise<PortalStatus> =>
-  invoke<PortalStatus>('portal_logout');
+export async function portalLogout(): Promise<void> {
+  await invoke('portal_logout');
+}
",
            ),
            (
                "Promise<PortalStatus> -> Promise<string>",
                "\
diff --git a/apps/desktop/src/auth/ipc.ts b/apps/desktop/src/auth/ipc.ts
--- a/apps/desktop/src/auth/ipc.ts
+++ b/apps/desktop/src/auth/ipc.ts
@@ -1,2 +1,3 @@
-export const portalLogout = (): Promise<PortalStatus> =>
-  invoke<PortalStatus>('portal_logout');
+export const portalLogout = async (): Promise<string> => {
+  return 'ok';
+};
",
            ),
            (
                "sync string -> async string",
                "\
diff --git a/src/api.ts b/src/api.ts
--- a/src/api.ts
+++ b/src/api.ts
@@ -1,2 +1,2 @@
-export function getName(): string {
+export async function getName(): string {
   return 'x';
 }
",
            ),
            (
                "sync untyped -> async untyped",
                "\
diff --git a/src/api.ts b/src/api.ts
--- a/src/api.ts
+++ b/src/api.ts
@@ -1,2 +1,2 @@
-export const getName = () => 'x';
+export const getName = async () => 'x';
",
            ),
        ] {
            assert!(
                has_breaking_signature_change(patch),
                "{label} must be detected as breaking"
            );
        }
    }

    #[test]
    fn w2_portal_logout_void_arrow_to_async_block_and_return_await_semantics() {
        for (label, patch) in [
            (
                "arrow invoke<void> -> async function awaiting invoke<void> without return",
                "\
diff --git a/apps/desktop/src/auth/ipc.ts b/apps/desktop/src/auth/ipc.ts
--- a/apps/desktop/src/auth/ipc.ts
+++ b/apps/desktop/src/auth/ipc.ts
@@ -1,2 +1,3 @@
 import { invoke } from '@tauri-apps/api/core';
-export const portalLogout = (token: string) => invoke<void>('portal_logout', { token });
+export async function portalLogout(token: string) {
+  await invoke<void>('portal_logout', { token });
+}
",
            ),
            (
                "arrow invoke<User> -> async function returning await invoke<User>",
                "\
diff --git a/apps/desktop/src/auth/ipc.ts b/apps/desktop/src/auth/ipc.ts
--- a/apps/desktop/src/auth/ipc.ts
+++ b/apps/desktop/src/auth/ipc.ts
@@ -1,2 +1,3 @@
 import { invoke } from '@tauri-apps/api/core';
-export const loadUser = (id: string) => invoke<User>('load_user', { id });
+export async function loadUser(id: string) {
+  return await invoke<User>('load_user', { id });
+}
",
            ),
        ] {
            assert!(
                !has_breaking_signature_change(patch),
                "{label} must be compatible (0 breaking)"
            );
        }

        for (label, patch) in [
            (
                "unimported invoke arrow -> async function stays conservative",
                "\
diff --git a/apps/desktop/src/auth/ipc.ts b/apps/desktop/src/auth/ipc.ts
--- a/apps/desktop/src/auth/ipc.ts
+++ b/apps/desktop/src/auth/ipc.ts
@@ -1,2 +1,3 @@
-export const loadUser = (id: string) => invoke<User>('load_user', { id });
+export async function loadUser(id: string) {
+  return await invoke<User>('load_user', { id });
+}
",
            ),
            (
                "shadowed fetch import does not infer Promise<Response>",
                "\
diff --git a/src/api.ts b/src/api.ts
--- a/src/api.ts
+++ b/src/api.ts
@@ -1,2 +1,4 @@
 import { fetch } from './sync-fetch';
-export const loadUser = (id: string) => fetch(id);
+export async function loadUser(id: string) {
+  return await fetch(id);
+}
",
            ),
            (
                "shadowed Promise binding does not infer Promise<string>",
                "\
diff --git a/src/api.ts b/src/api.ts
--- a/src/api.ts
+++ b/src/api.ts
@@ -1,2 +1,4 @@
 const Promise = FakePromise;
-export const loadUser = () => Promise.resolve('ok');
+export async function loadUser() {
+  return await Promise.resolve('ok');
+}
",
            ),
            (
                "untyped default literal type change even with Tauri invoke",
                "\
diff --git a/src/api.ts b/src/api.ts
--- a/src/api.ts
+++ b/src/api.ts
@@ -1,2 +1,4 @@
 import { invoke } from '@tauri-apps/api/core';
-export const listItems = (limit = 10) => invoke<Item[]>('list_items', { limit });
+export async function listItems(limit = '10') {
+  return await invoke<Item[]>('list_items', { limit });
+}
",
            ),
            (
                "arrow invoke<User> -> async function dropping return (Promise<User> vs Promise<void>)",
                "\
diff --git a/apps/desktop/src/auth/ipc.ts b/apps/desktop/src/auth/ipc.ts
--- a/apps/desktop/src/auth/ipc.ts
+++ b/apps/desktop/src/auth/ipc.ts
@@ -1,2 +1,3 @@
-export const loadUser = (id: string) => invoke<User>('load_user', { id });
+export async function loadUser(id: string) {
+  await invoke<User>('load_user', { id });
+}
",
            ),
            (
                "differing inferred returns under identical legacy headers",
                "\
diff --git a/src/api.ts b/src/api.ts
--- a/src/api.ts
+++ b/src/api.ts
@@ -1,2 +1,2 @@
-export const getValue = () => Promise.resolve('a');
+export const getValue = () => Promise.resolve(1);
",
            ),
            (
                "sync -> async with unannotated body",
                "\
diff --git a/src/api.ts b/src/api.ts
--- a/src/api.ts
+++ b/src/api.ts
@@ -1,2 +1,3 @@
-export function ping(id: string) { return id; }
+export async function ping(id: string) {
+  await invoke<void>('ping', { id });
+}
",
            ),
            (
                "added required param",
                "\
diff --git a/src/api.ts b/src/api.ts
--- a/src/api.ts
+++ b/src/api.ts
@@ -1,2 +1,3 @@
-export const portalLogout = (token: string) => invoke<void>('portal_logout', { token });
+export async function portalLogout(token: string, force: boolean) {
+  await invoke<void>('portal_logout', { token, force });
+}
",
            ),
            (
                "truncated async block hunk stays conservative",
                "\
diff --git a/apps/desktop/src/auth/ipc.ts b/apps/desktop/src/auth/ipc.ts
--- a/apps/desktop/src/auth/ipc.ts
+++ b/apps/desktop/src/auth/ipc.ts
@@ -1,2 +1,2 @@
-export const portalLogout = (token: string) => invoke<void>('portal_logout', { token });
+export async function portalLogout(token: string) {
+  await invoke<void>('portal_logout', { token });
",
            ),
        ] {
            assert!(
                has_breaking_signature_change(patch),
                "{label} must remain breaking"
            );
        }
    }

    // The four tests below were written during a read-only review of PR #132.
    // NOT RUN: no compiler was allowed. Each is expected to fail at dcc2e45.

    #[test]
    fn review132_inferred_promise_must_not_trust_a_local_invoke_binding() {
        // `./sync-bridge` returns the value itself, so importers see
        // `User` become `Promise<User>`.
        let patch = "\
diff --git a/src/api.ts b/src/api.ts
--- a/src/api.ts
+++ b/src/api.ts
@@ -1,2 +1,4 @@
-import { invoke } from './sync-bridge';
-export const loadUser = (id: string) => invoke<User>('load_user', { id });
+import { invoke } from './async-bridge';
+export async function loadUser(id: string) {
+  return await invoke<User>('load_user', { id });
+}
";
        assert!(
            has_breaking_signature_change(patch),
            "the callee name alone does not prove that the old export returned a promise"
        );
    }

    #[test]
    fn review132_untyped_default_value_type_change_is_breaking() {
        let patch = "\
diff --git a/src/api.ts b/src/api.ts
--- a/src/api.ts
+++ b/src/api.ts
@@ -1,1 +1,3 @@
-export const listItems = (limit = 10) => invoke<Item[]>('list_items', { limit });
+export async function listItems(limit = '10') {
+  return await invoke<Item[]>('list_items', { limit });
+}
";
        assert!(
            has_breaking_signature_change(patch),
            "the parameter type is inferred from its default: number became string"
        );
    }

    #[test]
    fn review132_dropped_destructuring_default_is_breaking() {
        let patch = "\
diff --git a/src/api.js b/src/api.js
--- a/src/api.js
+++ b/src/api.js
@@ -1,1 +1,3 @@
-export const ping = ({ limit = 10 }) => fetch(`/ping?limit=${limit}`);
+export async function ping({ limit }) {
+  return await fetch(`/ping?limit=${limit}`);
+}
";
        assert!(
            has_breaking_signature_change(patch),
            "callers could omit `limit` before the change"
        );
    }

    #[test]
    fn review132_body_only_edit_under_an_unchanged_header_is_not_breaking() {
        let patch = "\
diff --git a/src/api.ts b/src/api.ts
--- a/src/api.ts
+++ b/src/api.ts
@@ -1,3 +1,4 @@
 export async function save(id: string) {
+  if (!id) return;
   await invoke<void>('save', { id });
 }
";
        let findings = analyze_js_ts_breaking_changes(&[patch.to_owned()]);
        assert!(
            findings.is_empty(),
            "both sides return Promise<void>: {findings:#?}"
        );
    }

    // The two tests below were written during a read-only review of PR #133.
    // NOT RUN: no compiler was allowed. Each is expected to fail at b0f8060
    // and to pass on fee75e56.

    #[test]
    fn review133_optional_parameter_with_a_guard_is_not_breaking() {
        let patch = "\
diff --git a/src/api.ts b/src/api.ts
--- a/src/api.ts
+++ b/src/api.ts
@@ -1,3 +1,4 @@
-export async function save(id: string) {
+export async function save(id: string, dryRun = false) {
+  if (dryRun) return;
   await api.post(id);
 }
";
        assert!(
            !has_breaking_signature_change(patch),
            "an optional trailing parameter keeps every caller working"
        );
    }

    #[test]
    fn review133_default_moved_to_a_constant_is_not_breaking() {
        let patch = "\
diff --git a/src/api.ts b/src/api.ts
--- a/src/api.ts
+++ b/src/api.ts
@@ -1,3 +1,3 @@
-export function listItems(limit = 10) {
+export function listItems(limit = DEFAULT_LIMIT) {
   return load(limit);
 }
";
        assert!(
            !has_breaking_signature_change(patch),
            "the type of the new default is unknown, not different"
        );
    }

    #[test]
    fn review133_default_literal_vs_constant_and_array_controls() {
        let destructured_to_constant = "\
diff --git a/src/api.js b/src/api.js
--- a/src/api.js
+++ b/src/api.js
@@ -1,3 +1,3 @@
-export function badge({ size = 'md' }) {
+export function badge({ size = DEFAULT_SIZE }) {
   return render(size);
 }
";
        assert!(
            !has_breaking_signature_change(destructured_to_constant),
            "moving a destructured default into a constant must stay silent"
        );

        let number_to_array = "\
diff --git a/src/api.ts b/src/api.ts
--- a/src/api.ts
+++ b/src/api.ts
@@ -1,3 +1,3 @@
-export function listItems(limit = 10) {
+export function listItems(limit = []) {
   return load(limit);
 }
";
        assert!(
            has_breaking_signature_change(number_to_array),
            "number default changed to array literal must stay breaking"
        );
    }
}
