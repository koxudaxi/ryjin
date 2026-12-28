//! Transitive static 3-lane I/O and hermeticity classification built on
//! `heki_ast` and `heki_semantic`.

use crate::semantic_hazards::{extract_fixture_def_meta, resolve_target_runtime_profile};
use heki_ast::raw_ast::{Expr, Number, Stmt, StmtFunctionDef, UnaryOp, visitor};
use heki_ast::{LineIndex, ParsedModule, Ranged, parse_module, read_source};
use heki_env::RuntimeProfile;
use heki_env::project_layout::{detect_project_source_roots, module_of_path, resolve_module_paths};
use heki_env::pytest_settings::Disk;
use heki_semantic::{
    GuardKind, ModuleIdentity, SemanticModel, analyze_module_as, resolve_relative_module,
};
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::VecDeque;
use std::path::Path;

const F_IO: u8 = 1;
const F_MOCK: u8 = 2;
const F_NH: u8 = 4;

const REAL_IO_MODS: &str = "httpx aiohttp urllib3 requests socket ssl playwright selenium \
    websockets grpc asyncpg psycopg psycopg2 aiomysql aiosqlite redis motor boto3 aioboto3";
const REAL_IO_CALLS: &str = "open_connection open_unix_connection start_server start_unix_server \
    urlopen socketpair create_subprocess_exec create_subprocess_shell";
const SUBPROC_CALLS: &str =
    "subprocess.run subprocess.Popen subprocess.call subprocess.check_call subprocess.check_output";
const MOCK_NAMES: &str = "ASGITransport WSGITransport MockTransport respx pytest_httpx httpx_mock responses aioresponses";
const MUT_METHODS: &str = "update pop setdefault clear popitem __setitem__ __delitem__ __ior__ \
    append insert extend remove reverse sort";

#[path = "io_lanes_blocking.rs"]
mod blocking;

fn has_word(list: &str, name: &str) -> bool {
    !name.is_empty() && list.split(' ').any(|w| w == name)
}

fn sym_of(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::Name(n) => Some(n.id.as_str()),
        Expr::Attribute(a) => Some(a.attr.as_str()),
        _ => None,
    }
}

fn bit(cond: bool, flag: u8) -> u8 {
    if cond { flag } else { 0 }
}

fn sym_flags(sym: &str) -> u8 {
    bit(has_word(MOCK_NAMES, sym), F_MOCK)
        | bit(
            has_word(
                "time_machine _time_machine tracemalloc faulthandler inline_snapshot patch stopall mocker open_signal_receiver to_interpreter to_process _interpreters interpreters",
                sym,
            ),
            F_NH,
        )
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IoLaneSummary {
    pub classified_test_count: usize,
    pub async_io_test_count: usize,
    pub sync_io_test_count: usize,
    pub non_hermetic_async_io_test_count: usize,
    pub hermetic_async_files: Vec<String>,
    pub blocking_io_files: Vec<String>,
    pub blocking_io_nodes: Vec<String>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ExistingFileFlags {
    pub proc_global_hazard: bool,
    pub stateful_order_locked: bool,
    pub uses_inline_snapshot: bool,
}

type AliasMap = FxHashMap<String, String>;
type SpanImport = (u32, u8, Vec<String>);
type Spans = Vec<(u32, u32)>;
type Ctx<'a> = (
    &'a SemanticModel,
    &'a [(u32, u32)],
    &'a [SpanImport],
    &'a LineIndex,
);
type FixEnv<'a> = (&'a FxHashMap<String, Vec<Fix>>, &'a [Fix]);
struct FileAst(
    ParsedModule,
    SemanticModel,
    Spans,
    Vec<SpanImport>,
    LineIndex,
);
#[derive(Clone)]
struct Fix(usize, String, bool, u8, Vec<String>, Vec<String>);
#[derive(Clone)]
struct TestItem(bool, u8, Vec<String>, Vec<String>, Vec<Fix>);
#[derive(Clone, Default)]
struct Slots(u8, Vec<String>, Vec<Fix>);

fn root_name(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::Name(n) => Some(n.id.as_str()),
        Expr::Attribute(a) => root_name(&a.value),
        Expr::Subscript(s) => root_name(&s.value),
        _ => None,
    }
}

fn collect_target_names(expr: &Expr, out: &mut FxHashSet<String>) {
    match expr {
        Expr::Name(n) => {
            out.insert(n.id.to_string());
        }
        Expr::Tuple(t) => t.elts.iter().for_each(|e| collect_target_names(e, out)),
        Expr::List(l) => l.elts.iter().for_each(|e| collect_target_names(e, out)),
        Expr::Starred(s) => collect_target_names(&s.value, out),
        _ => {}
    }
}

