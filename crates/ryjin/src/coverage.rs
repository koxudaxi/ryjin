//! Parallel Rust `rayon` coverage analyzer and reporter (`term`, `term-missing`, `xml`, `lcov`, `json`)
//! plus dynamic subprocess reachability persistence (`.ryjin_cache/dyn_reach_v1.json`).

use crate::affected::discover_all_project_python_files;
use crate::cov_exclude::{
    ExcludeMatcher, LineExcludeTable, evaluate_parsed_file_branches_with_tables,
};
use anyhow::Result;
use heki_ast::raw_ast::{ExceptHandler, Expr, Number, Stmt, UnaryOp};
use heki_ast::{LineIndex, Ranged, parse_module, read_source};
use heki_env::project_layout::detect_project_source_roots;
use ignore::WalkBuilder;
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub use crate::cov_exclude::FileBranchCoverage;

#[derive(Debug, Clone, Serialize)]
pub struct FileCoverage {
    pub rel_path: String,
    pub executable_lines: Vec<u32>,
    pub hit_lines: Vec<u32>,
    pub missing_lines: Vec<u32>,
    pub excluded_lines: Vec<u32>,
    pub percent: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct CoverageSummary {
    pub total_statements: usize,
    pub covered_statements: usize,
    pub total_excluded: usize,
    pub percent: f64,
    pub files: Vec<FileCoverage>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BranchCoverageSummary {
    pub summary: CoverageSummary,
    pub branch_enabled: bool,
    pub total_branches: usize,
    pub covered_branches: usize,
    pub total_partial_branches: usize,
    pub branch_percent: f64,
    pub combined_percent: f64,
    pub file_branches: BTreeMap<String, FileBranchCoverage>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct DynReachCache {
    /// Maps a reached module rel_path -> sorted list of test file rel_paths that invoked it.
    edges: BTreeMap<String, Vec<String>>,
}

pub fn cov_lines_cache_path(root: &Path) -> PathBuf {
    root.join(".ryjin_cache").join("cov_lines_v1.json")
}

pub fn load_and_merge_cov_cache(root: &Path, current: &mut FxHashMap<String, Vec<u32>>) {
    let Ok(bytes) = std::fs::read(cov_lines_cache_path(root)) else {
        return;
    };
    let Ok(prev) = serde_json::from_slice::<BTreeMap<String, Vec<u32>>>(&bytes) else {
        return;
    };
    for (file, lines) in prev {
        let entry = current.entry(file).or_default();
        let mut set: FxHashSet<u32> = entry.iter().copied().collect();
        set.extend(lines);
        let mut merged: Vec<u32> = set.into_iter().collect();
        merged.sort_unstable();
        *entry = merged;
    }
}

pub fn save_cov_cache(root: &Path, current: &FxHashMap<String, Vec<u32>>) {
    let mut sorted = BTreeMap::new();
    for (k, v) in current {
        let mut lines = v.clone();
        lines.sort_unstable();
        lines.dedup();
        sorted.insert(k.clone(), lines);
    }
    let dir = crate::cache_dir::ensure_ryjin_cache_dir(root);
    let path = dir.join("cov_lines_v1.json");
    if let Ok(bytes) = serde_json::to_vec(&sorted) {
        let _ = std::fs::write(path, bytes);
    }
}

pub use crate::cov_config::{ResolvedCovConfig, normalize_cov_source, resolve_cov_config};

/// Apply coverage configuration defaults and normalize `cov_sources`.
/// Returns `Ok(true)` when branch coverage is enabled by configuration.
pub fn apply_cov_config_defaults(
    root: &Path,
    cov_config: Option<&Path>,
    cov_sources: &mut Vec<String>,
    cov_fail_under: &mut Option<f64>,
) -> anyhow::Result<bool> {
    let resolved = resolve_cov_config(root, cov_config, cov_sources, *cov_fail_under)?;
    *cov_sources = resolved.sources;
    *cov_fail_under = resolved.fail_under;
    Ok(resolved.branch_enabled)
}

/// Parse `coverage.py` JSON output (`files.<path>.executed_lines`) into root-relative line hits.
pub fn parse_coverage_py_json_lines(
    root: &Path,
    json_path: &Path,
) -> Result<FxHashMap<String, Vec<u32>>> {
    let raw_bytes = std::fs::read(json_path)?;
    let doc: serde_json::Value = serde_json::from_slice(&raw_bytes)?;
    let files = doc["files"]
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("coverage JSON missing `files` object"))?;
    let mut out = FxHashMap::default();
    for (raw_path, meta) in files {
        let rel = normalize_cov_source(root, raw_path);
        let Some(arr) = meta["executed_lines"].as_array() else {
            continue;
        };
        let mut lines: Vec<u32> = arr
            .iter()
            .filter_map(|v| v.as_u64().map(|n| n as u32))
            .collect();
        lines.sort_unstable();
        lines.dedup();
        out.insert(rel, lines);
    }
    Ok(out)
}

pub fn dyn_reach_cache_path(root: &Path) -> std::path::PathBuf {
    root.join(".ryjin_cache").join("dyn_reach_v1.json")
}

pub fn load_dyn_reach(root: &Path) -> FxHashMap<String, Vec<String>> {
    std::fs::read(dyn_reach_cache_path(root))
        .ok()
        .and_then(|b| serde_json::from_slice::<DynReachCache>(&b).ok())
        .map(|c| c.edges.into_iter().collect())
        .unwrap_or_default()
}

pub fn merge_and_save_dyn_reach(root: &Path, new_edges: &FxHashMap<String, Vec<String>>) {
    if new_edges.is_empty() {
        return;
    }
    let path = dyn_reach_cache_path(root);
    let mut cache: DynReachCache = std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    for (reached, tests) in new_edges {
        let entry = cache.edges.entry(reached.clone()).or_default();
        let mut set: FxHashSet<String> = entry.iter().cloned().collect();
        for t in tests {
            set.insert(t.clone());
        }
        let mut merged: Vec<String> = set.into_iter().collect();
        merged.sort();
        *entry = merged;
    }
    let _ = crate::cache_dir::ensure_ryjin_cache_dir(root);
    if let Ok(bytes) = serde_json::to_vec_pretty(&cache) {
        let _ = std::fs::write(path, bytes);
    }
}

fn any_line_hit(covered: &FxHashSet<u32>, start: u32, end: u32) -> bool {
    (start..=end).any(|ln| covered.contains(&ln))
}

fn dead_type_checking_lines(
    parsed: &heki_ast::ParsedModule,
    source: &str,
    line_idx: &LineIndex,
    profile: heki_env::RuntimeProfile,
) -> FxHashSet<u32> {
    if !source.contains("TYPE_CHECKING") {
        return FxHashSet::default();
    }
    let model = heki_semantic::analyze_module(parsed, source, profile);
    let mut lines = FxHashSet::default();
    for clause in model.dead_clauses(parsed) {
        if clause.kind != heki_semantic::GuardKind::TypeChecking {
            continue;
        }
        let s = line_idx.line(clause.span.start);
        let e = line_idx.line(clause.span.end.saturating_sub(1).max(clause.span.start));
        for ln in s..=e {
            lines.insert(ln);
        }
    }
    lines
}

pub(crate) fn has_future_annotations(suite: &[Stmt]) -> bool {
    for stmt in suite {
        match stmt {
            Stmt::Expr(e) if matches!(&*e.value, Expr::StringLiteral(_)) => continue,
            Stmt::ImportFrom(imp) => {
                if imp.level == 0
                    && imp.module.as_deref() == Some("__future__")
                    && imp.names.iter().any(|a| a.name.as_str() == "annotations")
                {
                    return true;
                }
            }
            _ => break,
        }
    }
    false
}

fn imported_overload_symbols(suite: &[Stmt]) -> (FxHashSet<&str>, FxHashSet<&str>) {
    let mut direct = FxHashSet::default();
    let mut modules = FxHashSet::default();
    let is_typing_mod = |m: &str| matches!(m, "typing" | "typing_extensions");
    for stmt in suite {
        match stmt {
            Stmt::ImportFrom(imp)
                if imp.level == 0 && imp.module.as_deref().is_some_and(is_typing_mod) =>
            {
                for alias in &imp.names {
                    if alias.name.as_str() == "overload" {
                        direct.insert(alias.asname.as_ref().unwrap_or(&alias.name).as_str());
                    }
                }
            }
            Stmt::Import(imp) => {
                for alias in &imp.names {
                    if is_typing_mod(alias.name.as_str()) {
                        modules.insert(alias.asname.as_ref().unwrap_or(&alias.name).as_str());
                    }
                }
            }
            _ => {}
        }
    }
    (direct, modules)
}

fn collect_fn_param_names(f: &heki_ast::raw_ast::StmtFunctionDef, out: &mut FxHashSet<String>) {
    let ps = &f.parameters;
    for p in ps.posonlyargs.iter().chain(&ps.args).chain(&ps.kwonlyargs) {
        out.insert(p.parameter.name.to_string());
    }
    if let Some(ref va) = ps.vararg {
        out.insert(va.name.to_string());
    }
    if let Some(ref kw) = ps.kwarg {
        out.insert(kw.name.to_string());
    }
}

fn collect_scope_shadowed_names(stmts: &[Stmt], out: &mut FxHashSet<String>) {
    use heki_ast::raw_ast::visitor::{self, Visitor};
    struct ScopeBindings<'o>(&'o mut FxHashSet<String>);
    impl<'a> Visitor<'a> for ScopeBindings<'_> {
        fn visit_stmt(&mut self, stmt: &'a Stmt) {
            match stmt {
                Stmt::FunctionDef(f) => {
                    self.0.insert(f.name.to_string());
                }
                Stmt::ClassDef(c) => {
                    self.0.insert(c.name.to_string());
                }
                Stmt::Import(im) => {
                    for al in &im.names {
                        let top = al.name.split('.').next().unwrap_or("");
                        let bound = al.asname.as_ref().map_or(top, |a| a.as_str());
                        if !bound.is_empty() {
                            self.0.insert(bound.to_string());
                        }
                    }
                }
                Stmt::ImportFrom(im) => {
                    for al in &im.names {
                        if al.name.as_str() != "*" {
                            self.0
                                .insert(al.asname.as_ref().unwrap_or(&al.name).to_string());
                        }
                    }
                }
                _ => visitor::walk_stmt(self, stmt),
            }
        }
        fn visit_except_handler(&mut self, handler: &'a ExceptHandler) {
            let ExceptHandler::ExceptHandler(eh) = handler;
            if let Some(ref name) = eh.name {
                self.0.insert(name.id.to_string());
            }
            visitor::walk_except_handler(self, handler);
        }
        fn visit_expr(&mut self, expr: &'a Expr) {
            match expr {
                Expr::Name(n) if n.ctx.is_store() => {
                    self.0.insert(n.id.to_string());
                }
                Expr::Lambda(_)
                | Expr::ListComp(_)
                | Expr::SetComp(_)
                | Expr::DictComp(_)
                | Expr::Generator(_) => {}
                _ => visitor::walk_expr(self, expr),
            }
        }
    }
    let mut visitor = ScopeBindings(out);
    stmts.iter().for_each(|s| visitor.visit_stmt(s));
}

