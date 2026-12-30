//! Symbol-scoped, category-separated introspection tracking and AST anchors
//! for sound `--replay-cache` invalidation and `--cov --cov-branch` line remapping.

use super::{FunctionSpanFp, ModuleFp};
use heki_ast::raw_ast::visitor::{self, Visitor};
use heki_ast::raw_ast::{Expr, Stmt};
use heki_ast::{LineIndex, Ranged};
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::{BTreeMap, BTreeSet};

#[path = "replay_introspect_scan.rs"]
mod scan;
pub(super) use scan::collect_module_introspection;
pub use scan::introspect_bits;

const TAG_STMT: u8 = 1;
const TAG_IF_HDR: u8 = 2;
const TAG_CLASS: u8 = 3;
const TAG_LAMBDA: u8 = 4;
const TAG_COMP: u8 = 5;
const TAG_EXPR: u8 = 6;
const TAG_CLAUSE_HDR: u8 = 7;

fn leading_docstring(body: &[Stmt]) -> Option<&str> {
    if let Some(Stmt::Expr(es)) = body.first()
        && let Expr::StringLiteral(sl) = &*es.value
    {
        return Some(sl.value.to_str());
    }
    None
}

fn hash_optional_doc(h: &mut blake3::Hasher, doc: Option<&str>) {
    match doc {
        Some(t) => {
            h.update(b"1");
            h.update(&(t.len() as u64).to_le_bytes());
            h.update(t.as_bytes());
        }
        None => {
            h.update(b"0");
        }
    }
}

fn collect_stmt_docstrings(stmts: &[Stmt], prefix: Option<&str>, h: &mut blake3::Hasher) {
    let qualified = |name: &str| match prefix {
        Some(p) => format!("{p}.{name}"),
        None => name.to_string(),
    };
    for stmt in stmts {
        match stmt {
            Stmt::ClassDef(c) => {
                let qn = qualified(c.name.as_str());
                h.update(b"C");
                h.update(qn.as_bytes());
                h.update(b"\0");
                hash_optional_doc(h, leading_docstring(&c.body));
                collect_stmt_docstrings(&c.body, Some(&qn), h);
            }
            Stmt::FunctionDef(f) => {
                let qn = qualified(f.name.as_str());
                h.update(b"F");
                h.update(qn.as_bytes());
                h.update(b"\0");
                hash_optional_doc(h, leading_docstring(&f.body));
                let nested = format!("{qn}.<locals>");
                collect_stmt_docstrings(&f.body, Some(&nested), h);
            }
            Stmt::If(i) => {
                collect_stmt_docstrings(&i.body, prefix, h);
                for cl in &i.elif_else_clauses {
                    collect_stmt_docstrings(&cl.body, prefix, h);
                }
            }
            Stmt::Try(t) => {
                collect_stmt_docstrings(&t.body, prefix, h);
                for heki_ast::raw_ast::ExceptHandler::ExceptHandler(hnd) in &t.handlers {
                    collect_stmt_docstrings(&hnd.body, prefix, h);
                }
                collect_stmt_docstrings(&t.orelse, prefix, h);
                collect_stmt_docstrings(&t.finalbody, prefix, h);
            }
            Stmt::With(w) => collect_stmt_docstrings(&w.body, prefix, h),
            Stmt::For(f) => {
                collect_stmt_docstrings(&f.body, prefix, h);
                collect_stmt_docstrings(&f.orelse, prefix, h);
            }
            Stmt::While(w) => {
                collect_stmt_docstrings(&w.body, prefix, h);
                collect_stmt_docstrings(&w.orelse, prefix, h);
            }
            Stmt::Match(m) => {
                for case in &m.cases {
                    collect_stmt_docstrings(&case.body, prefix, h);
                }
            }
            _ => {}
        }
    }
}