fn collect_stmt_locals(stmts: &[Stmt], out: &mut FxHashSet<String>) {
    for stmt in stmts {
        match stmt {
            Stmt::FunctionDef(_) => {}
            Stmt::ClassDef(c) => {
                out.insert(c.name.to_string());
            }
            Stmt::Assign(a) => a.targets.iter().for_each(|t| collect_target_names(t, out)),
            Stmt::AnnAssign(a) => collect_target_names(&a.target, out),
            Stmt::AugAssign(a) => collect_target_names(&a.target, out),
            Stmt::For(f) => {
                collect_target_names(&f.target, out);
                collect_stmt_locals(&f.body, out);
                collect_stmt_locals(&f.orelse, out);
            }
            Stmt::With(w) => {
                for item in &w.items {
                    if let Some(ref vars) = item.optional_vars {
                        collect_target_names(vars, out);
                    }
                }
                collect_stmt_locals(&w.body, out);
            }
            Stmt::If(i) => {
                collect_stmt_locals(&i.body, out);
                for clause in &i.elif_else_clauses {
                    collect_stmt_locals(&clause.body, out);
                }
            }
            Stmt::While(w) => {
                collect_stmt_locals(&w.body, out);
                collect_stmt_locals(&w.orelse, out);
            }
            Stmt::Try(t) => {
                collect_stmt_locals(&t.body, out);
                for h in &t.handlers {
                    let heki_ast::raw_ast::ExceptHandler::ExceptHandler(eh) = h;
                    if let Some(ref name) = eh.name {
                        out.insert(name.id.to_string());
                    }
                    collect_stmt_locals(&eh.body, out);
                }
                collect_stmt_locals(&t.orelse, out);
                collect_stmt_locals(&t.finalbody, out);
            }
            Stmt::Match(m) => {
                for case in &m.cases {
                    collect_stmt_locals(&case.body, out);
                }
            }
            _ => {}
        }
    }
}

fn collect_bound_locals(f: &StmtFunctionDef) -> FxHashSet<String> {
    let mut out = FxHashSet::default();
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
    collect_stmt_locals(&f.body, &mut out);
    out
}

struct ScopeScanner<'s>(
    &'s SemanticModel,
    &'s [(u32, u32)],
    AliasMap,
    Option<FxHashSet<String>>,
    u8,
);

impl<'s> ScopeScanner<'s> {
    fn canon(&self, expr: &Expr) -> Option<String> {
        match expr {
            Expr::Name(n) => Some(
                self.2
                    .get(n.id.as_str())
                    .map_or_else(|| n.id.to_string(), Clone::clone),
            ),
            Expr::Attribute(a) => Some(format!("{}.{}", self.canon(&a.value)?, a.attr.as_str())),
            _ => None,
        }
    }

    fn is_cont(&self, expr: &Expr) -> bool {
        self.canon(expr)
            .is_some_and(|c| has_word("os.environ sys.modules sys.path", &c))
    }

    fn is_nonlocal_target(&self, expr: &Expr) -> bool {
        self.is_cont(expr)
            || self
                .3
                .as_ref()
                .is_some_and(|locs| root_name(expr).is_none_or(|r| !locs.contains(r)))
    }

    fn scan_target(&mut self, expr: &Expr) {
        match expr {
            Expr::Subscript(s) => {
                self.4 |= bit(self.is_nonlocal_target(&s.value), F_NH);
                visitor::Visitor::visit_expr(self, &s.slice);
            }
            Expr::Attribute(a) => {
                self.4 |= bit(self.is_nonlocal_target(&a.value), F_NH);
                visitor::Visitor::visit_expr(self, &a.value);
            }
            Expr::Tuple(t) => t.elts.iter().for_each(|e| self.scan_target(e)),
            Expr::List(l) => l.elts.iter().for_each(|e| self.scan_target(e)),
            Expr::Starred(s) => self.scan_target(&s.value),
            _ => {}
        }
    }
}