fn is_overload_decorator(
    expr: &Expr,
    direct: &FxHashSet<&str>,
    modules: &FxHashSet<&str>,
    shadowed: &FxHashSet<String>,
) -> bool {
    match expr {
        Expr::Name(n) => !shadowed.contains(n.id.as_str()) && direct.contains(n.id.as_str()),
        Expr::Attribute(a) if a.attr.as_str() == "overload" => {
            matches!(&*a.value, Expr::Name(n) if !shadowed.contains(n.id.as_str()) && modules.contains(n.id.as_str()))
        }
        _ => false,
    }
}

fn is_overload_stub_body(body: &[Stmt]) -> bool {
    let rest = match body.first() {
        Some(Stmt::Expr(e)) if matches!(&*e.value, Expr::StringLiteral(_)) => &body[1..],
        _ => body,
    };
    !rest.is_empty()
        && rest.iter().all(|stmt| match stmt {
            Stmt::Pass(_) => true,
            Stmt::Expr(e) => e.value.is_ellipsis_literal_expr(),
            _ => false,
        })
}

fn is_constant_false_expr(expr: &Expr) -> bool {
    match expr {
        Expr::BooleanLiteral(b) => !b.value,
        Expr::NumberLiteral(n) => matches!(&n.value, Number::Int(i) if i.as_u64() == Some(0)),
        Expr::UnaryOp(u) if u.op == UnaryOp::Not => match &*u.operand {
            Expr::BooleanLiteral(b) => b.value,
            Expr::NumberLiteral(n) => {
                matches!(&n.value, Number::Int(i) if i.as_u64().is_some_and(|v| v != 0))
            }
            _ => false,
        },
        _ => false,
    }
}