/// Hash docstrings and function signatures for dynamic `getattr`/`__doc__` invalidation.
pub(super) fn compute_attr_meta_fp(
    stmts: &[Stmt],
    functions: &[heki_semantic::FunctionFingerprint],
) -> String {
    let mut h = blake3::Hasher::new();
    h.update(b"M\0");
    hash_optional_doc(&mut h, leading_docstring(stmts));
    collect_stmt_docstrings(stmts, None, &mut h);
    for fp in functions {
        h.update(b"S");
        h.update(fp.qualname.as_bytes());
        h.update(&[0, u8::from(fp.is_overload)]);
        h.update(fp.signature.as_bytes());
    }
    h.finalize().to_hex().to_string()
}

pub fn module_raw_source_active(m: &ModuleFp, qn: &str) -> bool {
    (m.top_level_introspect & introspect_bits::RAW_SOURCE) != 0
        || m.symbol_introspect
            .get(qn)
            .is_some_and(|&b| (b & introspect_bits::RAW_SOURCE) != 0)
}

fn real_symbol_name(q: &str) -> &str {
    let q = q.strip_prefix("__code__:").unwrap_or(q);
    let q = q.strip_prefix("extsig:").unwrap_or(q);
    let q = q.strip_prefix("sig:").unwrap_or(q);
    let q = q.strip_prefix("line:").unwrap_or(q);
    if q == "*" { "" } else { q }
}

