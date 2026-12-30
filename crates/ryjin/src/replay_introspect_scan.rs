//! AST introspection category scanner for `--replay-cache`.

use heki_ast::Ranged;
use heki_ast::raw_ast::visitor::{self, Visitor};
use heki_ast::raw_ast::{CmpOp, Expr, Stmt, UnaryOp};
use heki_semantic::SemanticModel;
use rustc_hash::FxHashMap;
use std::collections::BTreeMap;

pub mod introspect_bits {
    pub const RAW_SOURCE: u8 = 1 << 0;
    pub const DOC_OR_ATTR_META: u8 = 1 << 1;
    pub const CODE_INTERNALS: u8 = 1 << 2;
    pub const LINE_NUMBERS: u8 = 1 << 3;
    pub const CODE_POSITIONS: u8 = 1 << 4;
    pub const CAPTURE_CTX: u8 = 1 << 5;
    pub const ATTR_LINENO: u8 = 1 << 6;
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
        | "findlinestarts" | "get_instructions" | "starts_line" | "positions" | "Bytecode"
        | "disassemble" | "disco" | "gi_code" | "cr_code" | "ag_code" | "f_code" => {
            introspect_bits::CODE_POSITIONS
        }
        "co_firstlineno" | "f_lineno" | "tb_lineno" | "_getframe" | "currentframe"
        | "format_exc" | "print_exc" | "extract_tb" | "format_tb" | "extract_stack"
        | "format_stack" | "getframeinfo" | "getouterframes" | "getinnerframes"
        | "TracebackException" | "walk_tb" | "walk_stack" => introspect_bits::LINE_NUMBERS,
        "warns"
        | "recwarn"
        | "catch_warnings"
        | "WarningMessage"
        | "showwarning"
        | "Handler"
        | "StreamHandler"
        | "FileHandler"
        | "MemoryHandler"
        | "BufferingHandler"
        | "NullHandler"
        | "QueueHandler"
        | "LogRecord"
        | "Filter"
        | "addHandler"
        | "addFilter"
        | "makeLogRecord"
        | "setLogRecordFactory"
        | "dictConfig"
        | "fileConfig" => introspect_bits::CAPTURE_CTX,
        "lineno" => introspect_bits::ATTR_LINENO,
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
        bits |= ib::CODE_POSITIONS | ib::CODE_INTERNALS;
    }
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
        | "dis.code_info"
        | "dis.show_code"
        | "dis.Bytecode" => ib::CODE_POSITIONS,
        "inspect.signature" | "inspect.getdoc" | "inspect.cleandoc" => ib::DOC_OR_ATTR_META,
        "inspect.getsource" | "inspect.getsourcelines" | "inspect.findsource" => ib::RAW_SOURCE,
        "sys._getframe"
        | "inspect.currentframe"
        | "inspect.stack"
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
        "pytest.warns"
        | "warnings.catch_warnings"
        | "warnings.WarningMessage"
        | "warnings.showwarning"
        | "logging.Handler"
        | "logging.LogRecord"
        | "logging.Filter"
        | "logging.makeLogRecord"
        | "logging.setLogRecordFactory"
        | "logging.handlers"
        | "logging.config.dictConfig"
        | "logging.config.fileConfig" => ib::CAPTURE_CTX,
        _ => 0,
    }
}

struct IntrospectScanner<'m> {
    sem: &'m SemanticModel,
    aliases: FxHashMap<String, String>,
    top_bits: u8,
    sym_bits: BTreeMap<String, u8>,
    current_qn: Option<String>,
    fn_flags: u8, // bit0: caplog_param, bit1: caplog_line_attr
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
                if !matches!(full.as_str(), "sys._getframe" | "inspect.currentframe")
                    || imp.bound_name != imp.imported_name
                {
                    top_bits |= introspect_bits_for_dotted(&full);
                }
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

    fn try_visit_safe_frame_bool(&mut self, expr: &Expr) -> bool {
        match expr {
            Expr::Compare(cmp)
                if cmp.ops.len() == 1
                    && matches!(cmp.ops[0], CmpOp::Is | CmpOp::IsNot)
                    && cmp.operands.len() == 2
                    && ((self.is_frame_call(&cmp.operands[0])
                        && matches!(&cmp.operands[1], Expr::NoneLiteral(_)))
                        || (self.is_frame_call(&cmp.operands[1])
                            && matches!(&cmp.operands[0], Expr::NoneLiteral(_)))) =>
            {
                let fc = if self.is_frame_call(&cmp.operands[0]) {
                    &cmp.operands[0]
                } else {
                    &cmp.operands[1]
                };
                self.visit_call_args_only(fc);
                true
            }
            Expr::Call(c)
                if matches!(&*c.func, Expr::Name(n) if n.id.as_str() == "bool")
                    && c.arguments.args.len() == 1
                    && c.arguments.keywords.is_empty()
                    && self.is_frame_call(&c.arguments.args[0]) =>
            {
                self.visit_call_args_only(&c.arguments.args[0]);
                true
            }
            _ => false,
        }
    }

    fn visit_bool_test(&mut self, expr: &Expr) {
        if self.is_frame_call(expr) {
            self.visit_call_args_only(expr);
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
        let prev_flags = self.fn_flags;
        let has_caplog = ps
            .posonlyargs
            .iter()
            .chain(&ps.args)
            .chain(&ps.kwonlyargs)
            .any(|p| p.parameter.name.as_str() == "caplog");
        self.fn_flags = u8::from(has_caplog);
        self.visit_with_qn(Some(target_qn), &f.body);
        if has_caplog {
            self.record(introspect_bits::CAPTURE_CTX);
        }
        if (self.fn_flags & 0b0011) == 0b0011 {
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
                    if matches!(full.as_str(), "sys._getframe" | "inspect.currentframe")
                        && a.asname.is_none()
                    {
                        continue;
                    }
                    self.record(introspect_bits_for_dotted(&full));
                }
            }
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
                if id == "lineno" {
                    // Bare local variable or parameter named `lineno` is not an attribute read.
                } else {
                    let bits = introspect_bits_for_attr(id)
                        | self
                            .aliases
                            .get(id)
                            .map(|d| introspect_bits_for_dotted(d))
                            .unwrap_or(0);
                    self.record(bits);
                }
            }
            Expr::Attribute(a) => {
                let attr = a.attr.as_str();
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
            Expr::StringLiteral(sl) => {
                let s = sl.value.to_str();
                if s.contains("%(lineno)") || s.contains("{lineno") {
                    self.record(introspect_bits::LINE_NUMBERS);
                }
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
