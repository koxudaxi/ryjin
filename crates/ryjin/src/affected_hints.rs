//! Static dynamic-import, patch-target, and resource/file-relative hint extraction
//! built on `heki_semantic::load_hints` and `heki_ast`.

use heki_ast::raw_ast::visitor::{self, Visitor};
use heki_ast::raw_ast::{Expr, Number, Operator, Stmt};
use heki_ast::{ParsedModule, Ranged};
use heki_semantic::{HintText, LoadHint, LoadKind, SemanticModel, resolve_relative_module};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct CachedLoadHint {
    pub kind: CachedLoadKind,
    pub is_prefix: bool,
    pub text: String,
    pub anchor: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) enum CachedLoadKind {
    Import,
    File,
    Resource,
    PatchTarget,
    FileRelativePath,
}

pub(crate) fn extract_load_hints(
    model: &SemanticModel,
    parsed: &ParsedModule,
) -> Vec<CachedLoadHint> {
    let mut hints: Vec<CachedLoadHint> = model
        .load_hints(parsed)
        .into_iter()
        .filter_map(|h: LoadHint| {
            let (kind, (is_prefix, text)) = match h.kind {
                LoadKind::Import => (CachedLoadKind::Import, split_hint_text(h.text)),
                LoadKind::Open | LoadKind::Path => (CachedLoadKind::File, split_hint_text(h.text)),
                LoadKind::Resource => (CachedLoadKind::Resource, split_hint_text(h.text)),
                LoadKind::PathFromFile => {
                    (CachedLoadKind::FileRelativePath, split_hint_text(h.text))
                }
                LoadKind::PatchTarget => (CachedLoadKind::PatchTarget, split_hint_text(h.text)),
                _ => return None,
            };
            Some(CachedLoadHint {
                kind,
                is_prefix,
                text,
                anchor: h.anchor,
            })
        })
        .collect();

    let mut scanner = ExtraHintsVisitor::new(model);
    for stmt in parsed.suite() {
        scanner.visit_stmt(stmt);
    }
    let top_vars = scanner.rel_vars.clone();
    scanner.flush_unextended_rel_vars(&top_vars);
    for extra in scanner.hints {
        if !hints.contains(&extra) {
            hints.push(extra);
        }
    }
    hints
}

fn split_hint_text(t: HintText) -> (bool, String) {
    match t {
        HintText::Literal(s) => (false, s),
        HintText::Prefix(s) => (true, s),
    }
}

#[derive(Debug, Clone)]
struct RelPathVal {
    parent_hops: usize,
    segments: Vec<String>,
    is_prefix: bool,
}

impl RelPathVal {
    fn to_hint(&self) -> Option<CachedLoadHint> {
        if self.segments.is_empty() {
            return None;
        }
        let mut parts: Vec<String> = Vec::new();
        for _ in 1..self.parent_hops {
            parts.push("..".to_string());
        }
        for seg in &self.segments {
            let norm = seg.replace('\\', "/");
            for p in norm.split('/').filter(|s| !s.is_empty() && *s != ".") {
                parts.push(p.to_string());
            }
        }
        if parts.is_empty() {
            return None;
        }
        Some(CachedLoadHint {
            kind: CachedLoadKind::FileRelativePath,
            is_prefix: self.is_prefix,
            text: parts.join("/"),
            anchor: None,
        })
    }
}

struct ExtraHintsVisitor<'m> {
    model: &'m SemanticModel,
    aliases: FxHashMap<String, String>,
    imported_roots: FxHashSet<String>,
    rel_vars: FxHashMap<String, RelPathVal>,
    extended_rel_vars: FxHashSet<String>,
    hints: Vec<CachedLoadHint>,
}