#[allow(clippy::too_many_arguments)]
pub fn capsule_introspection_fresh(
    cap: &super::super::CapsuleRecord,
    eff_mods: &BTreeSet<String>,
    ancestors: &[&str],
    old_fps: &BTreeMap<String, ModuleFp>,
    new_fps: &BTreeMap<String, ModuleFp>,
    col_import_symbols: &BTreeMap<String, Vec<(String, String)>>,
) -> bool {
    let mut active_bits = 0u8;
    let mut active_syms: BTreeSet<(String, String)> = cap.touched_symbols.iter().cloned().collect();
    for syms in cap.module_import_symbols.values() {
        for (t_rel, q) in syms {
            let real_q = real_symbol_name(q);
            if !real_q.is_empty() {
                active_syms.insert((t_rel.clone(), real_q.to_string()));
            }
        }
    }
    for mrel in eff_mods {
        if let Some(m) = old_fps.get(mrel) {
            active_bits |= m.top_level_introspect;
        }
        if let Some(m) = new_fps.get(mrel) {
            active_bits |= m.top_level_introspect;
        }
        if let Some(syms) = col_import_symbols.get(mrel) {
            for (t_rel, q) in syms {
                let real_q = real_symbol_name(q);
                if !real_q.is_empty() {
                    active_syms.insert((t_rel.clone(), real_q.to_string()));
                }
            }
        }
    }
    for cf in ancestors {
        for m in [old_fps.get(*cf), new_fps.get(*cf)].into_iter().flatten() {
            for (qn, &b) in &m.symbol_introspect {
                if qn.starts_with("pytest_") {
                    active_bits |= b;
                    active_syms.insert(((*cf).to_string(), qn.clone()));
                }
            }
        }
    }
    if cap.touched_symbols.is_empty() {
        for m in [old_fps.get(&cap.test_file), new_fps.get(&cap.test_file)]
            .into_iter()
            .flatten()
        {
            for &b in m.symbol_introspect.values() {
                active_bits |= b;
            }
        }
    } else {
        for (mrel, qn) in &active_syms {
            for m in [old_fps.get(mrel), new_fps.get(mrel)].into_iter().flatten() {
                if let Some(&b) = m.symbol_introspect.get(qn) {
                    active_bits |= b;
                }
            }
        }
    }

    use introspect_bits as ib;
    let check_code = (active_bits & ib::CODE_INTERNALS) != 0;
    let check_doc = (active_bits & ib::DOC_OR_ATTR_META) != 0;
    let dyn_code = check_code && check_doc;
    let check_raw = (active_bits & (ib::RAW_SOURCE | ib::CODE_POSITIONS)) != 0;
    let mut code_syms: BTreeSet<(String, String)> =
        cap.code_inspected_symbols.iter().cloned().collect();
    for mrel in eff_mods {
        for syms in [
            cap.module_import_symbols.get(mrel),
            col_import_symbols.get(mrel),
        ]
        .into_iter()
        .flatten()
        {
            for (t_rel, q) in syms {
                if let Some(real_q) = q.strip_prefix("__code__:") {
                    code_syms.insert((t_rel.clone(), real_q.to_string()));
                }
            }
        }
    }
    let has_line_notes = code_syms.iter().any(|(_, q)| q.starts_with("line:"));
    let has_code_notes = code_syms
        .iter()
        .any(|(_, q)| !q.starts_with("line:") && !q.starts_with("extsig:"));
    let check_lines = (active_bits & ib::LINE_NUMBERS) != 0
        || ((active_bits & ib::ATTR_F_LINENO) != 0 && !has_line_notes);
    let no_code_syms = !has_code_notes;
    for mrel in eff_mods {
        let (Some(old_m), Some(new_m)) = (old_fps.get(mrel), new_fps.get(mrel)) else {
            return false;
        };
        if ((check_raw || (check_code && no_code_syms)) && old_m.file_hash != new_m.file_hash)
            || ((check_doc || (check_code && no_code_syms))
                && old_m.attr_meta_fp != new_m.attr_meta_fp)
            || (check_lines && old_m.top_level_lines != new_m.top_level_lines)
        {
            return false;
        }
    }
    let symbol_lines_moved = |old_m: &ModuleFp, new_m: &ModuleFp, qn: &str| -> bool {
        let lookup_qn = qn.strip_suffix(".__annotate__").unwrap_or(qn);
        if let (Some(o), Some(n)) = (old_m.symbols.get(lookup_qn), new_m.symbols.get(lookup_qn)) {
            return o.first_lineno != n.first_lineno || o.live_stmt_lines != n.live_stmt_lines;
        }
        if old_m.is_top_level_covered_qualname(qn) && new_m.is_top_level_covered_qualname(qn) {
            return old_m.top_level_lines != new_m.top_level_lines;
        }
        true
    };
    for (mrel, qn) in &code_syms {
        let (Some(o), Some(n)) = (old_fps.get(mrel), new_fps.get(mrel)) else {
            return false;
        };
        if o.file_hash == n.file_hash {
            continue;
        }
        if let Some(target) = qn.strip_prefix("line:") {
            if target == "*" || target.is_empty() || symbol_lines_moved(o, n, target) {
                return false;
            }
            continue;
        }
        if qn.starts_with("sig:") || qn.starts_with("extsig:") {
            if o.attr_meta_fp != n.attr_meta_fp {
                return false;
            }
            continue;
        }
        if o.attr_meta_fp != n.attr_meta_fp
            || dyn_code
            || qn.is_empty()
            || symbol_lines_moved(o, n, qn)
        {
            return false;
        }
    }
    if check_lines {
        for (mrel, qn) in &active_syms {
            if qn.is_empty() {
                continue;
            }
            let (Some(old_m), Some(new_m)) = (old_fps.get(mrel), new_fps.get(mrel)) else {
                return false;
            };
            if old_m.file_hash == new_m.file_hash {
                continue;
            }
            if symbol_lines_moved(old_m, new_m, qn) {
                return false;
            }
        }
    } else if (active_bits & ib::ATTR_F_LINENO) != 0 {
        let mask = ib::HAS_GETFRAME | ib::ATTR_F_LINENO;
        for (mrel, qn) in &active_syms {
            if qn.is_empty() {
                continue;
            }
            let (Some(old_m), Some(new_m)) = (old_fps.get(mrel), new_fps.get(mrel)) else {
                return false;
            };
            if old_m.file_hash == new_m.file_hash {
                continue;
            }
            let flagged = (old_m.top_level_introspect & mask) != 0
                || (new_m.top_level_introspect & mask) != 0
                || old_m
                    .symbol_introspect
                    .get(qn)
                    .is_some_and(|&b| (b & mask) != 0)
                || new_m
                    .symbol_introspect
                    .get(qn)
                    .is_some_and(|&b| (b & mask) != 0);
            if flagged && symbol_lines_moved(old_m, new_m, qn) {
                return false;
            }
        }
    }
    true
}