impl<'a, 's> visitor::Visitor<'a> for ScopeScanner<'s> {
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        let off = stmt.range().start().to_u32();
        if self.0.in_main_guard(off) || self.1.iter().any(|&(s, e)| off >= s && off < e) {
            return;
        }
        match stmt {
            Stmt::Global(_) => self.4 |= F_NH,
            Stmt::Nonlocal(nl) => {
                let escapes = self
                    .3
                    .as_ref()
                    .is_none_or(|locs| nl.names.iter().any(|id| !locs.contains(id.as_str())));
                self.4 |= bit(escapes, F_NH);
            }
            Stmt::Import(im) => im.names.iter().for_each(|al| {
                let n = al.name.as_str();
                if matches!(n, "os" | "sys" | "signal" | "importlib" | "subprocess") {
                    self.2
                        .insert(al.asname.as_deref().unwrap_or(n).into(), n.into());
                }
            }),
            Stmt::ImportFrom(im) => {
                let m = im.module.as_deref().unwrap_or("");
                for al in &im.names {
                    if al.name.as_str() == "*" {
                        self.4 |= F_NH;
                    } else if im.level == 0
                        && matches!(m, "os" | "sys" | "signal" | "importlib" | "subprocess")
                    {
                        let b = al.asname.as_ref().unwrap_or(&al.name).as_str();
                        self.2.insert(b.into(), format!("{m}.{}", al.name.as_str()));
                    }
                }
            }
            Stmt::FunctionDef(f) => {
                let saved_al = self.2.clone();
                let mut next_locs = self.3.clone().unwrap_or_default();
                next_locs.extend(collect_bound_locals(f));
                let saved_locs = self.3.replace(next_locs);
                visitor::walk_stmt(self, stmt);
                self.2 = saved_al;
                self.3 = saved_locs;
            }
            Stmt::ClassDef(_) => {
                let saved_al = self.2.clone();
                let saved_locs = self.3.take();
                visitor::walk_stmt(self, stmt);
                self.2 = saved_al;
                self.3 = saved_locs;
            }
            Stmt::Assign(a) => {
                a.targets.iter().for_each(|t| self.scan_target(t));
                visitor::Visitor::visit_expr(self, &a.value);
            }
            Stmt::AugAssign(a) => {
                self.4 |= bit(self.is_cont(&a.target), F_NH);
                self.scan_target(&a.target);
                visitor::Visitor::visit_expr(self, &a.value);
            }
            Stmt::AnnAssign(a) if a.value.is_some() => {
                self.scan_target(&a.target);
                visitor::Visitor::visit_expr(self, a.value.as_ref().unwrap());
            }
            Stmt::Delete(d) => d.targets.iter().for_each(|t| self.scan_target(t)),
            _ => visitor::walk_stmt(self, stmt),
        }
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        if let Expr::Call(call) = expr {
            let canon = self.canon(&call.func);
            let nh = canon.as_deref().is_some_and(|c| {
                has_word(
                    "__import__ importlib.import_module os.chdir os.umask os.putenv os.unsetenv os.kill os.killpg signal.signal signal.raise_signal signal.alarm signal.setitimer signal.pthread_kill setattr delattr",
                    c,
                )
            }) || sym_of(&call.func).is_some_and(|n| {
                has_word(
                    "set_debug set_exception_handler set_task_factory set_event_loop set_event_loop_policy open_signal_receiver raise_signal",
                    n,
                )
            }) || matches!(&*call.func, Expr::Attribute(a) if has_word(MUT_METHODS, a.attr.as_str()) && self.is_nonlocal_target(&a.value));
            let io = sym_of(&call.func).is_some_and(|n| {
                has_word(REAL_IO_CALLS, n)
                    || (n == "sleep"
                        && !call.arguments.args.first().map_or_else(
                            || matches!(call.arguments.keywords.as_slice(), [kw] if kw.arg.as_deref() == Some("delay") && is_zero_lit(&kw.value)),
                            is_zero_lit,
                        ))
            }) || (canon
                .as_deref()
                .is_some_and(|c| has_word(SUBPROC_CALLS, c))
                && is_external_subprocess_call(call));
            self.4 |= bit(nh, F_NH) | bit(io, F_IO);
        } else if let Some(sym) = sym_of(expr) {
            self.4 |= sym_flags(sym);
        }
        visitor::walk_expr(self, expr);
    }
}

fn is_python_exe(cmd: &str) -> bool {
    let base = cmd
        .trim()
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let stem = base.strip_suffix(".exe").unwrap_or(&base);
    stem.is_empty() || stem.starts_with("python") || stem.starts_with("pypy")
}

fn is_external_subprocess_call(call: &heki_ast::raw_ast::ExprCall) -> bool {
    if call.arguments.keywords.iter().any(|kw| {
        kw.arg.as_deref() == Some("shell")
            && matches!(&kw.value, Expr::BooleanLiteral(b) if b.value)
    }) {
        return true;
    }
    let cmd_arg = call.arguments.args.first().or_else(|| {
        call.arguments
            .keywords
            .iter()
            .find(|kw| kw.arg.as_deref() == Some("args"))
            .map(|kw| &kw.value)
    });
    let literal = match cmd_arg {
        Some(Expr::StringLiteral(s)) => Some(s.value.to_str()),
        Some(Expr::List(l)) => match l.elts.first() {
            Some(Expr::StringLiteral(s)) => Some(s.value.to_str()),
            _ => None,
        },
        Some(Expr::Tuple(t)) => match t.elts.first() {
            Some(Expr::StringLiteral(s)) => Some(s.value.to_str()),
            _ => None,
        },
        _ => None,
    };
    literal.is_some_and(|cmd| !is_python_exe(cmd))
}

fn is_zero_lit(expr: &Expr) -> bool {
    match expr {
        Expr::NumberLiteral(n) => {
            matches!(&n.value, Number::Int(i) if i.as_usize() == Some(0))
                || matches!(&n.value, Number::Float(f) if *f == 0.0)
        }
        Expr::UnaryOp(u) if matches!(u.op, UnaryOp::UAdd | UnaryOp::USub) => {
            is_zero_lit(&u.operand)
        }
        _ => false,
    }
}

fn classify_import(level: u32, is_from: bool, module: Option<&str>, name: &str) -> u8 {
    let mut f = sym_flags(name) | bit(name == "*", F_NH);
    if level > 0 {
        return f;
    }
    let full = module.unwrap_or(if is_from { "" } else { name });
    let top = full.split('.').next().unwrap_or("");
    f |= sym_flags(top)
        | bit(
            has_word(MOCK_NAMES, full.rsplit('.').next().unwrap_or("")),
            F_MOCK,
        );
    let is_nh = full == "concurrent.interpreters"
        || full.starts_with("concurrent.interpreters.")
        || full == "_interpreters"
        || full == "anyio.to_interpreter"
        || full == "anyio.to_process"
        || (is_from && full == "concurrent" && name == "interpreters")
        || (is_from
            && full == "anyio"
            && matches!(
                name,
                "to_interpreter" | "to_process" | "open_signal_receiver"
            ));
    let is_io = has_word(REAL_IO_MODS, top)
        || full == "urllib.request"
        || full.starts_with("urllib.request.")
        || (!is_from && full == "urllib.urlopen")
        || (is_from && full == "urllib" && matches!(name, "request" | "urlopen"));
    f | bit(is_io, F_IO) | bit(is_nh, F_NH)
}