struct StmtCollectCtx<'a> {
    parsed: &'a heki_ast::ParsedModule,
    line_idx: &'a LineIndex,
    exclude_table: &'a LineExcludeTable,
    dead_tc_lines: &'a FxHashSet<u32>,
    overload_names: &'a FxHashSet<&'a str>,
    overload_modules: &'a FxHashSet<&'a str>,
    shadowed: FxHashSet<String>,
    covered_hit_lines: &'a FxHashSet<u32>,
    deferred_class_annotations: bool,
    parenthesized_ann_elided: bool,
    out_stmts: Vec<u32>,
    out_hits: FxHashSet<u32>,
    out_excluded: Vec<u32>,
}

impl StmtCollectCtx<'_> {
    fn record_decorated_header(
        &mut self,
        stmt: &Stmt,
        decorators: &[heki_ast::raw_ast::Decorator],
        start_line: u32,
        h_start: u32,
        h_end: u32,
        in_excluded: bool,
    ) {
        if decorators.is_empty() {
            self.record(start_line, h_start, h_end, in_excluded);
            return;
        }
        for dec in decorators {
            let ds = self.line_idx.line(dec.range().start().to_u32());
            let de = self.line_idx.line(dec.range().end().to_u32());
            let dec_excl = in_excluded || self.excluded(ds, de);
            self.record(ds, ds, de, dec_excl);
        }
        let kw_line = self
            .parsed
            .definition_keyword_line(stmt, self.line_idx)
            .unwrap_or(h_end);
        self.record(kw_line, kw_line, h_end, in_excluded);
    }

    fn excluded(&self, start: u32, end: u32) -> bool {
        (!self.dead_tc_lines.is_empty() && (start..=end).all(|ln| self.dead_tc_lines.contains(&ln)))
            || self.exclude_table.is_range_excluded(start, end)
    }

    fn record(&mut self, stmt_line: u32, hit_start: u32, hit_end: u32, in_excluded: bool) {
        if in_excluded {
            self.out_excluded.push(stmt_line);
        } else {
            self.out_stmts.push(stmt_line);
            if any_line_hit(self.covered_hit_lines, hit_start, hit_end) {
                self.out_hits.insert(stmt_line);
            }
        }
    }

    fn collect(
        &mut self,
        stmts: &[Stmt],
        skip_docstring: bool,
        in_excluded: bool,
        in_class_body: bool,
        in_function: bool,
    ) {
        for (idx, stmt) in stmts.iter().enumerate() {
            if idx == 0
                && skip_docstring
                && let Stmt::Expr(e) = stmt
                && matches!(&*e.value, Expr::StringLiteral(_))
            {
                continue;
            }
            if matches!(stmt, Stmt::Global(_) | Stmt::Nonlocal(_)) {
                continue;
            }
            if let Stmt::AnnAssign(a) = stmt
                && a.value.is_none()
                && a.target.is_name_expr()
                && (in_function || (!a.simple && self.parenthesized_ann_elided))
            {
                // Local valueless annotations and deferred/Python 3.14+ `(x): T` emit zero bytecode.
                continue;
            }
            let start_line = self.line_idx.line(stmt.range().start().to_u32());
            let end_line = self.line_idx.line(stmt.range().end().to_u32());

            match stmt {
                Stmt::AnnAssign(ann)
                    if in_class_body
                        && self.deferred_class_annotations
                        && ann.value.is_none()
                        && ann.simple =>
                {
                    // On Python 3.14+ without `from __future__ import annotations`, valueless
                    // class-body annotations compile exclusively into `__annotate__` and are not
                    // executable statements in `coverage.py`.
                    continue;
                }
                Stmt::FunctionDef(f) => {
                    let (h_start, h_end) = self
                        .parsed
                        .clause_header_lines(stmt, self.line_idx)
                        .unwrap_or((start_line, start_line));
                    let is_overload = f.decorator_list.iter().any(|d| {
                        is_overload_decorator(
                            &d.expression,
                            self.overload_names,
                            self.overload_modules,
                            &self.shadowed,
                        )
                    });
                    let blk_excl = in_excluded || self.excluded(h_start, h_end);
                    self.record_decorated_header(
                        stmt,
                        &f.decorator_list,
                        start_line,
                        h_start,
                        h_end,
                        blk_excl,
                    );
                    if !(!blk_excl && is_overload && is_overload_stub_body(&f.body)) {
                        let prev_shadowed = self.shadowed.clone();
                        collect_fn_param_names(f, &mut self.shadowed);
                        collect_scope_shadowed_names(&f.body, &mut self.shadowed);
                        self.collect(&f.body, true, blk_excl, false, true);
                        self.shadowed = prev_shadowed;
                    }
                }
                Stmt::ClassDef(c) => {
                    let (h_start, h_end) = self
                        .parsed
                        .clause_header_lines(stmt, self.line_idx)
                        .unwrap_or((start_line, start_line));
                    let blk_excl = in_excluded || self.excluded(h_start, h_end);
                    self.record_decorated_header(
                        stmt,
                        &c.decorator_list,
                        start_line,
                        h_start,
                        h_end,
                        blk_excl,
                    );
                    let prev_shadowed = self.shadowed.clone();
                    collect_scope_shadowed_names(&c.body, &mut self.shadowed);
                    self.collect(&c.body, true, blk_excl, true, false);
                    self.shadowed = prev_shadowed;
                }
                Stmt::If(i) => {
                    let (h_start, h_end) = self
                        .parsed
                        .clause_header_lines(stmt, self.line_idx)
                        .unwrap_or((start_line, start_line));
                    let if_excl = in_excluded || self.excluded(h_start, h_end);
                    self.record(start_line, h_start, h_end, if_excl);
                    if if_excl || !is_constant_false_expr(&i.test) {
                        self.collect(&i.body, false, if_excl, false, in_function);
                    }
                    for clause in &i.elif_else_clauses {
                        let (cl_start, cl_hdr_end) = self
                            .parsed
                            .clause_header_lines(clause, self.line_idx)
                            .unwrap_or_else(|| {
                                let cs = self.line_idx.line(clause.range().start().to_u32());
                                (cs, cs)
                            });
                        // Evaluate each `elif`/`else` against outer `in_excluded` so an excluded `if` never hides siblings.
                        let cl_excl = in_excluded || self.excluded(cl_start, cl_hdr_end);
                        // Only `elif` introduces an executable header statement; bare `else:` does not.
                        if clause.test.is_some() {
                            self.record(cl_start, cl_start, cl_hdr_end, cl_excl);
                        }
                        if cl_excl || !clause.test.as_ref().is_some_and(is_constant_false_expr) {
                            self.collect(&clause.body, false, cl_excl, false, in_function);
                        }
                    }
                }
                Stmt::For(f) => {
                    let (h_start, h_end) = self
                        .parsed
                        .clause_header_lines(stmt, self.line_idx)
                        .unwrap_or((start_line, start_line));
                    let blk_excl = in_excluded || self.excluded(h_start, h_end);
                    self.record(start_line, h_start, h_end, blk_excl);
                    self.collect(&f.body, false, blk_excl, false, in_function);
                    self.collect(&f.orelse, false, blk_excl, false, in_function);
                }
                Stmt::While(w) => {
                    let (h_start, h_end) = self
                        .parsed
                        .clause_header_lines(stmt, self.line_idx)
                        .unwrap_or((start_line, start_line));
                    let blk_excl = in_excluded || self.excluded(h_start, h_end);
                    self.record(start_line, h_start, h_end, blk_excl);
                    self.collect(&w.body, false, blk_excl, false, in_function);
                    self.collect(&w.orelse, false, blk_excl, false, in_function);
                }
                Stmt::With(w) => {
                    let (h_start, h_end) = self
                        .parsed
                        .clause_header_lines(stmt, self.line_idx)
                        .unwrap_or((start_line, start_line));
                    let blk_excl = in_excluded || self.excluded(h_start, h_end);
                    self.record(start_line, h_start, h_end, blk_excl);
                    self.collect(&w.body, false, blk_excl, false, in_function);
                }
                Stmt::Try(t) => {
                    let (h_start, h_end) = self
                        .parsed
                        .clause_header_lines(stmt, self.line_idx)
                        .unwrap_or((start_line, start_line));
                    let blk_excl = in_excluded || self.excluded(h_start, h_end);
                    self.record(start_line, h_start, h_end, blk_excl);
                    self.collect(&t.body, false, blk_excl, false, in_function);
                    for h in &t.handlers {
                        let (eh_start, eh_hdr_end) = self
                            .parsed
                            .clause_header_lines(h, self.line_idx)
                            .unwrap_or_else(|| {
                                let hs = self.line_idx.line(h.range().start().to_u32());
                                (hs, hs)
                            });
                        let ExceptHandler::ExceptHandler(eh) = h;
                        let eh_excl = blk_excl || self.excluded(eh_start, eh_hdr_end);
                        self.record(eh_start, eh_start, eh_hdr_end, eh_excl);
                        self.collect(&eh.body, false, eh_excl, false, in_function);
                    }
                    self.collect(&t.orelse, false, blk_excl, false, in_function);
                    self.collect(&t.finalbody, false, blk_excl, false, in_function);
                }
                Stmt::Match(m) => {
                    let (h_start, h_end) = self
                        .parsed
                        .clause_header_lines(stmt, self.line_idx)
                        .unwrap_or((start_line, start_line));
                    let blk_excl = in_excluded || self.excluded(h_start, h_end);
                    self.record(start_line, h_start, h_end, blk_excl);
                    for case in &m.cases {
                        let (cs, ch) = self
                            .parsed
                            .clause_header_lines(case, self.line_idx)
                            .unwrap_or_else(|| {
                                let s = self.line_idx.line(case.range().start().to_u32());
                                (s, s)
                            });
                        let case_excl = blk_excl || self.excluded(cs, ch);
                        self.record(cs, cs, ch, case_excl);
                        self.collect(&case.body, false, case_excl, false, in_function);
                    }
                }
                _ => {
                    let s_excl = in_excluded || self.excluded(start_line, end_line);
                    self.record(start_line, start_line, end_line, s_excl);
                }
            }
        }
    }
}