impl<'m> ExtraHintsVisitor<'m> {
    fn new(model: &'m SemanticModel) -> Self {
        let mut aliases = FxHashMap::default();
        let mut imported_roots = FxHashSet::default();
        for imp in &model.imports {
            if imp.in_type_checking || imp.level > 0 {
                continue;
            }
            let full = if imp.is_from {
                match &imp.module {
                    Some(m) => format!("{m}.{}", imp.imported_name),
                    None => imp.imported_name.clone(),
                }
            } else {
                imp.module
                    .clone()
                    .unwrap_or_else(|| imp.imported_name.clone())
            };
            if imp.scope.0 == 0 {
                aliases.insert(imp.bound_name.clone(), full);
                imported_roots.insert(imp.bound_name.clone());
            }
        }
        Self {
            model,
            aliases,
            imported_roots,
            rel_vars: FxHashMap::default(),
            extended_rel_vars: FxHashSet::default(),
            hints: Vec::new(),
        }
    }

    fn flush_unextended_rel_vars(&mut self, scope_vars: &FxHashMap<String, RelPathVal>) {
        for (name, val) in scope_vars {
            if !self.extended_rel_vars.contains(name)
                && let Some(hint) = val.to_hint()
            {
                self.hints.push(hint);
            }
        }
    }

    fn mark_base_var_extended(&mut self, expr: &Expr) {
        if let Expr::Name(n) = expr {
            self.extended_rel_vars.insert(n.id.to_string());
        }
    }

    fn resolve_dotted(&self, expr: &Expr) -> Option<String> {
        match expr {
            Expr::Name(n) => Some(
                self.aliases
                    .get(n.id.as_str())
                    .cloned()
                    .unwrap_or_else(|| n.id.to_string()),
            ),
            Expr::Attribute(a) => Some(format!("{}.{}", self.resolve_dotted(&a.value)?, a.attr)),
            _ => None,
        }
    }

    fn root_name(expr: &Expr) -> Option<&str> {
        match expr {
            Expr::Name(n) => Some(n.id.as_str()),
            Expr::Attribute(a) => Self::root_name(&a.value),
            _ => None,
        }
    }

    fn is_dunder_file(expr: &Expr) -> bool {
        matches!(expr, Expr::Name(n) if n.id.as_str() == "__file__")
    }

    fn is_path_of_file(&self, expr: &Expr) -> bool {
        match expr {
            Expr::Call(call) => {
                if let Some(dotted) = self.resolve_dotted(&call.func)
                    && matches!(
                        dotted.as_str(),
                        "Path"
                            | "pathlib.Path"
                            | "PurePath"
                            | "pathlib.PurePath"
                            | "PosixPath"
                            | "pathlib.PosixPath"
                            | "WindowsPath"
                            | "pathlib.WindowsPath"
                    )
                    && call.arguments.args.len() == 1
                {
                    return Self::is_dunder_file(&call.arguments.args[0])
                        || self.is_abspath_of_file(&call.arguments.args[0]);
                }
                if let Expr::Attribute(attr) = &*call.func
                    && matches!(attr.attr.as_str(), "resolve" | "absolute")
                    && call.arguments.args.is_empty()
                {
                    return self.is_path_of_file(&attr.value);
                }
                false
            }
            _ => false,
        }
    }

    fn is_abspath_of_file(&self, expr: &Expr) -> bool {
        let Expr::Call(call) = expr else {
            return false;
        };
        let Some(dotted) = self.resolve_dotted(&call.func) else {
            return false;
        };
        matches!(
            dotted.as_str(),
            "os.path.abspath" | "os.path.realpath" | "abspath" | "realpath"
        ) && call.arguments.args.len() == 1
            && (Self::is_dunder_file(&call.arguments.args[0])
                || self.is_abspath_of_file(&call.arguments.args[0]))
    }