fn resolve_repo_targets(
    root: &Path,
    source_roots: &[String],
    (imp_rel, imp_mod, is_pkg): (&str, &str, bool),
    (level, is_from, module, name): (u32, bool, Option<&str>, &str),
) -> Vec<String> {
    let base = if level > 0 {
        resolve_relative_module(imp_mod, is_pkg, level, module, false)
    } else {
        module.map(ToOwned::to_owned)
    };
    let mut cands = Vec::new();
    if is_from && let Some(b) = base {
        if !b.is_empty() {
            cands.push(b.clone());
        }
        if !name.is_empty() && name != "*" {
            cands.push(if b.is_empty() {
                name.into()
            } else {
                format!("{b}.{name}")
            });
        }
    } else if !is_from && let Some(full) = base.or_else(|| (!name.is_empty()).then(|| name.into()))
    {
        cands.push(full);
    }
    let importer_opt = (level == 0).then_some(imp_rel);
    let mut out = Vec::new();
    for c in cands {
        for p in resolve_module_paths(root, &c, source_roots, importer_opt, true, &Disk) {
            if p != imp_rel && !out.contains(&p) {
                out.push(p);
            }
        }
    }
    out
}

fn collect_uf(expr: &Expr, out: &mut Vec<String>) {
    match expr {
        Expr::Call(c) if sym_of(&c.func) == Some("usefixtures") => {
            for a in &c.arguments.args {
                if let Expr::StringLiteral(s) = a {
                    out.push(s.value.to_str().into());
                }
            }
        }
        Expr::List(l) => l.elts.iter().for_each(|e| collect_uf(e, out)),
        Expr::Tuple(t) => t.elts.iter().for_each(|e| collect_uf(e, out)),
        _ => {}
    }
}

fn fn_parts(
    ctx: Ctx<'_>,
    f: &StmtFunctionDef,
    cls: bool,
    al: &AliasMap,
) -> (u8, Vec<String>, Vec<String>) {
    let mut sc = ScopeScanner(ctx.0, ctx.1, al.clone(), Some(collect_bound_locals(f)), 0);
    f.body
        .iter()
        .for_each(|s| visitor::Visitor::visit_stmt(&mut sc, s));
    let (s, e) = (f.range().start().to_u32(), f.range().end().to_u32());
    let (mut repos, mut deps) = (Vec::new(), Vec::new());
    for (off, fl, tgts) in ctx.2 {
        if *off >= s && *off < e {
            sc.4 |= *fl;
            repos.extend(tgts.iter().cloned());
        }
    }
    let ps = &f.parameters;
    for p in ps.posonlyargs.iter().chain(&ps.args).chain(&ps.kwonlyargs) {
        let n = p.parameter.name.as_str();
        if !(cls && matches!(n, "self" | "cls")) {
            deps.push(n.into());
        }
    }
    f.decorator_list
        .iter()
        .for_each(|d| collect_uf(&d.expression, &mut deps));
    (sc.4, repos, deps)
}

fn is_test_tree_module(rel: &str, test_dirs: &FxHashSet<String>) -> bool {
    rel == "conftest.py"
        || rel.ends_with("/conftest.py")
        || rel.starts_with("tests/")
        || rel.starts_with("test/")
        || rel.contains("/tests/")
        || rel.contains("/test/")
        || test_dirs
            .iter()
            .any(|d| rel.starts_with(d) && rel.as_bytes().get(d.len()) == Some(&b'/'))
}

struct Analyzer<'a> {
    root: &'a Path,
    source_roots: Vec<String>,
    runtime_profile: RuntimeProfile,
    next_id: usize,
    test_dirs: FxHashSet<String>,
    helpers: FxHashMap<String, (u8, Vec<String>)>,
    conftests: FxHashMap<String, Slots>,
}