fn is_test_rel_path(rel: &str, collected_test_files: &FxHashSet<String>) -> bool {
    if collected_test_files.contains(rel) {
        return true;
    }
    let fname = Path::new(rel)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    fname == "conftest.py"
        || (fname.starts_with("test_") && fname.ends_with(".py"))
        || fname.ends_with("_test.py")
        || rel
            .split('/')
            .rev()
            .skip(1)
            .any(|p| p == "tests" || p == "testing")
}

fn is_explicit_test_cov_source(norm: &str, collected_test_files: &FxHashSet<String>) -> bool {
    if collected_test_files.contains(norm) {
        return true;
    }
    let parts: Vec<&str> = norm.split('/').filter(|p| !p.is_empty()).collect();
    if parts.iter().any(|p| *p == "tests" || *p == "testing") {
        return true;
    }
    let last = parts.last().copied().unwrap_or("");
    if last == "conftest"
        || last == "conftest.py"
        || last.starts_with("test_")
        || last.ends_with("_test")
        || last.ends_with("_test.py")
    {
        return true;
    }
    if !norm.ends_with(".py") && norm.contains('.') {
        return norm.split('.').any(|p| {
            matches!(p, "tests" | "testing" | "conftest")
                || p.starts_with("test_")
                || p.ends_with("_test")
        });
    }
    false
}

