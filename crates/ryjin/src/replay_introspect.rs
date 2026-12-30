//! Symbol-scoped, category-separated introspection tracking and AST anchors
//! for sound `--replay-cache` invalidation and `--cov --cov-branch` line remapping.

use super::{FunctionSpanFp, ModuleFp};
use heki_ast::raw_ast::visitor::{self, Visitor};
use heki_ast::raw_ast::{Expr, Stmt};
use heki_ast::{LineIndex, Ranged};
use heki_semantic::SemanticModel;
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::{BTreeMap, BTreeSet};

pub mod introspect_bits {
    pub const RAW_SOURCE: u8 = 1 << 0;
    pub const DOC_OR_ATTR_META: u8 = 1 << 1;
    pub const CODE_INTERNALS: u8 = 1 << 2;
    pub const LINE_NUMBERS: u8 = 1 << 3;
    pub const CODE_POSITIONS: u8 = 1 << 4;
}

const TAG_STMT: u8 = 1;
const TAG_IF_HDR: u8 = 2;
const TAG_CLASS: u8 = 3;
const TAG_LAMBDA: u8 = 4;
const TAG_COMP: u8 = 5;
const TAG_EXPR: u8 = 6;
const TAG_CLAUSE_HDR: u8 = 7;

fn introspect_bits_for_attr(attr: &str) -> u8 {
    match attr {
        "getsource" | "getsourcelines" | "findsource" | "linecache" | "doctest" => {
            introspect_bits::RAW_SOURCE
        }
        "__doc__" | "__annotations__" | "__defaults__" | "__kwdefaults__" | "getdoc"
        | "cleandoc" => introspect_bits::DOC_OR_ATTR_META,
        "__code__" | "co_consts" | "co_names" | "co_varnames" | "co_freevars" | "co_cellvars" => {
            introspect_bits::CODE_INTERNALS
        }
        "co_code" | "co_positions" | "co_lines" | "co_lnotab" | "co_linetable"
        | "findlinestarts" | "starts_line" | "positions" => introspect_bits::CODE_POSITIONS,
        "co_firstlineno" | "f_lineno" | "tb_lineno" | "format_exc" | "print_exc" | "extract_tb"
        | "format_tb" | "extract_stack" | "format_stack" | "getframeinfo" | "getouterframes"
        | "getinnerframes" => introspect_bits::LINE_NUMBERS,
        _ => 0,
    }
}

fn introspect_bits_for_dotted(dotted: &str) -> u8 {
    use introspect_bits as ib;
    let mut bits = dotted
        .rsplit('.')
        .next()
        .map_or(0, introspect_bits_for_attr);
    if dotted == "dis" || dotted.starts_with("dis.") {
        bits |= ib::CODE_INTERNALS;
    }
    if matches!(dotted, "doctest" | "linecache")
        || dotted.starts_with("doctest.")
        || dotted.starts_with("linecache.")
    {
        bits |= ib::RAW_SOURCE;
    }
    bits | match dotted {
        "dis.findlinestarts" | "dis.dis" | "dis.distb" | "dis.code_info" | "dis.show_code"
        | "dis.Bytecode" => ib::CODE_POSITIONS,
        "inspect.signature" | "inspect.getdoc" | "inspect.cleandoc" => ib::DOC_OR_ATTR_META,
        "inspect.getsource" | "inspect.getsourcelines" | "inspect.findsource" => ib::RAW_SOURCE,
        "inspect.stack"
        | "inspect.trace"
        | "inspect.getframeinfo"
        | "inspect.getouterframes"
        | "inspect.getinnerframes"
        | "traceback.format_exc"
        | "traceback.print_exc"
        | "traceback.extract_tb"
        | "traceback.format_tb"
        | "traceback.extract_stack"
        | "traceback.format_stack" => ib::LINE_NUMBERS,
        _ => 0,
    }
}

fn is_warn_capture(name: &str) -> bool {
    matches!(
        name,
        "warns" | "recwarn" | "catch_warnings" | "WarningMessage"
    )
}