impl<'a> Analyzer<'a> {
    fn parse_file(&self, rel: &str) -> Option<FileAst> {
        let src = read_source(&self.root.join(rel)).ok()?;
        let parsed = parse_module(&src).ok()?;
        let line_idx = LineIndex::from_source(&src);
        let (mod_name, is_pkg) = module_of_path(rel, &self.source_roots).unwrap_or_else(|| {
            let stem = rel.strip_prefix("src/").unwrap_or(rel);
            let stem = stem.strip_suffix(".py").unwrap_or(stem);
            let pkg = stem == "__init__" || stem.ends_with("/__init__");
            let base = if pkg {
                stem.strip_suffix("/__init__").unwrap_or("")
            } else {
                stem
            };
            (base.replace('/', "."), pkg)
        });
        let id = ModuleIdentity {
            name: &mod_name,
            is_package: is_pkg,
            root_is_package: false,
        };
        let sem = analyze_module_as(&parsed, &src, self.runtime_profile, Some(id));
        let tc = sem
            .guards
            .iter()
            .filter(|g| g.kind == GuardKind::TypeChecking)
            .map(|g| (g.span.start, g.span.end))
            .collect();
        let mut imps = Vec::new();
        for i in &sem.imports {
            if !i.in_type_checking && !sem.in_main_guard(i.span.start) {
                let (lv, fr, md, nm) = (
                    i.level,
                    i.is_from,
                    i.module.as_deref(),
                    i.imported_name.as_str(),
                );
                let fl = classify_import(lv, fr, md, nm);
                let tgts = resolve_repo_targets(
                    self.root,
                    &self.source_roots,
                    (rel, &mod_name, is_pkg),
                    (lv, fr, md, nm),
                );
                imps.push((i.span.start, fl, tgts));
            }
        }
        Some(FileAst(parsed, sem, tc, imps, line_idx))
    }

    fn resolve_helpers(&mut self, initial: &[String]) -> u8 {
        let (mut flags, mut seen, mut q) = (0u8, FxHashSet::default(), VecDeque::new());
        for r in initial {
            if seen.insert(r.clone()) {
                q.push_back(r.clone());
            }
        }
        while let Some(rel) = q.pop_front() {
            let (fl, nexts) = self.helpers.get(&rel).cloned().unwrap_or_else(|| {
                let mut res = (0u8, Vec::new());
                if let Some(FileAst(p, sem, tc, imps, _)) = self.parse_file(&rel) {
                    let mut sc = ScopeScanner(&sem, &tc, AliasMap::default(), None, 0);
                    p.suite()
                        .iter()
                        .for_each(|s| visitor::Visitor::visit_stmt(&mut sc, s));
                    res.0 = sc.4 | bit(sem.scopes.iter().any(|s| !s.global_decls.is_empty()), F_NH);
                    for (_, ifl, tgts) in imps {
                        res.0 |= ifl;
                        res.1.extend(tgts);
                    }
                }
                self.helpers.insert(rel.clone(), res.clone());
                res
            });
            // Keep mock and non-hermetic flags transitive across all repo modules while
            // scoping F_IO propagation to test trees so library imports never mark CPU tests as I/O.
            flags |= if is_test_tree_module(&rel, &self.test_dirs) {
                fl
            } else {
                fl & !F_IO
            };
            q.extend(nexts.into_iter().filter(|n| seen.insert(n.clone())));
        }
        flags
    }

    fn walk_scope(
        &mut self,
        ctx: Ctx<'_>,
        stmts: &[Stmt],
        mode: u8,
        al: &AliasMap,
        uf0: &[String],
    ) -> (Slots, Spans, Vec<TestItem>) {
        let (is_cf, is_cls) = (mode == 1, mode == 2);
        let (mut uf, mut fn_spans, mut slots, mut tests) =
            (uf0.to_vec(), Vec::new(), Slots::default(), Vec::new());
        let mut sc = ScopeScanner(ctx.0, ctx.1, al.clone(), None, 0);
        for stmt in stmts {
            if !is_cf
                && let Stmt::Assign(a) = stmt
                && a.targets.iter().any(|t| sym_of(t) == Some("pytestmark"))
            {
                collect_uf(&a.value, &mut uf);
            }
            match stmt {
                Stmt::FunctionDef(f) => {
                    let meta = extract_fixture_def_meta(f, ctx.3).map(|m| (m.name, m.autouse));
                    if meta.is_some() || (!is_cf && f.name.as_str().starts_with("test_")) {
                        fn_spans.push((f.range().start().to_u32(), f.range().end().to_u32()));
                        let (flags, repos, deps) = fn_parts(ctx, f, is_cls, &sc.2);
                        if let Some((name, is_auto)) = meta {
                            self.next_id += 1;
                            slots.2.push(Fix(self.next_id, name, is_auto, flags, repos, deps));
                        } else {
                            tests.push(TestItem(f.is_async, flags, repos, deps, Vec::new()));
                        }
                    } else if is_cls {
                        let (fl, r, _) = fn_parts(ctx, f, true, &sc.2);
                        sc.4 |= fl;
                        slots.1.extend(r);
                    } else {
                        visitor::Visitor::visit_stmt(&mut sc, stmt);
                    }
                }
                Stmt::ClassDef(cls)
                    if !is_cf
                        && cls.name.as_str().starts_with("Test")
                        && !cls.body.iter().any(|s| matches!(s, Stmt::FunctionDef(f) if matches!(f.name.as_str(), "__init__" | "__new__"))) =>
                {
                    fn_spans.push((cls.range().start().to_u32(), cls.range().end().to_u32()));
                    let mut cuf = uf.clone();
                    cls.decorator_list.iter().for_each(|d| collect_uf(&d.expression, &mut cuf));
                    let (cs, _, mut ctests) = self.walk_scope(ctx, &cls.body, 2, &sc.2, &cuf);
                    for t in &mut ctests {
                        t.1 |= cs.0;
                        t.2.extend(cs.1.iter().cloned());
                        t.3.extend(cs.2.iter().filter(|f| f.2).map(|f| f.1.clone()));
                        t.4.splice(0..0, cs.2.iter().cloned());
                    }
                    tests.extend(ctests);
                }
                _ => visitor::Visitor::visit_stmt(&mut sc, stmt),
            }
        }
        tests
            .iter_mut()
            .for_each(|t| t.3.extend(uf.iter().cloned()));
        slots.0 = sc.4;
        (slots, fn_spans, tests)
    }