    fn resolve_file_rel_path(&mut self, expr: &Expr) -> Option<RelPathVal> {
        match expr {
            Expr::Name(n) => self.rel_vars.get(n.id.as_str()).cloned(),
            Expr::Attribute(attr) if attr.attr.as_str() == "parent" => {
                if self.is_path_of_file(&attr.value) {
                    return Some(RelPathVal {
                        parent_hops: 1,
                        segments: Vec::new(),
                        is_prefix: false,
                    });
                }
                let mut base = self.resolve_file_rel_path(&attr.value)?;
                self.mark_base_var_extended(&attr.value);
                if base.segments.is_empty() {
                    base.parent_hops += 1;
                } else {
                    base.segments.pop();
                }
                Some(base)
            }
            Expr::Subscript(sub) => {
                let Expr::Attribute(attr) = &*sub.value else {
                    return None;
                };
                if attr.attr.as_str() == "parents"
                    && self.is_path_of_file(&attr.value)
                    && let Expr::NumberLiteral(num) = &*sub.slice
                    && let Number::Int(iv) = &num.value
                    && let Some(idx) = iv.as_usize()
                {
                    return Some(RelPathVal {
                        parent_hops: idx + 1,
                        segments: Vec::new(),
                        is_prefix: false,
                    });
                }
                None
            }
            Expr::BinOp(bin) if matches!(bin.op, Operator::Div) => {
                let mut base = self.resolve_file_rel_path(&bin.left)?;
                self.mark_base_var_extended(&bin.left);
                match &*bin.right {
                    Expr::StringLiteral(sl) => {
                        let s = sl.value.to_str().trim();
                        if !s.is_empty() {
                            base.segments.push(s.to_string());
                        }
                    }
                    _ => {
                        base.is_prefix = true;
                    }
                }
                Some(base)
            }
            Expr::Call(call) => {
                if let Expr::Attribute(attr) = &*call.func {
                    if attr.attr.as_str() == "with_name" && self.is_path_of_file(&attr.value) {
                        if let Some(Expr::StringLiteral(sl)) = call.arguments.args.first() {
                            let s = sl.value.to_str().trim();
                            if !s.is_empty() {
                                return Some(RelPathVal {
                                    parent_hops: 1,
                                    segments: vec![s.to_string()],
                                    is_prefix: false,
                                });
                            }
                        }
                        return None;
                    }
                    if attr.attr.as_str() == "joinpath"
                        && let Some(mut base) = self.resolve_file_rel_path(&attr.value)
                    {
                        self.mark_base_var_extended(&attr.value);
                        for arg in &call.arguments.args {
                            if let Expr::StringLiteral(sl) = arg {
                                let s = sl.value.to_str().trim();
                                if !s.is_empty() {
                                    base.segments.push(s.to_string());
                                }
                            } else {
                                base.is_prefix = true;
                                break;
                            }
                        }
                        return Some(base);
                    }
                    if matches!(attr.attr.as_str(), "resolve" | "absolute")
                        && call.arguments.args.is_empty()
                    {
                        return self.resolve_file_rel_path(&attr.value);
                    }
                }
                let dotted = self.resolve_dotted(&call.func)?;
                if matches!(dotted.as_str(), "os.path.dirname" | "dirname")
                    && call.arguments.args.len() == 1
                {
                    let arg = &call.arguments.args[0];
                    if Self::is_dunder_file(arg) || self.is_abspath_of_file(arg) {
                        return Some(RelPathVal {
                            parent_hops: 1,
                            segments: Vec::new(),
                            is_prefix: false,
                        });
                    }
                    if let Some(mut inner) = self.resolve_file_rel_path(arg) {
                        self.mark_base_var_extended(arg);
                        if inner.segments.is_empty() {
                            inner.parent_hops += 1;
                        } else {
                            inner.segments.pop();
                        }
                        return Some(inner);
                    }
                }
                if matches!(
                    dotted.as_str(),
                    "Path" | "pathlib.Path" | "PurePath" | "pathlib.PurePath"
                ) && !call.arguments.args.is_empty()
                    && let Some(mut base) = self.resolve_file_rel_path(&call.arguments.args[0])
                {
                    self.mark_base_var_extended(&call.arguments.args[0]);
                    for arg in &call.arguments.args[1..] {
                        if let Expr::StringLiteral(sl) = arg {
                            let s = sl.value.to_str().trim();
                            if !s.is_empty() {
                                base.segments.push(s.to_string());
                            }
                        } else {
                            base.is_prefix = true;
                            break;
                        }
                    }
                    return Some(base);
                }
                if matches!(dotted.as_str(), "os.path.join" | "join")
                    && !call.arguments.args.is_empty()
                    && let Some(mut base) = self.resolve_file_rel_path(&call.arguments.args[0])
                {
                    self.mark_base_var_extended(&call.arguments.args[0]);
                    for arg in &call.arguments.args[1..] {
                        if let Expr::StringLiteral(sl) = arg {
                            let s = sl.value.to_str().trim();
                            if !s.is_empty() {
                                base.segments.push(s.to_string());
                            }
                        } else {
                            base.is_prefix = true;
                            break;
                        }
                    }
                    return Some(base);
                }
                None
            }
            _ => None,
        }
    }

