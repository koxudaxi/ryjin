//! AST introspection category scanner for `--replay-cache`.

use heki_ast::Ranged;
use heki_ast::raw_ast::visitor::{self, Visitor};
use heki_ast::raw_ast::{CmpOp, Expr, Stmt, UnaryOp};
use heki_semantic::SemanticModel;
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::BTreeMap;

pub mod introspect_bits {
    pub const RAW_SOURCE: u8 = 1 << 0;
    pub const DOC_OR_ATTR_META: u8 = 1 << 1;
    pub const CODE_INTERNALS: u8 = 1 << 2;
    pub const LINE_NUMBERS: u8 = 1 << 3;
    pub const CODE_POSITIONS: u8 = 1 << 4;
    pub const ATTR_F_LINENO: u8 = 1 << 5;
    pub const HAS_GETFRAME: u8 = 1 << 6;
}

pub(super) fn introspect_bits_for_attr(attr: &str) -> u8 {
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
        | "findlinestarts" | "get_instructions" | "Bytecode" | "disassemble" | "disco"
        | "gi_code" | "cr_code" | "ag_code" | "f_lasti" => introspect_bits::CODE_POSITIONS,
        "f_lineno" => introspect_bits::ATTR_F_LINENO,
        "_getframe" | "currentframe" => introspect_bits::HAS_GETFRAME,
        "co_firstlineno" | "tb_lineno" | "tb_frame" | "gi_frame" | "cr_frame" | "ag_frame"
        | "format_exc" | "print_exc" | "extract_tb" | "format_tb" | "extract_stack"
        | "format_stack" | "getframeinfo" | "getouterframes" | "getinnerframes"
        | "TracebackException" | "walk_tb" | "walk_stack" => introspect_bits::LINE_NUMBERS,
        _ => 0,
    }
}