    fn parse_slots(&mut self, rel: &str, is_cf: bool) -> (Slots, Vec<TestItem>) {
        if is_cf && let Some(c) = self.conftests.get(rel) {
            return (c.clone(), Vec::new());
        }
        let Some(FileAst(parsed, sem, tc, imps, line_idx)) = self.parse_file(rel) else {
            return (Slots::default(), Vec::new());
        };
        let al = AliasMap::default();
        let (mut slots, fn_spans, tests) = self.walk_scope(
            (&sem, &tc, &imps, &line_idx),
            parsed.suite(),
            u8::from(is_cf),
            &al,
            &[],
        );
        for (off, fl, tgts) in &imps {
            if !fn_spans.iter().any(|&(s, e)| *off >= s && *off < e) {
                slots.0 |= *fl;
                slots.1.extend(tgts.iter().cloned());
            }
        }
        if is_cf {
            self.conftests.insert(rel.into(), slots.clone());
        }
        (slots, tests)
    }

    fn resolve_deps(
        &mut self,
        (stacks, cfix): FixEnv<'_>,
        deps: &[String],
        vis: &mut FxHashSet<usize>,
        memo: &mut FxHashMap<usize, u8>,
    ) -> (u8, bool) {
        let mut flags = 0u8;
        let mut hit_cycle = false;
        for name in deps {
            flags |= bit(
                has_word(
                    "monkeypatch capsys capfd capsysbinary capfdbinary caplog recwarn pytester testdir httpserver mocker",
                    name,
                ),
                F_NH,
            ) | bit(has_word(MOCK_NAMES, name), F_MOCK);
            let mut has_cand = false;
            let mut picked = None;
            for f in cfix
                .iter()
                .rev()
                .filter(|f| f.1 == *name)
                .chain(stacks.get(name).into_iter().flat_map(|st| st.iter().rev()))
            {
                has_cand = true;
                if !vis.contains(&f.0) {
                    picked = Some(f);
                    break;
                }
            }
            if has_cand && picked.is_none() {
                hit_cycle = true;
                continue;
            }
            if let Some(fd) = picked {
                if let Some(&cached) = memo.get(&fd.0) {
                    flags |= cached;
                    continue;
                }
                if vis.insert(fd.0) {
                    let (sub_fl, sub_cyc) = self.resolve_deps((stacks, cfix), &fd.5, vis, memo);
                    let own = fd.3 | self.resolve_helpers(&fd.4) | sub_fl;
                    vis.remove(&fd.0);
                    if !sub_cyc {
                        memo.insert(fd.0, own);
                    }
                    flags |= own;
                    hit_cycle |= sub_cyc;
                }
            }
        }
        (flags, hit_cycle)
    }
}