#[cfg_attr(not(test), allow(dead_code))]
fn is_source_file_in_scope(
    rel: &str,
    cov_sources: &[String],
    collected_test_files: &FxHashSet<String>,
) -> bool {
    is_source_file_in_scope_with_roots(rel, cov_sources, &[], collected_test_files)
}

fn is_source_file_in_scope_with_roots(
    rel: &str,
    cov_sources: &[String],
    source_roots: &[String],
    collected_test_files: &FxHashSet<String>,
) -> bool {
    let is_test = is_test_rel_path(rel, collected_test_files);
    if cov_sources.is_empty() {
        return !is_test;
    }
    cov_sources.iter().any(|src| {
        let norm = src.trim_end_matches('/').replace('\\', "/");
        if norm == "." || norm.is_empty() {
            return !is_test;
        }
        if is_test && !is_explicit_test_cov_source(&norm, collected_test_files) {
            return false;
        }
        let mod_path = norm.replace('.', "/");
        rel == norm
            || rel.starts_with(&format!("{norm}/"))
            || rel == format!("src/{mod_path}.py")
            || rel.starts_with(&format!("src/{mod_path}/"))
            || rel == format!("{mod_path}.py")
            || rel.starts_with(&format!("{mod_path}/"))
            || source_roots.iter().any(|sr| {
                let clean = sr.trim_matches('/');
                !clean.is_empty()
                    && clean != "."
                    && (rel == format!("{clean}/{mod_path}.py")
                        || rel.starts_with(&format!("{clean}/{mod_path}/")))
            })
    })
}