    fn push_patch_target(&mut self, raw: &str) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return;
        }
        self.hints.push(CachedLoadHint {
            kind: CachedLoadKind::PatchTarget,
            is_prefix: false,
            text: trimmed.to_string(),
            anchor: None,
        });
    }

    fn inspect_patch_call(&mut self, call: &heki_ast::raw_ast::ExprCall) {
        let Some(dotted) = self.resolve_dotted(&call.func) else {
            return;
        };
        let is_direct_patch = matches!(
            dotted.as_str(),
            "unittest.mock.patch"
                | "mock.patch"
                | "mocker.patch"
                | "class_mocker.patch"
                | "module_mocker.patch"
                | "session_mocker.patch"
                | "unittest.mock.patch.dict"
                | "mock.patch.dict"
                | "mocker.patch.dict"
        ) || dotted.ends_with(".mock.patch")
            || dotted.ends_with(".mocker.patch");

        if is_direct_patch {
            let target_expr = call.arguments.args.first().or_else(|| {
                call.arguments
                    .keywords
                    .iter()
                    .find(|kw| kw.arg.as_deref() == Some("target"))
                    .map(|kw| &kw.value)
            });
            if let Some(Expr::StringLiteral(sl)) = target_expr {
                self.push_patch_target(sl.value.to_str());
            }
            return;
        }

        let is_patch_object = matches!(
            dotted.as_str(),
            "unittest.mock.patch.object"
                | "mock.patch.object"
                | "mocker.patch.object"
                | "class_mocker.patch.object"
                | "module_mocker.patch.object"
                | "session_mocker.patch.object"
        ) || dotted.ends_with(".mock.patch.object")
            || dotted.ends_with(".mocker.patch.object");

        if is_patch_object {
            let target_expr = call.arguments.args.first().or_else(|| {
                call.arguments
                    .keywords
                    .iter()
                    .find(|kw| kw.arg.as_deref() == Some("target"))
                    .map(|kw| &kw.value)
            });
            let attr_expr = call.arguments.args.get(1).or_else(|| {
                call.arguments
                    .keywords
                    .iter()
                    .find(|kw| kw.arg.as_deref() == Some("attribute"))
                    .map(|kw| &kw.value)
            });
            if let Some(texpr) = target_expr {
                if let Expr::StringLiteral(sl) = texpr {
                    let base = sl.value.to_str().trim();
                    if let Some(Expr::StringLiteral(al)) = attr_expr {
                        self.push_patch_target(&format!("{base}.{}", al.value.to_str().trim()));
                    } else {
                        self.push_patch_target(base);
                    }
                } else if let Some(root) = Self::root_name(texpr)
                    && self.imported_roots.contains(root)
                    && let Some(resolved) = self.resolve_dotted(texpr)
                {
                    if let Some(Expr::StringLiteral(al)) = attr_expr {
                        self.push_patch_target(&format!("{resolved}.{}", al.value.to_str().trim()));
                    } else {
                        self.push_patch_target(&resolved);
                    }
                }
            }
            return;
        }

        let is_monkeypatch_attr = matches!(
            dotted.as_str(),
            "monkeypatch.setattr" | "monkeypatch.delattr"
        ) || dotted.ends_with(".monkeypatch.setattr")
            || dotted.ends_with(".monkeypatch.delattr");

        if is_monkeypatch_attr {
            let target_expr = call.arguments.args.first().or_else(|| {
                call.arguments
                    .keywords
                    .iter()
                    .find(|kw| kw.arg.as_deref() == Some("target"))
                    .map(|kw| &kw.value)
            });
            let name_expr = call.arguments.args.get(1).or_else(|| {
                call.arguments
                    .keywords
                    .iter()
                    .find(|kw| kw.arg.as_deref() == Some("name"))
                    .map(|kw| &kw.value)
            });
            if let Some(texpr) = target_expr {
                if let Expr::StringLiteral(sl) = texpr {
                    let s = sl.value.to_str().trim();
                    if s.contains('.') || s.contains(':') {
                        self.push_patch_target(s);
                    }
                } else if let Some(root) = Self::root_name(texpr)
                    && self.imported_roots.contains(root)
                    && let Some(resolved) = self.resolve_dotted(texpr)
                {
                    if let Some(Expr::StringLiteral(nl)) = name_expr {
                        self.push_patch_target(&format!("{resolved}.{}", nl.value.to_str().trim()));
                    } else {
                        self.push_patch_target(&resolved);
                    }
                }
            }
        }
    }
}