struct AnchorCollector<'a> {
    line_idx: &'a LineIndex,
    anchors: Vec<(u8, u32, u32)>,
    multiline_depth: u32,
}

impl<'a> AnchorCollector<'a> {
    fn span_lines(&self, range: heki_ast::TextRange) -> (u32, u32) {
        let s = self.line_idx.line(range.start().to_u32());
        let end_off = range
            .end()
            .to_u32()
            .saturating_sub(1)
            .max(range.start().to_u32());
        let e = self.line_idx.line(end_off);
        (s, e.max(s))
    }

    fn push(&mut self, tag: u8, range: heki_ast::TextRange) {
        let (s, e) = self.span_lines(range);
        self.anchors.push((tag, s, e));
    }

    fn push_hdr(&mut self, tag: u8, range: heki_ast::TextRange) {
        let s = self.line_idx.line(range.start().to_u32());
        self.anchors.push((tag, s, s));
    }

    fn walk_stmt_shallow(&mut self, stmt: &Stmt) {
        match stmt {
            Stmt::FunctionDef(f) => {
                for d in &f.decorator_list {
                    self.visit_expr(&d.expression);
                }
                self.push_hdr(TAG_STMT, f.range());
            }
            Stmt::ClassDef(c) => {
                for d in &c.decorator_list {
                    self.visit_expr(&d.expression);
                }
                self.push(TAG_CLASS, c.range());
                if let Some(ref args) = c.arguments {
                    for a in &args.args {
                        self.visit_expr(a);
                    }
                    for kw in &args.keywords {
                        self.visit_expr(&kw.value);
                    }
                }
                for cs in &c.body {
                    self.walk_stmt_shallow(cs);
                }
            }
            Stmt::If(i) => {
                self.push_hdr(TAG_IF_HDR, i.range());
                self.visit_expr(&i.test);
                for bs in &i.body {
                    self.walk_stmt_shallow(bs);
                }
                for cl in &i.elif_else_clauses {
                    self.push_hdr(TAG_CLAUSE_HDR, cl.range());
                    if let Some(ref t) = cl.test {
                        self.visit_expr(t);
                    }
                    for bs in &cl.body {
                        self.walk_stmt_shallow(bs);
                    }
                }
            }
            other => {
                let (s, e) = self.span_lines(other.range());
                self.anchors.push((TAG_STMT, s, e));
                if e > s {
                    self.multiline_depth += 1;
                }
                visitor::walk_stmt(self, other);
                if e > s {
                    self.multiline_depth -= 1;
                }
            }
        }
    }
}

impl<'a, 'b> Visitor<'b> for AnchorCollector<'a> {
    fn visit_stmt(&mut self, stmt: &'b Stmt) {
        match stmt {
            Stmt::If(i) => {
                self.push_hdr(TAG_IF_HDR, i.range());
                self.visit_expr(&i.test);
                for bs in &i.body {
                    self.visit_stmt(bs);
                }
                for cl in &i.elif_else_clauses {
                    self.push_hdr(TAG_CLAUSE_HDR, cl.range());
                    if let Some(ref t) = cl.test {
                        self.visit_expr(t);
                    }
                    for bs in &cl.body {
                        self.visit_stmt(bs);
                    }
                }
            }
            Stmt::ClassDef(c) => {
                let (s, e) = self.span_lines(c.range());
                self.anchors.push((TAG_CLASS, s, e));
                if e > s {
                    self.multiline_depth += 1;
                }
                visitor::walk_stmt(self, stmt);
                if e > s {
                    self.multiline_depth -= 1;
                }
            }
            other => {
                let (s, e) = self.span_lines(other.range());
                self.anchors.push((TAG_STMT, s, e));
                if e > s {
                    self.multiline_depth += 1;
                }
                visitor::walk_stmt(self, other);
                if e > s {
                    self.multiline_depth -= 1;
                }
            }
        }
    }