fn resolve_cov_source_paths(root: &Path, cov_sources: &[String]) -> Option<Vec<PathBuf>> {
    if cov_sources.is_empty() {
        return None;
    }
    let detected_roots = detect_project_source_roots(root);
    let mut roots = Vec::new();
    for src in cov_sources {
        let norm = src.trim_end_matches('/').replace('\\', "/");
        if norm.is_empty() || norm == "." {
            return None;
        }
        let mod_path = norm.replace('.', "/");
        let mut candidates = vec![
            root.join(&norm),
            root.join(format!("{mod_path}.py")),
            root.join(&mod_path),
            root.join("src").join(format!("{mod_path}.py")),
            root.join("src").join(&mod_path),
        ];
        for sr in &detected_roots {
            let clean = sr.trim_matches('/');
            if !clean.is_empty() && clean != "." && clean != "src" {
                candidates.push(root.join(clean).join(format!("{mod_path}.py")));
                candidates.push(root.join(clean).join(&mod_path));
            }
        }
        let mut matched = false;
        for cand in candidates {
            if cand.exists() {
                roots.push(cand);
                matched = true;
            }
        }
        if !matched {
            return None;
        }
    }
    let mut files = Vec::new();
    for p in roots {
        if p.is_file() {
            if p.extension().and_then(|e| e.to_str()) == Some("py") {
                files.push(p);
            }
            continue;
        }
        // Disable ignore filters so gitignored generated modules (e.g. `_version.py`) are discovered like `coverage.py`.
        let walker = WalkBuilder::new(&p)
            .standard_filters(false)
            .hidden(false)
            .filter_entry(|entry| {
                if entry.depth() == 0 {
                    return true;
                }
                let name = entry.file_name().to_string_lossy();
                if entry.file_type().is_some_and(|ft| ft.is_dir()) {
                    return !name.starts_with('.')
                        && !matches!(
                            name.as_ref(),
                            "__pycache__"
                                | "venv"
                                | "env"
                                | "node_modules"
                                | "target"
                                | "build"
                                | "dist"
                        )
                        && entry.path().join("__init__.py").is_file();
                }
                if entry.file_type().is_some_and(|ft| ft.is_file()) {
                    let is_py = entry.path().extension().and_then(|e| e.to_str()) == Some("py");
                    return is_py
                        && !name.starts_with('.')
                        && !name.chars().any(|c| {
                            matches!(
                                c,
                                '#' | '~'
                                    | '!'
                                    | '$'
                                    | '@'
                                    | '%'
                                    | '^'
                                    | '&'
                                    | '*'
                                    | '('
                                    | ')'
                                    | '+'
                                    | '='
                                    | ','
                            )
                        });
                }
                true
            })
            .build();
        for entry in walker.flatten() {
            let ep = entry.path();
            if ep.is_file() && ep.extension().and_then(|e| e.to_str()) == Some("py") {
                files.push(ep.to_path_buf());
            }
        }
    }
    files.sort();
    files.dedup();
    Some(files)
}

pub fn build_coverage_summary(
    root: &Path,
    raw_file_lines: &FxHashMap<String, Vec<u32>>,
    cov_sources: &[String],
) -> CoverageSummary {
    build_coverage_summary_with_tests(root, raw_file_lines, cov_sources, &FxHashSet::default())
}

pub fn build_coverage_summary_with_tests(
    root: &Path,
    raw_file_lines: &FxHashMap<String, Vec<u32>>,
    cov_sources: &[String],
    collected_test_files: &FxHashSet<String>,
) -> CoverageSummary {
    build_coverage_summary_scoped(
        root,
        raw_file_lines,
        cov_sources,
        &[],
        &[],
        &[],
        collected_test_files,
    )
}

pub fn extract_branch_arcs_from_response(
    resp: &serde_json::Value,
) -> FxHashMap<String, Vec<(u32, i32)>> {
    let mut out = FxHashMap::default();
    if let Some(obj) = resp["branch_arcs"].as_object() {
        for (rel, val) in obj {
            let Some(arr) = val.as_array() else { continue };
            let mut arcs = Vec::with_capacity(arr.len());
            for item in arr {
                if let Some(pair) = item.as_array()
                    && pair.len() >= 2
                    && let (Some(from), Some(to)) = (pair[0].as_u64(), pair[1].as_i64())
                {
                    arcs.push((from as u32, to as i32));
                }
            }
            arcs.sort_unstable();
            arcs.dedup();
            out.insert(rel.clone(), arcs);
        }
    }
    out
}

pub fn build_coverage_summary_scoped(
    root: &Path,
    raw_file_lines: &FxHashMap<String, Vec<u32>>,
    cov_sources: &[String],
    cov_omit: &[String],
    cov_run_include: &[String],
    cov_report_include: &[String],
    collected_test_files: &FxHashSet<String>,
) -> CoverageSummary {
    let cfg = ResolvedCovConfig {
        sources: cov_sources.to_vec(),
        omit: cov_omit.to_vec(),
        run_include: cov_run_include.to_vec(),
        report_include: cov_report_include.to_vec(),
        ..ResolvedCovConfig::default()
    };
    analyze_coverage_with_branches(
        root,
        raw_file_lines,
        &FxHashMap::default(),
        &cfg,
        collected_test_files,
    )
    .summary
}