struct IntrospectScanner<'m> {
    sem: &'m SemanticModel,
    aliases: FxHashMap<String, String>,
    top_bits: u8,
    sym_bits: BTreeMap<String, u8>,
    current_qn: Option<String>,
    fn_flags: u8, // bit0: caplog_param, bit1: caplog_attr, bit2: warn_capture, bit3: attr_lineno
}

impl<'m> IntrospectScanner<'m> {
    fn new(sem: &'m SemanticModel) -> Self {
        let mut aliases = FxHashMap::default();
        let mut top_bits = 0u8;
        for imp in &sem.imports {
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
                aliases.insert(imp.bound_name.clone(), full.clone());
                top_bits |= introspect_bits_for_dotted(&full);
            }
        }
        Self {
            sem,
            aliases,
            top_bits,
            sym_bits: BTreeMap::new(),
            current_qn: None,
            fn_flags: 0,
        }
    }

    fn record(&mut self, bits: u8) {
        if bits == 0 {
            return;
        }
        if let Some(ref qn) = self.current_qn {
            *self.sym_bits.entry(qn.clone()).or_insert(0) |= bits;
        } else {
            self.top_bits |= bits;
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

    fn visit_with_qn(&mut self, qn: Option<String>, stmts: &[Stmt]) {
        let prev = std::mem::replace(&mut self.current_qn, qn);
        for s in stmts {
            self.visit_stmt(s);
        }
        self.current_qn = prev;
    }

    fn visit_class_body(&mut self, class_qn: &str, body: &[Stmt]) {
        for s in body {
            if self.sem.in_type_checking(s.range().start().to_u32()) {
                continue;
            }
            match s {
                Stmt::FunctionDef(f) => self.visit_function(Some(class_qn), f),
                Stmt::ClassDef(c) => {
                    for d in &c.decorator_list {
                        self.visit_expr(&d.expression);
                    }
                    if let Some(ref args) = c.arguments {
                        for a in &args.args {
                            self.visit_expr(a);
                        }
                        for kw in &args.keywords {
                            self.visit_expr(&kw.value);
                        }
                    }
                    let nested_qn = format!("{class_qn}.{}", c.name.as_str());
                    let prev = self.current_qn.take();
                    self.visit_class_body(&nested_qn, &c.body);
                    self.current_qn = prev;
                }
                Stmt::If(i) => {
                    self.visit_expr(&i.test);
                    self.visit_class_body(class_qn, &i.body);
                    for cl in &i.elif_else_clauses {
                        if let Some(ref t) = cl.test {
                            self.visit_expr(t);
                        }
                        self.visit_class_body(class_qn, &cl.body);
                    }
                }
                Stmt::Try(t) => {
                    self.visit_class_body(class_qn, &t.body);
                    for heki_ast::raw_ast::ExceptHandler::ExceptHandler(hnd) in &t.handlers {
                        if let Some(ref ty) = hnd.type_ {
                            self.visit_expr(ty);
                        }
                        self.visit_class_body(class_qn, &hnd.body);
                    }
                    self.visit_class_body(class_qn, &t.orelse);
                    self.visit_class_body(class_qn, &t.finalbody);
                }
                Stmt::With(w) => {
                    for item in &w.items {
                        self.visit_expr(&item.context_expr);
                        if let Some(ref opt) = item.optional_vars {
                            self.visit_expr(opt);
                        }
                    }
                    self.visit_class_body(class_qn, &w.body);
                }
                Stmt::For(f) => {
                    self.visit_expr(&f.target);
                    self.visit_expr(&f.iter);
                    self.visit_class_body(class_qn, &f.body);
                    self.visit_class_body(class_qn, &f.orelse);
                }
                Stmt::While(w) => {
                    self.visit_expr(&w.test);
                    self.visit_class_body(class_qn, &w.body);
                    self.visit_class_body(class_qn, &w.orelse);
                }
                Stmt::Match(m) => {
                    self.visit_expr(&m.subject);
                    for case in &m.cases {
                        if let Some(ref guard) = case.guard {
                            self.visit_expr(guard);
                        }
                        self.visit_class_body(class_qn, &case.body);
                    }
                }
                other => self.visit_stmt(other),
            }
        }
    }

    fn visit_function(
        &mut self,
        class_prefix: Option<&str>,
        f: &heki_ast::raw_ast::StmtFunctionDef,
    ) {
        for d in &f.decorator_list {
            self.visit_expr(&d.expression);
        }
        let ps = &f.parameters;
        for p in ps.posonlyargs.iter().chain(&ps.args).chain(&ps.kwonlyargs) {
            if let Some(ref def) = p.default {
                self.visit_expr(def);
            }
            if let Some(ref ann) = p.parameter.annotation {
                self.visit_expr(ann);
            }
        }
        if let Some(ref va) = ps.vararg
            && let Some(ref ann) = va.annotation
        {
            self.visit_expr(ann);
        }
        if let Some(ref kw) = ps.kwarg
            && let Some(ref ann) = kw.annotation
        {
            self.visit_expr(ann);
        }
        if let Some(ref ret) = f.returns {
            self.visit_expr(ret);
        }
        let qn = match class_prefix {
            Some(p) => format!("{p}.{}", f.name.as_str()),
            None => f.name.as_str().to_string(),
        };
        let target_qn = self.current_qn.clone().unwrap_or(qn);
        let prev_flags = self.fn_flags;
        let has_caplog = ps
            .posonlyargs
            .iter()
            .chain(&ps.args)
            .chain(&ps.kwonlyargs)
            .any(|p| p.parameter.name.as_str() == "caplog");
        self.fn_flags = u8::from(has_caplog);
        self.visit_with_qn(Some(target_qn), &f.body);
        if (self.fn_flags & 0b0011) == 0b0011
            || (self.fn_flags & 0b1001) == 0b1001
            || (self.fn_flags & 0b1100) == 0b1100
        {
            self.record(introspect_bits::LINE_NUMBERS);
        }
        self.fn_flags = prev_flags;
    }
}

impl<'a, 'm> Visitor<'a> for IntrospectScanner<'m> {
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        let start = stmt.range().start().to_u32();
        if self.sem.in_type_checking(start) {
            return;
        }
        match stmt {
            Stmt::Import(im) => {
                for a in &im.names {
                    self.record(introspect_bits_for_dotted(a.name.as_str()));
                }
            }
            Stmt::ImportFrom(im) if im.level == 0 => {
                let m = im.module.as_deref().unwrap_or("");
                for a in &im.names {
                    let full = if m.is_empty() {
                        a.name.to_string()
                    } else {
                        format!("{m}.{}", a.name)
                    };
                    self.record(introspect_bits_for_dotted(&full));
                }
            }
            Stmt::FunctionDef(f) if self.current_qn.is_none() => {
                self.visit_function(None, f);
            }
            Stmt::FunctionDef(f) => {
                let enclosing = self.current_qn.clone();
                self.visit_function(None, f);
                self.current_qn = enclosing;
            }
            Stmt::ClassDef(c) if self.current_qn.is_none() => {
                for d in &c.decorator_list {
                    self.visit_expr(&d.expression);
                }
                if let Some(ref args) = c.arguments {
                    for a in &args.args {
                        self.visit_expr(a);
                    }
                    for kw in &args.keywords {
                        self.visit_expr(&kw.value);
                    }
                }
                self.visit_class_body(c.name.as_str(), &c.body);
            }
            _ => visitor::walk_stmt(self, stmt),
        }
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        let start = expr.range().start().to_u32();
        if self.sem.in_type_checking(start) {
            return;
        }
        match expr {
            Expr::Name(n) => {
                let id = n.id.as_str();
                if is_warn_capture(id) {
                    self.fn_flags |= 0b0100;
                }
                let bits = introspect_bits_for_attr(id)
                    | self
                        .aliases
                        .get(id)
                        .map(|d| introspect_bits_for_dotted(d))
                        .unwrap_or(0);
                self.record(bits);
            }
            Expr::Attribute(a) => {
                let attr = a.attr.as_str();
                if attr == "lineno" {
                    self.fn_flags |= 0b1000;
                }
                if is_warn_capture(attr) {
                    self.fn_flags |= 0b0100;
                }
                if matches!(attr, "text" | "lineno" | "records")
                    && matches!(&*a.value, Expr::Name(n) if n.id.as_str() == "caplog")
                {
                    self.fn_flags |= 0b0010;
                }
                self.record(introspect_bits_for_attr(attr));
                if let Some(dotted) = self.resolve_dotted(expr) {
                    self.record(introspect_bits_for_dotted(&dotted));
                }
                visitor::walk_expr(self, expr);
            }
            Expr::Call(call) => {
                if let Some(dotted) = self.resolve_dotted(&call.func) {
                    self.record(introspect_bits_for_dotted(&dotted));
                    if matches!(dotted.as_str(), "getattr" | "hasattr") {
                        if let Some(Expr::StringLiteral(sl)) = call.arguments.args.get(1) {
                            self.record(introspect_bits_for_attr(sl.value.to_str()));
                        } else {
                            self.record(introspect_bits::DOC_OR_ATTR_META);
                        }
                    }
                }
                visitor::walk_expr(self, expr);
            }
            _ => visitor::walk_expr(self, expr),
        }
    }
}