pub fn classify_surviving_test_files(
    root: &Path,
    surviving_test_files: &[String],
    existing_flags: &FxHashMap<String, ExistingFileFlags>,
) -> IoLaneSummary {
    let mut summary = IoLaneSummary::default();
    let mut seen = FxHashSet::default();
    let mut vis = FxHashSet::default();
    let test_dirs: FxHashSet<String> = surviving_test_files
        .iter()
        .filter_map(|raw| {
            let fp = Path::new(raw.split("::").next().unwrap_or(raw));
            let rel = fp
                .strip_prefix(root)
                .unwrap_or(fp)
                .to_string_lossy()
                .replace('\\', "/");
            let rel = rel.trim_start_matches("./");
            let parent = Path::new(rel).parent()?;
            let s = parent.to_string_lossy().replace('\\', "/");
            (!s.is_empty() && s != ".").then_some(s)
        })
        .collect();
    let mut az = Analyzer {
        root,
        source_roots: detect_project_source_roots(root),
        runtime_profile: resolve_target_runtime_profile(root, None),
        next_id: 0,
        test_dirs,
        helpers: FxHashMap::default(),
        conftests: FxHashMap::default(),
    };
    for raw in surviving_test_files {
        let fp = Path::new(raw.split("::").next().unwrap_or(raw));
        let rel = fp
            .strip_prefix(root)
            .unwrap_or(fp)
            .to_string_lossy()
            .replace('\\', "/");
        let rel = rel.trim_start_matches("./").to_string();
        if rel.is_empty() || !seen.insert(rel.clone()) {
            continue;
        }
        let (test_mod, tests) = az.parse_slots(&rel, false);
        if tests.is_empty() {
            continue;
        }
        summary.classified_test_count += tests.len();
        let mut all_slots = Vec::new();
        for d in Path::new(&rel)
            .parent()
            .into_iter()
            .flat_map(Path::ancestors)
        {
            let cf = d.join("conftest.py");
            if root.join(&cf).is_file() {
                all_slots.push(
                    az.parse_slots(&cf.to_string_lossy().replace('\\', "/"), true)
                        .0,
                );
            }
        }
        all_slots.reverse();
        all_slots.push(test_mod);
        let (mut stacks, mut autouse, mut base) =
            (FxHashMap::<String, Vec<Fix>>::default(), Vec::new(), 0u8);
        for Slots(fl, repos, fixes) in all_slots {
            base |= fl | az.resolve_helpers(&repos);
            for f in fixes {
                if f.2 {
                    autouse.push(f.clone());
                }
                stacks.entry(f.1.clone()).or_default().push(f);
            }
        }
        let mut file_memo = FxHashMap::default();
        for af in &autouse {
            let (dep_fl, _) = az.resolve_deps((&stacks, &[]), &af.5, &mut vis, &mut file_memo);
            base |= af.3 | az.resolve_helpers(&af.4) | dep_fl;
        }
        let ex_nh = existing_flags.get(&rel).is_some_and(|e| {
            e.proc_global_hazard || e.stateful_order_locked || e.uses_inline_snapshot
        });
        let (mut file_flags, mut async_io, mut sync_io) = (base | bit(ex_nh, F_NH), 0, 0);
        for t in tests {
            let dep_fl = if t.4.is_empty() {
                az.resolve_deps((&stacks, &t.4), &t.3, &mut vis, &mut file_memo)
                    .0
            } else {
                let mut local_memo = FxHashMap::default();
                az.resolve_deps((&stacks, &t.4), &t.3, &mut vis, &mut local_memo)
                    .0
            };
            let fl = base | t.1 | az.resolve_helpers(&t.2) | dep_fl;
            file_flags |= fl;
            if (fl & F_IO) != 0 {
                async_io += usize::from(t.0);
                sync_io += usize::from(!t.0);
            }
        }
        if (file_flags & F_MOCK) == 0 {
            summary.async_io_test_count += async_io;
            summary.sync_io_test_count += sync_io;
            if (file_flags & F_NH) != 0 {
                summary.non_hermetic_async_io_test_count += async_io;
            } else if async_io > 0 {
                summary.hermetic_async_files.push(rel);
            }
        }
    }
    summary.hermetic_async_files.sort();
    summary
}

pub fn collect_blocking_io_targets_for_root(
    root: &Path,
    surviving_test_files: &[String],
    python_override: Option<&Path>,
) -> (Vec<String>, Vec<String>) {
    let profile = resolve_target_runtime_profile(root, python_override);
    blocking::collect_blocking_io_targets(root, surviving_test_files, profile)
}

const INPLACE_MOD_MUT_METHODS: &str = "append extend insert pop popitem remove clear update \
    setdefault add discard sort reverse __setitem__ __delitem__ __ior__ __iadd__";

fn collect_top_level_mod_vars(stmts: &[Stmt], out: &mut FxHashSet<String>) {
    for stmt in stmts {
        match stmt {
            Stmt::FunctionDef(_) => {}
            Stmt::ClassDef(c) => {
                out.insert(c.name.to_string());
            }
            Stmt::Import(im) => {
                for alias in &im.names {
                    let top = alias.name.split('.').next().unwrap_or("");
                    if !matches!(top, "sys" | "os") {
                        let bound = alias.asname.as_ref().map_or(top, |a| a.as_str());
                        if !bound.is_empty() {
                            out.insert(bound.to_string());
                        }
                    }
                }
            }
            Stmt::ImportFrom(im) => {
                let top_mod = im
                    .module
                    .as_deref()
                    .and_then(|m| m.split('.').next())
                    .unwrap_or("");
                if im.level > 0 || !matches!(top_mod, "sys" | "os") {
                    for alias in &im.names {
                        if alias.name.as_str() != "*" {
                            let bound = alias.asname.as_ref().unwrap_or(&alias.name).as_str();
                            out.insert(bound.to_string());
                        }
                    }
                }
            }
            Stmt::Assign(a) => a.targets.iter().for_each(|t| collect_target_names(t, out)),
            Stmt::AnnAssign(a) if a.value.is_some() => collect_target_names(&a.target, out),
            Stmt::If(i) => {
                collect_top_level_mod_vars(&i.body, out);
                for clause in &i.elif_else_clauses {
                    collect_top_level_mod_vars(&clause.body, out);
                }
            }
            Stmt::Try(t) => {
                collect_top_level_mod_vars(&t.body, out);
                for h in &t.handlers {
                    let heki_ast::raw_ast::ExceptHandler::ExceptHandler(eh) = h;
                    collect_top_level_mod_vars(&eh.body, out);
                }
                collect_top_level_mod_vars(&t.orelse, out);
                collect_top_level_mod_vars(&t.finalbody, out);
            }
            Stmt::With(w) => {
                for item in &w.items {
                    if let Some(ref vars) = item.optional_vars {
                        collect_target_names(vars, out);
                    }
                }
                collect_top_level_mod_vars(&w.body, out);
            }
            _ => {}
        }
    }
}