    fn visit_expr(&mut self, expr: &'b Expr) {
        let tag = match expr {
            Expr::Lambda(_) => TAG_LAMBDA,
            Expr::ListComp(_) | Expr::SetComp(_) | Expr::DictComp(_) | Expr::Generator(_) => {
                TAG_COMP
            }
            _ => TAG_EXPR,
        };
        let (s, e) = self.span_lines(expr.range());
        if tag != TAG_EXPR || e > s || self.multiline_depth > 0 {
            self.anchors.push((tag, s, e));
        }
        if e > s {
            self.multiline_depth += 1;
        }
        visitor::walk_expr(self, expr);
        if e > s {
            self.multiline_depth -= 1;
        }
    }
}

pub(super) fn collect_top_anchors(stmts: &[Stmt], line_idx: &LineIndex) -> Vec<(u8, u32, u32)> {
    let mut c = AnchorCollector {
        line_idx,
        anchors: Vec::new(),
        multiline_depth: 0,
    };
    for s in stmts {
        c.walk_stmt_shallow(s);
    }
    c.anchors
}

pub(super) type InnerAnchorMap = FxHashMap<(String, bool, u32), Vec<(u8, u32, u32)>>;

pub(super) fn collect_function_inner_anchors(
    stmts: &[Stmt],
    line_idx: &LineIndex,
) -> InnerAnchorMap {
    let mut out = FxHashMap::default();
    let mut ov_counts: FxHashMap<String, u32> = FxHashMap::default();
    let mut non_ov_counts: FxHashMap<String, u32> = FxHashMap::default();
    fn is_overload_fn(f: &heki_ast::raw_ast::StmtFunctionDef) -> bool {
        f.decorator_list.iter().any(|d| match &d.expression {
            Expr::Name(n) => n.id.as_str() == "overload",
            Expr::Attribute(a) => a.attr.as_str() == "overload",
            _ => false,
        })
    }
    fn walk(
        stmts: &[Stmt],
        cls_prefix: Option<&str>,
        line_idx: &LineIndex,
        ov_counts: &mut FxHashMap<String, u32>,
        non_ov_counts: &mut FxHashMap<String, u32>,
        out: &mut InnerAnchorMap,
    ) {
        for s in stmts {
            match s {
                Stmt::FunctionDef(f) => {
                    let qn = match cls_prefix {
                        Some(p) => format!("{p}.{}", f.name.as_str()),
                        None => f.name.as_str().to_string(),
                    };
                    let ov = is_overload_fn(f);
                    let counts = if ov {
                        &mut *ov_counts
                    } else {
                        &mut *non_ov_counts
                    };
                    let ord = *counts.entry(qn.clone()).or_insert(0);
                    *counts.get_mut(&qn).unwrap() += 1;
                    let mut c = AnchorCollector {
                        line_idx,
                        anchors: Vec::new(),
                        multiline_depth: 0,
                    };
                    for bs in &f.body {
                        c.visit_stmt(bs);
                    }
                    out.insert((qn, ov, ord), c.anchors);
                }
                Stmt::ClassDef(cl) => {
                    let next = match cls_prefix {
                        Some(p) => format!("{p}.{}", cl.name.as_str()),
                        None => cl.name.as_str().to_string(),
                    };
                    walk(
                        &cl.body,
                        Some(&next),
                        line_idx,
                        ov_counts,
                        non_ov_counts,
                        out,
                    );
                }
                Stmt::If(i) => {
                    walk(&i.body, cls_prefix, line_idx, ov_counts, non_ov_counts, out);
                    for cl in &i.elif_else_clauses {
                        walk(
                            &cl.body,
                            cls_prefix,
                            line_idx,
                            ov_counts,
                            non_ov_counts,
                            out,
                        );
                    }
                }
                Stmt::Try(t) => {
                    walk(&t.body, cls_prefix, line_idx, ov_counts, non_ov_counts, out);
                    for heki_ast::raw_ast::ExceptHandler::ExceptHandler(hnd) in &t.handlers {
                        walk(
                            &hnd.body,
                            cls_prefix,
                            line_idx,
                            ov_counts,
                            non_ov_counts,
                            out,
                        );
                    }
                    walk(
                        &t.orelse,
                        cls_prefix,
                        line_idx,
                        ov_counts,
                        non_ov_counts,
                        out,
                    );
                    walk(
                        &t.finalbody,
                        cls_prefix,
                        line_idx,
                        ov_counts,
                        non_ov_counts,
                        out,
                    );
                }
                _ => {}
            }
        }
    }
    walk(
        stmts,
        None,
        line_idx,
        &mut ov_counts,
        &mut non_ov_counts,
        &mut out,
    );
    out
}