impl<'a, 'm> Visitor<'a> for ExtraHintsVisitor<'m> {
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        let start = stmt.range().start().to_u32();
        if self.model.in_type_checking(start) {
            return;
        }
        match stmt {
            Stmt::Import(im) => {
                for a in &im.names {
                    let bound = a
                        .asname
                        .as_ref()
                        .map(|n| n.as_str())
                        .unwrap_or_else(|| a.name.split('.').next().unwrap_or(""));
                    self.aliases.insert(bound.to_string(), a.name.to_string());
                    self.imported_roots.insert(bound.to_string());
                }
            }
            Stmt::ImportFrom(im) if im.level == 0 => {
                let mod_name = im.module.as_deref().unwrap_or("");
                for a in &im.names {
                    let bound = a.asname.as_ref().unwrap_or(&a.name).as_str();
                    let full = if mod_name.is_empty() {
                        a.name.to_string()
                    } else {
                        format!("{mod_name}.{}", a.name)
                    };
                    self.aliases.insert(bound.to_string(), full);
                    self.imported_roots.insert(bound.to_string());
                }
            }
            Stmt::Assign(a) => {
                if a.targets.len() == 1
                    && let Expr::Name(n) = &a.targets[0]
                    && let Some(rel) = self.resolve_file_rel_path(&a.value)
                {
                    self.rel_vars.insert(n.id.to_string(), rel);
                    return;
                }
                visitor::walk_stmt(self, stmt);
            }
            Stmt::AnnAssign(a) => {
                if let Expr::Name(n) = a.target.as_ref()
                    && let Some(ref val) = a.value
                    && let Some(rel) = self.resolve_file_rel_path(val)
                {
                    self.rel_vars.insert(n.id.to_string(), rel);
                    return;
                }
                visitor::walk_stmt(self, stmt);
            }
            Stmt::FunctionDef(_) | Stmt::ClassDef(_) => {
                let saved_aliases = self.aliases.clone();
                let saved_roots = self.imported_roots.clone();
                let saved_vars = self.rel_vars.clone();
                let saved_ext = self.extended_rel_vars.clone();
                visitor::walk_stmt(self, stmt);
                let local_only: FxHashMap<String, RelPathVal> = self
                    .rel_vars
                    .iter()
                    .filter(|(k, _)| !saved_vars.contains_key(*k))
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                self.flush_unextended_rel_vars(&local_only);
                self.aliases = saved_aliases;
                self.imported_roots = saved_roots;
                self.rel_vars = saved_vars;
                self.extended_rel_vars = saved_ext;
            }
            _ => visitor::walk_stmt(self, stmt),
        }
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        let start = expr.range().start().to_u32();
        if self.model.in_type_checking(start) {
            return;
        }
        if let Expr::Call(call) = expr {
            self.inspect_patch_call(call);
        }
        if let Some(rel) = self.resolve_file_rel_path(expr) {
            if let Some(hint) = rel.to_hint() {
                self.hints.push(hint);
            }
            // Do not walk into sub-expressions of a resolved path chain to avoid
            // emitting overly-broad directory prefixes alongside the full path.
            return;
        }
        visitor::walk_expr(self, expr);
    }
}