pub fn discover_in_scope_cov_rel_paths(
    root: &Path,
    cfg: &ResolvedCovConfig,
    collected_test_files: &FxHashSet<String>,
    raw_file_lines: &FxHashMap<String, Vec<u32>>,
    raw_branch_arcs: &FxHashMap<String, Vec<(u32, i32)>>,
) -> Vec<String> {
    let run_inc = cfg.effective_run_include();
    let mut all_py = resolve_cov_source_paths(root, &cfg.sources)
        .unwrap_or_else(|| discover_all_project_python_files(root));
    for rel in raw_file_lines.keys().chain(raw_branch_arcs.keys()) {
        let p = root.join(rel);
        if p.is_file() && p.extension().and_then(|e| e.to_str()) == Some("py") {
            all_py.push(p);
        }
    }
    let source_roots = detect_project_source_roots(root);
    let mut rels: Vec<String> = all_py
        .into_iter()
        .filter_map(|path| {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            if is_source_file_in_scope_with_roots(
                &rel,
                &cfg.sources,
                &source_roots,
                collected_test_files,
            ) && crate::cov_config::matches_cov_file_filters(
                root,
                &rel,
                &cfg.omit,
                run_inc,
                &cfg.report_include,
            ) {
                Some(rel)
            } else {
                None
            }
        })
        .collect();
    rels.sort();
    rels.dedup();
    rels
}

pub fn build_direct_cov_file_entries(
    root: &Path,
    cfg: &ResolvedCovConfig,
    collected_test_files: &FxHashSet<String>,
    raw_file_lines: &FxHashMap<String, Vec<u32>>,
    raw_branch_arcs: &FxHashMap<String, Vec<(u32, i32)>>,
) -> Vec<(String, Vec<u32>)> {
    let matcher = ExcludeMatcher::new(&cfg.exclude_patterns);
    let in_scope = discover_in_scope_cov_rel_paths(
        root,
        cfg,
        collected_test_files,
        raw_file_lines,
        raw_branch_arcs,
    );
    let runtime_profile = crate::semantic_hazards::resolve_target_runtime_profile(root, None);
    let mut entries: Vec<(String, Vec<u32>)> = in_scope
        .par_iter()
        .filter_map(|rel| {
            let path = root.join(rel);
            let src = read_source(&path).ok()?;
            let parsed = parse_module(&src).ok()?;
            let Some(raw_lines) = raw_file_lines.get(rel).filter(|v| !v.is_empty()) else {
                return Some((rel.clone(), Vec::new()));
            };
            let line_idx = LineIndex::from_source(&src);
            let exclude_table = LineExcludeTable::build(&line_idx, &src, &matcher);
            let hit_set: FxHashSet<u32> = raw_lines.iter().copied().collect();
            let dead_tc_lines = dead_type_checking_lines(&parsed, &src, &line_idx, runtime_profile);
            let (overload_names, overload_modules) = imported_overload_symbols(parsed.suite());
            let future_ann = has_future_annotations(parsed.suite());
            let py314_plus = cfg.python_version.is_some_and(|v| v >= (3, 14));
            let deferred_class_annotations = py314_plus && !future_ann;
            let parenthesized_ann_elided = future_ann || py314_plus;
            let mut ctx = StmtCollectCtx {
                parsed: &parsed,
                line_idx: &line_idx,
                exclude_table: &exclude_table,
                dead_tc_lines: &dead_tc_lines,
                overload_names: &overload_names,
                overload_modules: &overload_modules,
                shadowed: FxHashSet::default(),
                covered_hit_lines: &hit_set,
                deferred_class_annotations,
                parenthesized_ann_elided,
                out_stmts: Vec::new(),
                out_hits: FxHashSet::default(),
                out_excluded: Vec::new(),
            };
            ctx.collect(parsed.suite(), true, false, false, false);
            let mut exec_stmts = ctx.out_stmts;
            let hit_stmts = ctx.out_hits;
            exec_stmts.sort_unstable();
            exec_stmts.dedup();
            let mut hit_lines: Vec<u32> = exec_stmts
                .into_iter()
                .filter(|ln| hit_stmts.contains(ln))
                .collect();
            hit_lines.sort_unstable();
            Some((rel.clone(), hit_lines))
        })
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    entries
}