pub struct ModuleLineRemap {
    pub line_map: FxHashMap<u32, u32>,
    pub first_map: FxHashMap<u32, u32>,
    pub uniform_spans: Vec<(u32, u32, i64)>,
    pub changed_old_lines: FxHashSet<u32>,
}

impl ModuleLineRemap {
    pub fn map_line(&self, old_line: u32) -> Option<u32> {
        if self.changed_old_lines.contains(&old_line) {
            return None;
        }
        if let Some(&nl) = self.line_map.get(&old_line) {
            return Some(nl);
        }
        for &(start, end, delta) in &self.uniform_spans {
            if old_line >= start && old_line <= end {
                let shifted = old_line as i64 + delta;
                return (shifted > 0).then_some(shifted as u32);
            }
        }
        None
    }

    pub fn map_arc_endpoint(&self, endpoint: i64) -> Option<i64> {
        if endpoint < 0 {
            let old_first = (-endpoint) as u32;
            let new_first = self
                .first_map
                .get(&old_first)
                .copied()
                .or_else(|| self.line_map.get(&old_first).copied())?;
            Some(-(new_first as i64))
        } else {
            self.map_line(endpoint as u32).map(|ln| ln as i64)
        }
    }
}

fn apply_anchor_pairs(
    old_anchors: &[(u8, u32, u32)],
    new_anchors: &[(u8, u32, u32)],
    line_map: &mut FxHashMap<u32, u32>,
    first_map: &mut FxHashMap<u32, u32>,
    uniform_spans: &mut Vec<(u32, u32, i64)>,
) {
    if old_anchors.is_empty()
        || old_anchors.len() != new_anchors.len()
        || old_anchors
            .iter()
            .zip(new_anchors.iter())
            .any(|(a, b)| a.0 != b.0)
    {
        return;
    }
    for (&(tag, os, oe), &(_, ns, ne)) in old_anchors.iter().zip(new_anchors.iter()) {
        line_map.entry(os).or_insert(ns);
        line_map.entry(oe).or_insert(ne);
        if matches!(tag, TAG_CLASS | TAG_LAMBDA | TAG_COMP) {
            first_map.entry(os).or_insert(ns);
        }
        let delta = ns as i64 - os as i64;
        if ne.saturating_sub(ns) == oe.saturating_sub(os)
            && old_anchors
                .iter()
                .zip(new_anchors.iter())
                .all(|(&(_, ios, ioe), &(_, ins, ine))| {
                    !(ios >= os && ioe <= oe)
                        || (ins as i64 - ios as i64 == delta && ine as i64 - ioe as i64 == delta)
                })
        {
            uniform_spans.push((os, oe, delta));
        }
    }
}

pub type RemappedCovMaps = (BTreeMap<String, Vec<u32>>, BTreeMap<String, Vec<[i64; 2]>>);