fn normalize_hint_rel(raw: &str) -> String {
    let mut s = raw.replace('\\', "/");
    while let Some(rest) = s.strip_prefix("./") {
        s = rest.to_string();
    }
    s.trim_start_matches('/').to_string()
}

fn normalize_lexical_join(base_dir: &str, rel: &str) -> String {
    let mut stack: Vec<&str> = Vec::new();
    for part in base_dir.split('/').filter(|p| !p.is_empty() && *p != ".") {
        stack.push(part);
    }
    for part in rel.split('/').filter(|p| !p.is_empty() && *p != ".") {
        if part == ".." {
            stack.pop();
        } else {
            stack.push(part);
        }
    }
    stack.join("/")
}

/// Extract `(whole_package, [(pkg, sym), ...])` keys from a `PatchTarget` hint text
/// for disabling pure-barrel re-export forwarding on patched symbols or packages.
pub(crate) fn patch_target_keys(text: &str) -> (Option<String>, Vec<(String, String)>) {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return (None, Vec::new());
    }
    let mut pairs = Vec::new();
    let (mod_part, attr_part) = match trimmed.split_once(':') {
        Some((m, a)) => (m.trim(), Some(a.trim())),
        None => (trimmed, None),
    };
    let mod_segs: Vec<&str> = mod_part.split('.').filter(|s| !s.is_empty()).collect();
    if mod_segs.is_empty() {
        return (None, Vec::new());
    }
    if mod_segs.len() == 1 && attr_part.is_none() {
        return (Some(mod_segs[0].to_string()), Vec::new());
    }
    let mut prefix = String::new();
    for (i, seg) in mod_segs.iter().enumerate() {
        if i > 0 {
            pairs.push((prefix.clone(), (*seg).to_string()));
            prefix.push('.');
        }
        prefix.push_str(seg);
    }
    if let Some(attr) = attr_part
        && let Some(first_attr) = attr.split('.').find(|s| !s.is_empty())
    {
        pairs.push((prefix, first_attr.to_string()));
    }
    (None, pairs)
}

pub(crate) fn resolve_import_hint_targets(
    importer_module: &str,
    importer_is_package: bool,
    hint: &CachedLoadHint,
    mod_to_idx: &FxHashMap<String, usize>,
) -> Vec<usize> {
    if hint.kind == CachedLoadKind::PatchTarget {
        let trimmed = hint.text.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }
        let (mod_part, attr_part) = match trimmed.split_once(':') {
            Some((m, a)) => (m.trim(), Some(a.trim())),
            None => (trimmed, None),
        };
        let mut out = Vec::new();
        let mut prefix = String::new();
        for part in mod_part.split('.').filter(|p| !p.is_empty()) {
            if !prefix.is_empty() {
                prefix.push('.');
            }
            prefix.push_str(part);
            if let Some(&idx) = mod_to_idx.get(&prefix)
                && !out.contains(&idx)
            {
                out.push(idx);
            }
        }
        if let Some(attr) = attr_part
            && let Some(first_attr) = attr.split('.').find(|s| !s.is_empty())
        {
            let cand = format!("{mod_part}.{first_attr}");
            if let Some(&idx) = mod_to_idx.get(&cand)
                && !out.contains(&idx)
            {
                out.push(idx);
            }
        }
        return out;
    }

    if hint.kind != CachedLoadKind::Import {
        return Vec::new();
    }
    let trimmed = hint.text.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let resolved = if let Some(rest) = trimmed.strip_prefix('.') {
        let level = trimmed.chars().take_while(|&c| c == '.').count() as u32;
        let mod_tail = rest.trim_start_matches('.');
        let anchor_mod = hint.anchor.as_deref().unwrap_or(importer_module);
        let anchor_pkg = if hint.anchor.is_some() {
            true
        } else {
            importer_is_package
        };
        resolve_relative_module(
            anchor_mod,
            anchor_pkg,
            level,
            (!mod_tail.is_empty()).then_some(mod_tail),
            false,
        )
        .unwrap_or_else(|| mod_tail.to_string())
    } else if let Some(ref anchor) = hint.anchor
        && !anchor.is_empty()
        && !hint.is_prefix
        && !mod_to_idx.contains_key(trimmed)
    {
        format!("{anchor}.{trimmed}")
    } else {
        trimmed.to_string()
    };
    if resolved.is_empty() {
        return Vec::new();
    }
    if hint.is_prefix {
        let mut out = Vec::new();
        for (mod_name, &idx) in mod_to_idx {
            if mod_name.starts_with(&resolved) {
                out.push(idx);
            }
        }
        out
    } else {
        let mut out = Vec::new();
        if let Some(&idx) = mod_to_idx.get(&resolved) {
            out.push(idx);
        } else {
            let mut prefix = String::new();
            for part in resolved.split('.').filter(|p| !p.is_empty()) {
                if !prefix.is_empty() {
                    prefix.push('.');
                }
                prefix.push_str(part);
                if let Some(&idx) = mod_to_idx.get(&prefix) {
                    out.push(idx);
                }
            }
        }
        out
    }
}