pub(super) fn collect_module_introspection(
    stmts: &[Stmt],
    sem: &SemanticModel,
) -> (u8, BTreeMap<String, u8>) {
    let mut scanner = IntrospectScanner::new(sem);
    for s in stmts {
        scanner.visit_stmt(s);
    }
    (scanner.top_bits, scanner.sym_bits)
}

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
        active_syms.extend(syms.iter().cloned());
    }
    for mrel in eff_mods {
        if let Some(m) = old_fps.get(mrel) {
            active_bits |= m.top_level_introspect;
        }
        if let Some(m) = new_fps.get(mrel) {
            active_bits |= m.top_level_introspect;
        }
        if let Some(syms) = col_import_symbols.get(mrel) {
            active_syms.extend(syms.iter().cloned());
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
    let check_lines = (active_bits & ib::LINE_NUMBERS) != 0;
    let no_code_syms = cap.code_inspected_symbols.is_empty();
    for mrel in eff_mods {
        let (Some(old_m), Some(new_m)) = (old_fps.get(mrel), new_fps.get(mrel)) else {
            return false;
        };
        if ((check_raw || (dyn_code && no_code_syms)) && old_m.file_hash != new_m.file_hash)
            || ((check_doc || (check_code && no_code_syms))
                && old_m.attr_meta_fp != new_m.attr_meta_fp)
            || (check_lines && old_m.top_level_lines != new_m.top_level_lines)
        {
            return false;
        }
    }
    if check_code && !no_code_syms {
        for (mrel, _) in &cap.code_inspected_symbols {
            if let (Some(o), Some(n)) = (old_fps.get(mrel), new_fps.get(mrel))
                && (o.attr_meta_fp != n.attr_meta_fp || (dyn_code && o.file_hash != n.file_hash))
            {
                return false;
            }
        }
    }
    if check_lines || check_code {
        let syms: Box<dyn Iterator<Item = &(String, String)>> = if check_lines {
            Box::new(active_syms.iter())
        } else {
            Box::new(cap.code_inspected_symbols.iter())
        };
        for (mrel, qn) in syms {
            let (Some(old_m), Some(new_m)) = (old_fps.get(mrel), new_fps.get(mrel)) else {
                continue;
            };
            if old_m.is_top_level_covered_qualname(qn) && new_m.is_top_level_covered_qualname(qn) {
                continue;
            }
            if let (Some(o), Some(n)) = (old_m.symbols.get(qn), new_m.symbols.get(qn))
                && (o.first_lineno != n.first_lineno || o.live_stmt_lines != n.live_stmt_lines)
            {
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