/// Remap line and branch coverage maps across semantic-preserving edits.
pub fn remap_cov_maps(
    cov_lines: &BTreeMap<String, Vec<u32>>,
    branch_arcs: &BTreeMap<String, Vec<[i64; 2]>>,
    data_reads: &[super::super::DataReadEntry],
    old_fps: &BTreeMap<String, ModuleFp>,
    new_fps: &BTreeMap<String, ModuleFp>,
    run_cov_branch: bool,
) -> Option<RemappedCovMaps> {
    let mut new_cov: BTreeMap<String, Vec<u32>> = BTreeMap::new();
    let mut cache: FxHashMap<String, Option<ModuleLineRemap>> = FxHashMap::default();
    for (mrel, lines) in cov_lines {
        let (Some(old_m), Some(new_m)) = (old_fps.get(mrel), new_fps.get(mrel)) else {
            if data_reads.iter().any(|d| d.rel_path == *mrel) {
                new_cov.insert(mrel.clone(), lines.clone());
                continue;
            }
            return None;
        };
        if old_m.file_hash == new_m.file_hash {
            new_cov.insert(mrel.clone(), lines.clone());
            continue;
        }
        if old_m.top_level_fp != new_m.top_level_fp {
            return None;
        }
        let rmap = cache
            .entry(mrel.clone())
            .or_insert_with(|| build_line_remap(old_m, new_m))
            .as_ref()?;
        let mut out = BTreeSet::new();
        for &ol in lines {
            out.insert(rmap.map_line(ol)?);
        }
        new_cov.insert(mrel.clone(), out.into_iter().collect());
    }

    let mut new_arcs: BTreeMap<String, Vec<[i64; 2]>> = BTreeMap::new();
    if run_cov_branch {
        for (mrel, arcs) in branch_arcs {
            let (Some(old_m), Some(new_m)) = (old_fps.get(mrel), new_fps.get(mrel)) else {
                if data_reads.iter().any(|d| d.rel_path == *mrel) {
                    new_arcs.insert(mrel.clone(), arcs.clone());
                    continue;
                }
                return None;
            };
            if old_m.file_hash == new_m.file_hash {
                new_arcs.insert(mrel.clone(), arcs.clone());
                continue;
            }
            if old_m.top_level_fp != new_m.top_level_fp {
                return None;
            }
            let rmap = cache
                .entry(mrel.clone())
                .or_insert_with(|| build_line_remap(old_m, new_m))
                .as_ref()?;
            let mut out = BTreeSet::new();
            for &[a, b] in arcs {
                let is_module_exit = b == -1
                    && a > 0
                    && old_m.top_level_lines.binary_search(&(a as u32)).is_ok()
                    && !old_m
                        .symbols
                        .values()
                        .any(|s| s.first_lineno == 1 && (a as u32) <= s.end_lineno);
                let nb = if is_module_exit {
                    -1
                } else {
                    rmap.map_arc_endpoint(b)?
                };
                out.insert([rmap.map_arc_endpoint(a)?, nb]);
            }
            new_arcs.insert(mrel.clone(), out.into_iter().collect());
        }
    }
    Some((new_cov, new_arcs))
}