pub(crate) fn hint_matches_data_rel(
    root: &Path,
    hint: &CachedLoadHint,
    changed_rel: &str,
    owner_rel: &str,
) -> bool {
    let norm_changed = normalize_hint_rel(changed_rel);
    if norm_changed.is_empty() {
        return false;
    }
    if hint.kind == CachedLoadKind::FileRelativePath {
        let base_dir = Path::new(owner_rel)
            .parent()
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();
        let resolved = normalize_lexical_join(&base_dir, &hint.text.replace('\\', "/"));
        if resolved.is_empty() {
            return false;
        }
        return if hint.is_prefix {
            norm_changed == resolved
                || norm_changed.starts_with(&format!("{resolved}/"))
                || norm_changed.starts_with(&resolved)
        } else {
            norm_changed == resolved || norm_changed.starts_with(&format!("{resolved}/"))
        };
    }

    let norm_text = normalize_hint_rel(&hint.text);
    if norm_text.is_empty() {
        return false;
    }
    let matches_candidate = |cand: &str| {
        let c = normalize_hint_rel(cand);
        if c.is_empty() {
            return false;
        }
        if hint.is_prefix {
            norm_changed.starts_with(&c)
        } else {
            norm_changed == c || norm_changed.starts_with(&format!("{c}/"))
        }
    };
    if matches_candidate(&norm_text) {
        return true;
    }
    if hint.kind == CachedLoadKind::Resource
        && let Some(ref anchor) = hint.anchor
    {
        let pkg_dir = anchor.replace('.', "/");
        if matches_candidate(&format!("{pkg_dir}/{norm_text}"))
            || matches_candidate(&format!("src/{pkg_dir}/{norm_text}"))
        {
            return true;
        }
    }
    if let Some(parent) = Path::new(owner_rel).parent() {
        let p_str = parent.to_string_lossy().replace('\\', "/");
        if !p_str.is_empty() && matches_candidate(&format!("{p_str}/{norm_text}")) {
            return true;
        }
    }
    let _ = root;
    false
}

/// Build an effective `heki_env::pytest_settings::TestFiles` honoring pytest's default
/// `python_files = test_*.py *_test.py` when omitted in the project config.
pub(crate) fn effective_test_files(
    root: &Path,
    python_files: Option<&[String]>,
    testpaths: Option<&[String]>,
) -> heki_env::pytest_settings::TestFiles {
    let mut settings = heki_env::pytest_settings::resolve_pytest_settings(root, None);
    let mut overrides: Vec<String> = Vec::new();
    if let Some(pats) = python_files.filter(|p| !p.is_empty()) {
        overrides.push(format!("python_files={}", pats.join(" ")));
    } else if settings.python_files().is_none() {
        overrides.push("python_files=test_*.py *_test.py".to_string());
    }
    // Always pass `testpaths=` when absent so nonexistent or overridden config testpaths do not filter discovery.
    overrides.push(format!("testpaths={}", testpaths.unwrap_or(&[]).join(" ")));
    if let Ok(overridden) = settings.clone().with_overrides(&overrides) {
        settings = overridden;
    }
    heki_env::pytest_settings::TestFiles::of(&settings)
}