fn introspect_bits_for_dotted(dotted: &str) -> u8 {
    use introspect_bits as ib;
    let mut bits = dotted
        .rsplit('.')
        .next()
        .map_or(0, introspect_bits_for_attr);
    if matches!(dotted, "tracemalloc" | "bdb" | "pdb")
        || dotted.starts_with("tracemalloc.")
        || dotted.starts_with("bdb.")
        || dotted.starts_with("pdb.")
    {
        bits |= ib::LINE_NUMBERS;
    }
    if matches!(dotted, "doctest" | "linecache")
        || dotted.starts_with("doctest.")
        || dotted.starts_with("linecache.")
    {
        bits |= ib::RAW_SOURCE;
    }
    bits | match dotted {
        "dis.findlinestarts"
        | "dis.get_instructions"
        | "dis.dis"
        | "dis.distb"
        | "dis.disassemble"
        | "dis.disco"
        | "dis.code_info"
        | "dis.show_code"
        | "dis.Bytecode" => ib::CODE_POSITIONS,
        "inspect.signature" | "inspect.getdoc" | "inspect.cleandoc" => ib::DOC_OR_ATTR_META,
        "inspect.getsource" | "inspect.getsourcelines" | "inspect.findsource" => ib::RAW_SOURCE,
        "sys._getframe" | "inspect.currentframe" => ib::HAS_GETFRAME,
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

struct IntrospectScanner<'m> {
    sem: &'m SemanticModel,
    aliases: FxHashMap<String, String>,
    frame_vars: FxHashSet<String>,
    top_bits: u8,
    sym_bits: BTreeMap<String, u8>,
    current_qn: Option<String>,
}

impl<'m> IntrospectScanner<'m> {
    fn new(sem: &'m SemanticModel) -> Self {
        let mut aliases = FxHashMap::default();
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
                aliases.insert(imp.bound_name.clone(), full);
            }
        }
        Self {
            sem,
            aliases,
            frame_vars: FxHashSet::default(),
            top_bits: 0,
            sym_bits: BTreeMap::new(),
            current_qn: None,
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

    fn is_frame_call(&self, expr: &Expr) -> bool {
        matches!(
            expr,
            Expr::Call(c)
                if matches!(
                    self.resolve_dotted(&c.func).as_deref(),
                    Some("sys._getframe" | "inspect.currentframe" | "_getframe" | "currentframe")
                )
        )
    }

    fn visit_call_args_only(&mut self, expr: &Expr) {
        if let Expr::Call(c) = expr {
            for a in &c.arguments.args {
                self.visit_expr(a);
            }
            for kw in &c.arguments.keywords {
                self.visit_expr(&kw.value);
            }
        }
    }

    fn is_frame_value_expr(&self, expr: &Expr) -> bool {
        if self.is_frame_call(expr) {
            return true;
        }
        match expr {
            Expr::Name(n) => self.frame_vars.contains(n.id.as_str()),
            Expr::Attribute(a) => a.attr.as_str() == "f_back" && self.is_frame_value_expr(&a.value),
            Expr::Subscript(s) => self.is_frame_value_expr(&s.value),
            Expr::Named(ne) => self.is_frame_value_expr(&ne.value),
            Expr::If(ie) => {
                self.is_frame_value_expr(&ie.body) || self.is_frame_value_expr(&ie.orelse)
            }
            Expr::Tuple(t) => t.elts.iter().any(|e| self.is_frame_value_expr(e)),
            Expr::List(l) => l.elts.iter().any(|e| self.is_frame_value_expr(e)),
            Expr::Set(s) => s.elts.iter().any(|e| self.is_frame_value_expr(e)),
            Expr::Dict(d) => d.items.iter().any(|it| {
                it.key.as_ref().is_some_and(|k| self.is_frame_value_expr(k))
                    || self.is_frame_value_expr(&it.value)
            }),
            _ => false,
        }
    }

    fn visit_non_escaping_frame_expr(&mut self, expr: &Expr) {
        if self.is_frame_call(expr) {
            self.visit_call_args_only(expr);
        } else if let Expr::Attribute(a) = expr
            && a.attr.as_str() == "f_back"
        {
            self.visit_non_escaping_frame_expr(&a.value);
        }
    }

    fn bind_frame_target(&mut self, target: &Expr, val: &Expr) {
        match (target, val) {
            (Expr::Tuple(tt), Expr::Tuple(vt)) if tt.elts.len() == vt.elts.len() => {
                for (te, ve) in tt.elts.iter().zip(&vt.elts) {
                    self.bind_frame_target(te, ve);
                }
                return;
            }
            (Expr::List(tl), Expr::List(vl)) if tl.elts.len() == vl.elts.len() => {
                for (te, ve) in tl.elts.iter().zip(&vl.elts) {
                    self.bind_frame_target(te, ve);
                }
                return;
            }
            _ => {}
        }
        if self.is_frame_value_expr(val) {
            match target {
                Expr::Name(n) => {
                    self.frame_vars.insert(n.id.to_string());
                }
                Expr::Tuple(t) => {
                    for e in &t.elts {
                        if let Expr::Name(n) = e {
                            self.frame_vars.insert(n.id.to_string());
                        } else {
                            self.record(introspect_bits::LINE_NUMBERS);
                        }
                    }
                }
                Expr::List(l) => {
                    for e in &l.elts {
                        if let Expr::Name(n) = e {
                            self.frame_vars.insert(n.id.to_string());
                        } else {
                            self.record(introspect_bits::LINE_NUMBERS);
                        }
                    }
                }
                _ => {
                    self.record(introspect_bits::LINE_NUMBERS);
                }
            }
        } else if let Expr::Name(n) = target {
            self.frame_vars.remove(n.id.as_str());
        }
    }

    fn try_visit_safe_frame_bool(&mut self, expr: &Expr) -> bool {
        match expr {
            Expr::Compare(cmp)
                if cmp.ops.len() == 1
                    && matches!(cmp.ops[0], CmpOp::Is | CmpOp::IsNot)
                    && cmp.operands.len() == 2
                    && ((self.is_frame_value_expr(&cmp.operands[0])
                        && matches!(&cmp.operands[1], Expr::NoneLiteral(_)))
                        || (self.is_frame_value_expr(&cmp.operands[1])
                            && matches!(&cmp.operands[0], Expr::NoneLiteral(_)))) =>
            {
                let fc = if self.is_frame_value_expr(&cmp.operands[0]) {
                    &cmp.operands[0]
                } else {
                    &cmp.operands[1]
                };
                self.visit_non_escaping_frame_expr(fc);
                true
            }
            Expr::Call(c)
                if matches!(&*c.func, Expr::Name(n) if n.id.as_str() == "bool")
                    && c.arguments.args.len() == 1
                    && c.arguments.keywords.is_empty()
                    && self.is_frame_value_expr(&c.arguments.args[0]) =>
            {
                self.visit_non_escaping_frame_expr(&c.arguments.args[0]);
                true
            }
            _ => false,
        }
    }

    fn visit_bool_test(&mut self, expr: &Expr) {
        if self.is_frame_value_expr(expr) {
            self.visit_non_escaping_frame_expr(expr);
        } else if let Expr::UnaryOp(u) = expr
            && matches!(u.op, UnaryOp::Not)
        {
            self.visit_bool_test(&u.operand);
        } else if !self.try_visit_safe_frame_bool(expr) {
            self.visit_expr(expr);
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
                    self.visit_bool_test(&i.test);
                    self.visit_class_body(class_qn, &i.body);
                    for cl in &i.elif_else_clauses {
                        if let Some(ref t) = cl.test {
                            self.visit_bool_test(t);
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
                    self.visit_bool_test(&w.test);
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
        let prev_aliases = self.aliases.clone();
        let prev_frame_vars = self.frame_vars.clone();
        self.visit_with_qn(Some(target_qn), &f.body);
        self.aliases = prev_aliases;
        self.frame_vars = prev_frame_vars;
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
                    let bound = a
                        .asname
                        .as_deref()
                        .unwrap_or_else(|| a.name.split('.').next().unwrap_or(a.name.as_str()));
                    let full = if a.asname.is_some() {
                        a.name.to_string()
                    } else {
                        bound.to_string()
                    };
                    self.aliases.insert(bound.to_string(), full);
                }
            }
            Stmt::ImportFrom(im) if im.level == 0 => {
                let m = im.module.as_deref().unwrap_or("");
                for a in &im.names {
                    if a.name.as_str() == "*" {
                        let bits = if m == "dis" || m.starts_with("dis.") {
                            introspect_bits::CODE_POSITIONS
                        } else if m == "inspect" || m.starts_with("inspect.") {
                            introspect_bits::RAW_SOURCE
                                | introspect_bits::LINE_NUMBERS
                                | introspect_bits::DOC_OR_ATTR_META
                        } else if m == "traceback" || m.starts_with("traceback.") {
                            introspect_bits::LINE_NUMBERS
                        } else {
                            introspect_bits_for_dotted(m)
                        };
                        self.record(bits);
                        continue;
                    }
                    let full = if m.is_empty() {
                        a.name.to_string()
                    } else {
                        format!("{m}.{}", a.name)
                    };
                    let bound = a.asname.as_deref().unwrap_or(a.name.as_str());
                    self.aliases.insert(bound.to_string(), full);
                }
            }
            Stmt::ImportFrom(_) => {}
            Stmt::If(i) => {
                self.visit_bool_test(&i.test);
                for s in &i.body {
                    self.visit_stmt(s);
                }
                for cl in &i.elif_else_clauses {
                    if let Some(ref t) = cl.test {
                        self.visit_bool_test(t);
                    }
                    for s in &cl.body {
                        self.visit_stmt(s);
                    }
                }
            }
            Stmt::While(w) => {
                self.visit_bool_test(&w.test);
                for s in &w.body {
                    self.visit_stmt(s);
                }
                for s in &w.orelse {
                    self.visit_stmt(s);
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
            Stmt::Assign(a) => {
                self.visit_expr(&a.value);
                for t in &a.targets {
                    self.bind_frame_target(t, &a.value);
                    self.visit_expr(t);
                }
            }
            Stmt::AnnAssign(aa) => {
                self.visit_expr(&aa.annotation);
                if let Some(ref val) = aa.value {
                    self.visit_expr(val);
                    self.bind_frame_target(&aa.target, val);
                }
                self.visit_expr(&aa.target);
            }
            Stmt::Return(r) => {
                if r.value
                    .as_deref()
                    .is_some_and(|v| self.is_frame_value_expr(v))
                {
                    self.record(introspect_bits::LINE_NUMBERS);
                }
                visitor::walk_stmt(self, stmt);
            }
            _ => visitor::walk_stmt(self, stmt),
        }
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        let start = expr.range().start().to_u32();
        if self.sem.in_type_checking(start) {
            return;
        }
        if self.try_visit_safe_frame_bool(expr) {
            return;
        }
        match expr {
            Expr::If(ie) => {
                self.visit_bool_test(&ie.test);
                self.visit_expr(&ie.body);
                self.visit_expr(&ie.orelse);
            }
            Expr::UnaryOp(u) if matches!(u.op, UnaryOp::Not) => {
                self.visit_bool_test(&u.operand);
            }
            Expr::Name(n) => {
                let id = n.id.as_str();
                let own = if matches!(id, "__doc__" | "__annotations__") {
                    introspect_bits_for_attr(id)
                } else {
                    0
                };
                let bits = own
                    | self
                        .aliases
                        .get(id)
                        .map(|d| introspect_bits_for_dotted(d))
                        .unwrap_or(0);
                self.record(bits);
            }
            Expr::Attribute(a) => {
                let attr = a.attr.as_str();
                if matches!(
                    attr,
                    "co_name"
                        | "co_qualname"
                        | "co_filename"
                        | "co_argcount"
                        | "co_posonlyargcount"
                        | "co_kwonlyargcount"
                        | "co_nlocals"
                ) && let Expr::Attribute(inner) = &*a.value
                    && inner.attr.as_str() == "f_code"
                {
                    self.visit_expr(&inner.value);
                    return;
                }
                if attr == "f_code" {
                    self.record(introspect_bits::CODE_POSITIONS);
                } else {
                    self.record(introspect_bits_for_attr(attr));
                }
                if let Some(dotted) = self.resolve_dotted(expr) {
                    self.record(introspect_bits_for_dotted(&dotted));
                }
                visitor::walk_expr(self, expr);
            }
            Expr::StringLiteral(sl) => {
                let s = sl.value.to_str();
                if s.contains("%(lineno)") || s.contains("{lineno") {
                    self.record(introspect_bits::LINE_NUMBERS);
                }
            }
            Expr::Named(ne) => {
                self.visit_expr(&ne.value);
                self.bind_frame_target(&ne.target, &ne.value);
                self.visit_expr(&ne.target);
            }
            Expr::Yield(y) => {
                if y.value
                    .as_deref()
                    .is_some_and(|v| self.is_frame_value_expr(v))
                {
                    self.record(introspect_bits::LINE_NUMBERS);
                }
                visitor::walk_expr(self, expr);
            }
            Expr::YieldFrom(yf) => {
                if self.is_frame_value_expr(&yf.value) {
                    self.record(introspect_bits::LINE_NUMBERS);
                }
                visitor::walk_expr(self, expr);
            }
            Expr::BinOp(b) => {
                if matches!(b.op, heki_ast::raw_ast::Operator::Mod)
                    && self.is_frame_value_expr(&b.right)
                {
                    self.record(introspect_bits::LINE_NUMBERS);
                }
                visitor::walk_expr(self, expr);
            }
            Expr::FString(fs) => {
                for elem in fs.value.elements() {
                    if let heki_ast::raw_ast::InterpolatedStringElement::Interpolation(interp) =
                        elem
                        && self.is_frame_value_expr(&interp.expression)
                    {
                        self.record(introspect_bits::LINE_NUMBERS);
                    }
                }
                visitor::walk_expr(self, expr);
            }
            Expr::Call(call) => {
                let dotted = self.resolve_dotted(&call.func);
                if let Some(ref d) = dotted {
                    self.record(introspect_bits_for_dotted(d));
                    if matches!(d.as_str(), "getattr" | "hasattr") {
                        if let Some(Expr::StringLiteral(sl)) = call.arguments.args.get(1) {
                            self.record(introspect_bits_for_attr(sl.value.to_str()));
                        } else {
                            self.record(introspect_bits::DOC_OR_ATTR_META);
                        }
                    }
                }
                let frame_arg_safe =
                    matches!(
                        dotted.as_deref(),
                        Some("bool" | "id" | "type" | "isinstance")
                    ) || (matches!(dotted.as_deref(), Some("getattr" | "hasattr"))
                        && matches!(call.arguments.args.get(1), Some(Expr::StringLiteral(_))));
                if !frame_arg_safe
                    && (call
                        .arguments
                        .args
                        .iter()
                        .any(|a| self.is_frame_value_expr(a))
                        || call
                            .arguments
                            .keywords
                            .iter()
                            .any(|kw| self.is_frame_value_expr(&kw.value)))
                {
                    self.record(introspect_bits::LINE_NUMBERS);
                }
                visitor::walk_expr(self, expr);
            }
            _ => visitor::walk_expr(self, expr),
        }
    }
}

pub fn collect_module_introspection(
    stmts: &[Stmt],
    sem: &SemanticModel,
) -> (u8, BTreeMap<String, u8>) {
    let mut scanner = IntrospectScanner::new(sem);
    for s in stmts {
        scanner.visit_stmt(s);
    }
    (scanner.top_bits, scanner.sym_bits)
}