pub fn build_line_remap(old: &ModuleFp, new: &ModuleFp) -> Option<ModuleLineRemap> {
    if old.file_hash == new.file_hash || old.unsafe_ast_shift || new.unsafe_ast_shift {
        return None;
    }
    if old.top_level_lines.len() != new.top_level_lines.len() {
        return None;
    }
    let mut line_map = FxHashMap::default();
    let mut first_map = FxHashMap::default();
    let mut uniform_spans = Vec::new();
    let mut changed_old_lines = FxHashSet::default();
    for (&ol, &nl) in old.top_level_lines.iter().zip(new.top_level_lines.iter()) {
        line_map.insert(ol, nl);
    }
    apply_anchor_pairs(
        &old.top_anchors,
        &new.top_anchors,
        &mut line_map,
        &mut first_map,
        &mut uniform_spans,
    );
    if !old.function_spans.is_empty() || !new.function_spans.is_empty() {
        let mut old_counts: FxHashMap<(&str, bool), u32> = FxHashMap::default();
        let mut new_counts: FxHashMap<(&str, bool), u32> = FxHashMap::default();
        let mut new_by_key: FxHashMap<(&str, bool, u32), &FunctionSpanFp> = FxHashMap::default();
        for sp in &old.function_spans {
            *old_counts
                .entry((sp.qualname.as_str(), sp.is_overload))
                .or_insert(0) += 1;
        }
        for sp in &new.function_spans {
            *new_counts
                .entry((sp.qualname.as_str(), sp.is_overload))
                .or_insert(0) += 1;
            new_by_key.insert((sp.qualname.as_str(), sp.is_overload, sp.ordinal), sp);
        }
        for osym in &old.function_spans {
            let group_key = (osym.qualname.as_str(), osym.is_overload);
            if old_counts.get(&group_key) != new_counts.get(&group_key) {
                changed_old_lines.extend(osym.live_stmt_lines.iter().copied());
                continue;
            }
            let Some(nsym) =
                new_by_key.get(&(osym.qualname.as_str(), osym.is_overload, osym.ordinal))
            else {
                changed_old_lines.extend(osym.live_stmt_lines.iter().copied());
                continue;
            };
            if !osym.is_overload {
                first_map.insert(osym.first_lineno, nsym.first_lineno);
            }
            if osym.body_fp == nsym.body_fp
                && osym.live_stmt_lines.len() == nsym.live_stmt_lines.len()
            {
                let mut uniform_delta: Option<i64> = None;
                let mut is_uniform = !osym.is_overload && !osym.live_stmt_lines.is_empty();
                for (&ol, &nl) in osym.live_stmt_lines.iter().zip(nsym.live_stmt_lines.iter()) {
                    line_map.insert(ol, nl);
                    let d = nl as i64 - ol as i64;
                    if let Some(prev) = uniform_delta {
                        if prev != d {
                            is_uniform = false;
                        }
                    } else {
                        uniform_delta = Some(d);
                    }
                }
                if is_uniform
                    && let Some(delta) = uniform_delta
                    && (nsym.first_lineno as i64 - osym.first_lineno as i64) == delta
                    && (nsym.end_lineno as i64 - osym.end_lineno as i64) == delta
                {
                    uniform_spans.push((osym.first_lineno, osym.end_lineno, delta));
                }
                apply_anchor_pairs(
                    &osym.inner_anchors,
                    &nsym.inner_anchors,
                    &mut line_map,
                    &mut first_map,
                    &mut uniform_spans,
                );
            } else {
                changed_old_lines.extend(osym.live_stmt_lines.iter().copied());
            }
        }
    } else {
        for (qn, osym) in &old.symbols {
            let Some(nsym) = new.symbols.get(qn) else {
                changed_old_lines.extend(osym.live_stmt_lines.iter().copied());
                continue;
            };
            let is_overload_stub = qn.contains("@overload#");
            if !is_overload_stub {
                first_map.insert(osym.first_lineno, nsym.first_lineno);
            }
            if osym.body_fp == nsym.body_fp
                && osym.live_stmt_lines.len() == nsym.live_stmt_lines.len()
            {
                let mut uniform_delta: Option<i64> = None;
                let mut is_uniform = !is_overload_stub && !osym.live_stmt_lines.is_empty();
                for (&ol, &nl) in osym.live_stmt_lines.iter().zip(nsym.live_stmt_lines.iter()) {
                    line_map.insert(ol, nl);
                    let d = nl as i64 - ol as i64;
                    if let Some(prev) = uniform_delta {
                        if prev != d {
                            is_uniform = false;
                        }
                    } else {
                        uniform_delta = Some(d);
                    }
                }
                if is_uniform
                    && let Some(delta) = uniform_delta
                    && (nsym.first_lineno as i64 - osym.first_lineno as i64) == delta
                    && (nsym.end_lineno as i64 - osym.end_lineno as i64) == delta
                {
                    uniform_spans.push((osym.first_lineno, osym.end_lineno, delta));
                }
            } else {
                changed_old_lines.extend(osym.live_stmt_lines.iter().copied());
            }
        }
    }
    uniform_spans.sort_by_key(|&(s, e, _)| e.saturating_sub(s));
    Some(ModuleLineRemap {
        line_map,
        first_map,
        uniform_spans,
        changed_old_lines,
    })
}