pub fn analyze_coverage_with_branches(
    root: &Path,
    raw_file_lines: &FxHashMap<String, Vec<u32>>,
    raw_branch_arcs: &FxHashMap<String, Vec<(u32, i32)>>,
    cfg: &ResolvedCovConfig,
    collected_test_files: &FxHashSet<String>,
) -> BranchCoverageSummary {
    let matcher = ExcludeMatcher::new(&cfg.exclude_patterns);
    let partial_matcher = ExcludeMatcher::new(&cfg.partial_branch_patterns);
    let in_scope = discover_in_scope_cov_rel_paths(
        root,
        cfg,
        collected_test_files,
        raw_file_lines,
        raw_branch_arcs,
    );
    let runtime_profile = crate::semantic_hazards::resolve_target_runtime_profile(root, None);
    let mut analyzed: Vec<(FileCoverage, Option<FileBranchCoverage>)> = in_scope
        .par_iter()
        .filter_map(|rel| {
            let path = root.join(rel);
            let src = read_source(&path).ok()?;
            let parsed = parse_module(&src).ok()?;
            let line_idx = LineIndex::from_source(&src);
            let exclude_table = LineExcludeTable::build(&line_idx, &src, &matcher);
            let partial_table = cfg
                .branch_enabled
                .then(|| LineExcludeTable::build(&line_idx, &src, &partial_matcher));
            let hit_set: FxHashSet<u32> = raw_file_lines
                .get(rel)
                .map(|v| v.iter().copied().collect())
                .unwrap_or_default();

            let dead_tc_lines = dead_type_checking_lines(&parsed, &src, &line_idx, runtime_profile);
            let (overload_names, overload_modules) = imported_overload_symbols(parsed.suite());
            let future_ann = has_future_annotations(parsed.suite());
            let py314_plus = cfg.python_version.is_some_and(|v| v >= (3, 14));
            let deferred_class_annotations = py314_plus && !future_ann;
            let parenthesized_ann_elided = future_ann || py314_plus;
            let mut ctx = StmtCollectCtx {
                parsed: &parsed,
                line_idx: &line_idx,
                exclude_table: &exclude_table,
                dead_tc_lines: &dead_tc_lines,
                overload_names: &overload_names,
                overload_modules: &overload_modules,
                shadowed: FxHashSet::default(),
                covered_hit_lines: &hit_set,
                deferred_class_annotations,
                parenthesized_ann_elided,
                out_stmts: Vec::new(),
                out_hits: FxHashSet::default(),
                out_excluded: Vec::new(),
            };
            ctx.collect(parsed.suite(), true, false, false, false);
            let mut exec_stmts = ctx.out_stmts;
            let hit_stmts = ctx.out_hits;
            exec_stmts.sort_unstable();
            exec_stmts.dedup();
            let exec_set: FxHashSet<u32> = exec_stmts.iter().copied().collect();
            let mut excluded_lines = ctx.out_excluded;
            excluded_lines.sort_unstable();
            excluded_lines.dedup();
            excluded_lines.retain(|ln| !exec_set.contains(ln));

            let mut hit_lines: Vec<u32> = exec_stmts
                .iter()
                .copied()
                .filter(|ln| hit_stmts.contains(ln))
                .collect();
            hit_lines.sort_unstable();
            let missing_lines: Vec<u32> = exec_stmts
                .iter()
                .copied()
                .filter(|ln| !hit_stmts.contains(ln))
                .collect();
            let percent = if exec_stmts.is_empty() {
                100.0
            } else {
                (hit_lines.len() as f64 / exec_stmts.len() as f64) * 100.0
            };

            let branch_cov = partial_table.as_ref().map(|ptable| {
                let arcs = raw_branch_arcs.get(rel).map(Vec::as_slice).unwrap_or(&[]);
                evaluate_parsed_file_branches_with_tables(
                    rel.clone(),
                    &parsed,
                    &line_idx,
                    &exclude_table,
                    ptable,
                    &dead_tc_lines,
                    parenthesized_ann_elided,
                    arcs,
                )
            });

            Some((
                FileCoverage {
                    rel_path: rel.clone(),
                    executable_lines: exec_stmts,
                    hit_lines,
                    missing_lines,
                    excluded_lines,
                    percent,
                },
                branch_cov,
            ))
        })
        .collect();

    analyzed.sort_by(|a, b| a.0.rel_path.cmp(&b.0.rel_path));
    let mut files = Vec::with_capacity(analyzed.len());
    let mut file_branches = BTreeMap::new();
    let mut total_branches = 0usize;
    let mut covered_branches = 0usize;
    let mut total_partial_branches = 0usize;
    for (fc, bc) in analyzed {
        if let Some(b) = bc {
            total_branches += b.total_branches;
            covered_branches += b.covered_branches;
            total_partial_branches += b.partial_branches;
            file_branches.insert(fc.rel_path.clone(), b);
        }
        files.push(fc);
    }
    let total_statements: usize = files.iter().map(|f| f.executable_lines.len()).sum();
    let covered_statements: usize = files.iter().map(|f| f.hit_lines.len()).sum();
    let total_excluded: usize = files.iter().map(|f| f.excluded_lines.len()).sum();
    let percent = if total_statements == 0 {
        100.0
    } else {
        (covered_statements as f64 / total_statements as f64) * 100.0
    };
    let branch_percent = if total_branches == 0 {
        100.0
    } else {
        (covered_branches as f64 / total_branches as f64) * 100.0
    };
    let combined_denom = total_statements + total_branches;
    let combined_percent = if !cfg.branch_enabled {
        percent
    } else if combined_denom == 0 {
        100.0
    } else {
        ((covered_statements + covered_branches) as f64 / combined_denom as f64) * 100.0
    };

    BranchCoverageSummary {
        summary: CoverageSummary {
            total_statements,
            covered_statements,
            total_excluded,
            percent,
            files,
        },
        branch_enabled: cfg.branch_enabled,
        total_branches,
        covered_branches,
        total_partial_branches,
        branch_percent,
        combined_percent,
        file_branches,
    }
}

pub use crate::cov_render::{
    emit_coverage_reports, emit_coverage_reports_with_branches, format_line_ranges,
    render_cobertura_xml, render_cobertura_xml_with_branches, render_json_report,
    render_json_report_with_branches, render_lcov, render_term_report,
    render_term_report_with_branches,
};

#[cfg(test)]
#[path = "coverage_tests.rs"]
mod tests;