struct ModStateMutVisitor {
    mod_vars: FxHashSet<String>,
    locals: FxHashSet<String>,
    fn_imports: FxHashSet<String>,
    fn_depth: usize,
    mutated: bool,
}

impl ModStateMutVisitor {
    fn is_mutated_mod_target(&self, expr: &Expr) -> bool {
        match expr {
            Expr::Subscript(_) | Expr::Attribute(_) => {
                self.fn_depth > 0
                    && root_name(expr).is_some_and(|n| {
                        self.fn_imports.contains(n)
                            || (self.mod_vars.contains(n) && !self.locals.contains(n))
                    })
            }
            Expr::Tuple(t) => t.elts.iter().any(|e| self.is_mutated_mod_target(e)),
            Expr::List(l) => l.elts.iter().any(|e| self.is_mutated_mod_target(e)),
            Expr::Starred(s) => self.is_mutated_mod_target(&s.value),
            _ => false,
        }
    }
}

impl<'a> visitor::Visitor<'a> for ModStateMutVisitor {
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        if self.mutated {
            return;
        }
        match stmt {
            Stmt::FunctionDef(f) => {
                for dec in &f.decorator_list {
                    self.visit_expr(&dec.expression);
                    if self.mutated {
                        return;
                    }
                }
                let saved_locals = self.locals.clone();
                let saved_imports = self.fn_imports.clone();
                let saved_depth = self.fn_depth;
                self.locals.extend(collect_bound_locals(f));
                self.fn_depth += 1;
                for body_stmt in &f.body {
                    self.visit_stmt(body_stmt);
                    if self.mutated {
                        break;
                    }
                }
                self.locals = saved_locals;
                self.fn_imports = saved_imports;
                self.fn_depth = saved_depth;
            }
            Stmt::Import(im) if self.fn_depth > 0 => {
                for alias in &im.names {
                    let top = alias.name.split('.').next().unwrap_or("");
                    if !matches!(top, "sys" | "os") {
                        let bound = alias.asname.as_ref().map_or(top, |a| a.as_str());
                        if !bound.is_empty() {
                            self.fn_imports.insert(bound.to_string());
                        }
                    }
                }
            }
            Stmt::ImportFrom(im) if self.fn_depth > 0 => {
                let top_mod = im
                    .module
                    .as_deref()
                    .and_then(|m| m.split('.').next())
                    .unwrap_or("");
                if im.level > 0 || !matches!(top_mod, "sys" | "os") {
                    for alias in &im.names {
                        if alias.name.as_str() != "*" {
                            let bound = alias.asname.as_ref().unwrap_or(&alias.name).as_str();
                            self.fn_imports.insert(bound.to_string());
                        }
                    }
                }
            }
            Stmt::Assign(a) => {
                if a.targets.iter().any(|t| self.is_mutated_mod_target(t)) {
                    self.mutated = true;
                    return;
                }
                self.visit_expr(&a.value);
            }
            Stmt::AugAssign(a) => {
                if self.is_mutated_mod_target(&a.target) {
                    self.mutated = true;
                    return;
                }
                self.visit_expr(&a.value);
            }
            Stmt::AnnAssign(a) => {
                if let Some(ref val) = a.value {
                    if self.is_mutated_mod_target(&a.target) {
                        self.mutated = true;
                        return;
                    }
                    self.visit_expr(val);
                }
            }
            Stmt::Delete(d) => {
                if d.targets.iter().any(|t| self.is_mutated_mod_target(t)) {
                    self.mutated = true;
                }
            }
            _ => visitor::walk_stmt(self, stmt),
        }
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        if self.mutated {
            return;
        }
        if let Expr::Call(call) = expr {
            if let Expr::Attribute(attr) = &*call.func
                && has_word(INPLACE_MOD_MUT_METHODS, attr.attr.as_str())
                && self.fn_depth > 0
                && root_name(&attr.value).is_some_and(|n| {
                    self.fn_imports.contains(n)
                        || (self.mod_vars.contains(n) && !self.locals.contains(n))
                })
            {
                self.mutated = true;
                return;
            }
            if matches!(
                call.func.as_ref(),
                Expr::Name(n) if matches!(n.id.as_str(), "setattr" | "delattr")
            ) && self.fn_depth > 0
                && call.arguments.args.first().is_some_and(|arg| {
                    root_name(arg).is_some_and(|n| {
                        self.fn_imports.contains(n)
                            || (self.mod_vars.contains(n) && !self.locals.contains(n))
                    })
                })
            {
                self.mutated = true;
                return;
            }
        }
        visitor::walk_expr(self, expr);
    }
}

pub(crate) fn suite_mutates_module_vars(stmts: &[Stmt]) -> bool {
    let mut mod_vars = FxHashSet::default();
    collect_top_level_mod_vars(stmts, &mut mod_vars);
    mod_vars.remove("pytestmark");
    mod_vars.remove("__all__");
    let mut v = ModStateMutVisitor {
        mod_vars,
        locals: FxHashSet::default(),
        fn_imports: FxHashSet::default(),
        fn_depth: 0,
        mutated: false,
    };
    for stmt in stmts {
        visitor::Visitor::visit_stmt(&mut v, stmt);
        if v.mutated {
            return true;
        }
    }
    false
}
