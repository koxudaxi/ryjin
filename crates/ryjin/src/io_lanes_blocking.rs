//! Static classification of tests and modules performing real blocking network,
//! local-server, or database I/O (separate from `time.sleep` and CPU subprocesses,
//! and unaffected by unrelated `conftest.py` parameter names).

use super::{
    Disk, REAL_IO_MODS, collect_bound_locals, collect_uf, detect_project_source_roots, has_word,
    module_of_path, resolve_module_paths, resolve_relative_module, sym_of,
};
use crate::semantic_hazards::extract_fixture_def_meta;
use heki_ast::raw_ast::{Expr, Stmt, StmtFunctionDef, visitor};
use heki_ast::{LineIndex, Ranged, parse_module, read_source};
use heki_env::RuntimeProfile;
use heki_semantic::{GuardKind, SemanticModel, analyze_module_as};
use rustc_hash::{FxHashMap, FxHashSet};
use std::path::Path;
use std::sync::Arc;

const EXTRA_BLOCKING_MODS: &str = "socketserver ftplib smtplib";
const EXTRA_BLOCKING_CALLS: &str = "ThreadingHTTPServer HTTPServer BaseHTTPRequestHandler";
const NET_BLOCKING_CALLS: &str =
    "open_connection open_unix_connection start_server start_unix_server urlopen socketpair";
const MAX_IMPORT_DEPTH: u8 = 3;
const MOCK_CLIENT_MODS: &str = "respx pytest_httpx httpx_mock responses aioresponses";
const MOCK_CLIENT_SYMS: &str = "ASGITransport WSGITransport MockTransport";
const XDIST_ID_WORDS: &str = "PYTEST_XDIST_WORKER PYTEST_XDIST_WORKER_COUNT \
    PYTEST_XDIST_TESTRUNUID workerinput workercount workerid follower_ident \
    worker_id testrun_uid";

const B_BLOCKING: u8 = 1;
const B_MOCK: u8 = 2;
const B_XDIST_ID: u8 = 4;

fn classify_import_bits(level: u32, is_from: bool, module: Option<&str>, name: &str) -> u8 {
    if level > 0 {
        return 0;
    }
    let full = module.unwrap_or(if is_from { "" } else { name });
    let top = full.split('.').next().unwrap_or("");
    let mut bits = 0u8;
    let is_blocking = has_word(REAL_IO_MODS, top)
        || has_word(EXTRA_BLOCKING_MODS, top)
        || full == "http.server"
        || full.starts_with("http.server.")
        || (is_from && full == "http" && name == "server")
        || full == "urllib.request"
        || full.starts_with("urllib.request.")
        || (!is_from && full == "urllib.urlopen")
        || (is_from && full == "urllib" && matches!(name, "request" | "urlopen"))
        || has_word(EXTRA_BLOCKING_CALLS, name)
        || has_word(NET_BLOCKING_CALLS, name);
    if is_blocking {
        bits |= B_BLOCKING;
    }
    let is_mock = has_word(MOCK_CLIENT_MODS, top)
        || has_word(MOCK_CLIENT_SYMS, name)
        || (is_from && has_word(MOCK_CLIENT_SYMS, full.rsplit('.').next().unwrap_or("")));
    if is_mock {
        bits |= B_MOCK;
    }
    bits
}

fn is_blocking_binding_expr(dotted: &str, import_bits: &FxHashMap<String, u8>) -> u8 {
    if let Some(&b) = import_bits.get(dotted) {
        return b;
    }
    let top = dotted.split('.').next().unwrap_or(dotted);
    import_bits.get(top).copied().unwrap_or(0)
}

struct BlockingBodyScanner<'s> {
    sem: &'s SemanticModel,
    tc_spans: &'s [(u32, u32)],
    enclosing_cls: Option<&'s str>,
    in_fn: bool,
    aliases: FxHashMap<String, String>,
    import_bits: FxHashMap<String, u8>,
    locals: FxHashSet<String>,
    bits: u8,
    refs: FxHashSet<String>,
    dyn_imports: Vec<ImportBinding>,
    dyn_fixture_deps: Vec<String>,
}

struct ScanCtx<'s> {
    sem: &'s SemanticModel,
    tc_spans: &'s [(u32, u32)],
    line_idx: &'s LineIndex,
    base_aliases: &'s FxHashMap<String, String>,
    base_bits: &'s FxHashMap<String, u8>,
}

impl<'s> ScanCtx<'s> {
    fn scanner(
        &self,
        enclosing_cls: Option<&'s str>,
        in_fn: bool,
        locals: FxHashSet<String>,
        bits: u8,
    ) -> BlockingBodyScanner<'s> {
        BlockingBodyScanner {
            sem: self.sem,
            tc_spans: self.tc_spans,
            enclosing_cls,
            in_fn,
            aliases: self.base_aliases.clone(),
            import_bits: self.base_bits.clone(),
            locals,
            bits,
            refs: FxHashSet::default(),
            dyn_imports: Vec::new(),
            dyn_fixture_deps: Vec::new(),
        }
    }
}

impl<'s> BlockingBodyScanner<'s> {
    fn resolve_dotted(&self, expr: &Expr) -> Option<String> {
        match expr {
            Expr::Name(n) => {
                if self.locals.contains(n.id.as_str()) {
                    return None;
                }
                Some(
                    self.aliases
                        .get(n.id.as_str())
                        .cloned()
                        .unwrap_or_else(|| n.id.to_string()),
                )
            }
            Expr::Attribute(a) => Some(format!("{}.{}", self.resolve_dotted(&a.value)?, a.attr)),
            _ => None,
        }
    }

    fn record_import_stmt(&mut self, stmt: &Stmt) {
        match stmt {
            Stmt::Import(im) => {
                for al in &im.names {
                    let full = al.name.as_str();
                    let top = full.split('.').next().unwrap_or(full);
                    let bound = al.asname.as_deref().unwrap_or(top);
                    self.locals.remove(bound);
                    let target = if al.asname.is_some() { full } else { top };
                    self.aliases.insert(bound.to_string(), target.to_string());
                    if self.in_fn {
                        self.refs.insert(bound.to_string());
                        self.refs.insert(target.to_string());
                    }
                    let b = classify_import_bits(0, false, Some(full), full);
                    if b != 0 {
                        self.import_bits.insert(bound.to_string(), b);
                        self.import_bits.insert(target.to_string(), b);
                    }
                }
            }
            Stmt::ImportFrom(im) => {
                if im.level > 0 {
                    for al in &im.names {
                        let imported = al.name.as_str();
                        if imported != "*" {
                            let bound = al.asname.as_deref().unwrap_or(imported);
                            self.locals.remove(bound);
                            if self.in_fn {
                                self.refs.insert(bound.to_string());
                            }
                        }
                    }
                    return;
                }
                let mod_name = im.module.as_deref();
                for al in &im.names {
                    let imported = al.name.as_str();
                    if imported == "*" {
                        let b = classify_import_bits(0, true, mod_name, "");
                        if b != 0 {
                            self.bits |= b;
                        }
                        continue;
                    }
                    let bound = al.asname.as_deref().unwrap_or(imported);
                    self.locals.remove(bound);
                    let full = match mod_name {
                        Some(m) if !m.is_empty() => format!("{m}.{imported}"),
                        _ => imported.to_string(),
                    };
                    self.aliases.insert(bound.to_string(), full.clone());
                    if self.in_fn {
                        self.refs.insert(bound.to_string());
                        self.refs.insert(full.clone());
                    }
                    let b = classify_import_bits(0, true, mod_name, imported);
                    if b != 0 {
                        self.import_bits.insert(bound.to_string(), b);
                        self.import_bits.insert(full, b);
                    }
                }
            }
            _ => {}
        }
    }
}

impl<'a, 's> visitor::Visitor<'a> for BlockingBodyScanner<'s> {
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        let off = stmt.range().start().to_u32();
        if self.sem.in_main_guard(off) || self.tc_spans.iter().any(|&(s, e)| off >= s && off < e) {
            return;
        }
        match stmt {
            Stmt::Import(_) | Stmt::ImportFrom(_) => self.record_import_stmt(stmt),
            Stmt::FunctionDef(f) => {
                for dec in &f.decorator_list {
                    self.visit_expr(&dec.expression);
                }
                let saved_al = self.aliases.clone();
                let saved_bits = self.import_bits.clone();
                let saved_locals = self.locals.clone();
                let saved_in_fn = self.in_fn;
                self.in_fn = true;
                self.locals.extend(collect_bound_locals(f));
                for bs in &f.body {
                    self.visit_stmt(bs);
                }
                self.aliases = saved_al;
                self.import_bits = saved_bits;
                self.locals = saved_locals;
                self.in_fn = saved_in_fn;
            }
            Stmt::ClassDef(c) => {
                let saved_al = self.aliases.clone();
                let saved_bits = self.import_bits.clone();
                let saved_locals = self.locals.clone();
                for bs in &c.body {
                    self.visit_stmt(bs);
                }
                self.aliases = saved_al;
                self.import_bits = saved_bits;
                self.locals = saved_locals;
            }
            _ => visitor::walk_stmt(self, stmt),
        }
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        match expr {
            Expr::StringLiteral(s) => {
                if has_word(XDIST_ID_WORDS, s.value.to_str()) {
                    self.bits |= B_XDIST_ID;
                }
                return;
            }
            Expr::BytesLiteral(_) => return,
            Expr::Call(call) => {
                if let Expr::Attribute(a) = call.func.as_ref() {
                    if let Expr::Name(n) = a.value.as_ref()
                        && matches!(n.id.as_str(), "self" | "cls")
                        && let Some(cls_name) = self.enclosing_cls
                    {
                        self.refs.insert(format!("{cls_name}.{}", a.attr));
                    }
                    if a.attr.as_str() == "getfixturevalue" {
                        if call.arguments.args.len() == 1
                            && call.arguments.keywords.is_empty()
                            && let Some(Expr::StringLiteral(s)) = call.arguments.args.first()
                        {
                            let fx_name = s.value.to_str();
                            if matches!(fx_name, "worker_id" | "testrun_uid") {
                                self.bits |= B_XDIST_ID;
                            } else {
                                self.dyn_fixture_deps.push(fx_name.to_string());
                            }
                        } else {
                            self.bits |= B_XDIST_ID;
                        }
                    }
                }
                if let Some(dotted) = self.resolve_dotted(&call.func) {
                    self.bits |= is_blocking_binding_expr(&dotted, &self.import_bits);
                    let tail = dotted.rsplit('.').next().unwrap_or(&dotted);
                    if has_word(NET_BLOCKING_CALLS, tail) || has_word(EXTRA_BLOCKING_CALLS, tail) {
                        self.bits |= B_BLOCKING;
                    }
                    if matches!(dotted.as_str(), "importlib.import_module" | "__import__")
                        && let Some(Expr::StringLiteral(s)) = call.arguments.args.first()
                    {
                        let lit = s.value.to_str().trim();
                        if !lit.is_empty() && !lit.starts_with('.') {
                            self.dyn_imports.push(ImportBinding {
                                level: 0,
                                module: Some(lit.to_string()),
                                imported_name: lit.to_string(),
                                bound_name: lit.to_string(),
                                is_from: false,
                                is_top_level: false,
                            });
                            self.refs.insert(lit.to_string());
                        }
                    }
                    self.refs.insert(dotted.clone());
                    if let Expr::Name(n) = call.func.as_ref() {
                        self.refs.insert(n.id.to_string());
                    }
                }
                visitor::walk_expr(self, expr);
                return;
            }
            Expr::Name(n) if !self.locals.contains(n.id.as_str()) => {
                let name = n.id.as_str();
                if let Some(&b) = self.import_bits.get(name) {
                    self.bits |= b;
                }
                if has_word(EXTRA_BLOCKING_CALLS, name) {
                    self.bits |= B_BLOCKING;
                }
                self.refs.insert(name.to_string());
            }
            Expr::Attribute(a) => {
                if a.attr.as_str() == "workerinput" {
                    self.bits |= B_XDIST_ID;
                }
                if let Expr::Name(n) = a.value.as_ref()
                    && matches!(n.id.as_str(), "self" | "cls")
                    && let Some(cls_name) = self.enclosing_cls
                {
                    self.refs.insert(format!("{cls_name}.{}", a.attr));
                }
                if let Some(dotted) = self.resolve_dotted(expr) {
                    self.bits |= is_blocking_binding_expr(&dotted, &self.import_bits);
                    self.refs.insert(dotted);
                }
                self.visit_expr(&a.value);
                return;
            }
            _ => {}
        }
        visitor::walk_expr(self, expr);
    }
}

#[derive(Clone)]
struct FnMeta {
    name: String,
    is_fixture: bool,
    autouse: bool,
    bits: u8,
    refs: FxHashSet<String>,
    fixture_deps: Vec<String>,
}

struct ImportBinding {
    level: u32,
    module: Option<String>,
    imported_name: String,
    bound_name: String,
    is_from: bool,
    is_top_level: bool,
}

struct ModuleBlockingInfo {
    helpers: FxHashMap<String, FnMeta>,
    fixtures: Vec<FnMeta>,
    runtest_hooks: Vec<FnMeta>,
    tests: Vec<(String, FnMeta)>,
    top_bits: u8,
    top_refs: FxHashSet<String>,
    imports: Vec<ImportBinding>,
}

fn scan_module_imports(
    sem: &SemanticModel,
    tc_spans: &[(u32, u32)],
) -> (FxHashMap<String, String>, FxHashMap<String, u8>) {
    let mut aliases = FxHashMap::default();
    let mut bits_map = FxHashMap::default();
    for imp in &sem.imports {
        if imp.scope.0 != 0 || imp.level > 0 {
            continue;
        }
        if sem.in_main_guard(imp.span.start)
            || tc_spans
                .iter()
                .any(|&(s, e)| imp.span.start >= s && imp.span.start < e)
        {
            continue;
        }
        let full = if imp.is_from {
            match imp.module.as_deref() {
                Some(m) if !m.is_empty() => format!("{m}.{}", imp.imported_name),
                _ => imp.imported_name.clone(),
            }
        } else {
            imp.module
                .clone()
                .unwrap_or_else(|| imp.imported_name.clone())
        };
        if imp.imported_name != "*" {
            let bound = imp.bound_name.as_str();
            let mapped = if imp.is_from || imp.has_alias {
                full.clone()
            } else {
                bound.to_string()
            };
            aliases.insert(bound.to_string(), mapped.clone());
            let b = classify_import_bits(
                imp.level,
                imp.is_from,
                imp.module.as_deref(),
                &imp.imported_name,
            );
            if b != 0 {
                bits_map.insert(bound.to_string(), b);
                bits_map.insert(mapped, b);
            }
        }
    }
    (aliases, bits_map)
}

fn collect_target_names(expr: &Expr, out: &mut Vec<String>) {
    match expr {
        Expr::Name(n) => out.push(n.id.to_string()),
        Expr::Tuple(t) => {
            for e in &t.elts {
                collect_target_names(e, out);
            }
        }
        Expr::List(l) => {
            for e in &l.elts {
                collect_target_names(e, out);
            }
        }
        Expr::Starred(s) => collect_target_names(&s.value, out),
        _ => {}
    }
}

fn merge_helper_entry(
    helpers: &mut FxHashMap<String, FnMeta>,
    name: String,
    bits: u8,
    refs: &FxHashSet<String>,
) {
    if let Some(existing) = helpers.get_mut(&name) {
        existing.bits |= bits;
        existing.refs.extend(refs.iter().cloned());
    } else {
        helpers.insert(
            name.clone(),
            FnMeta {
                name,
                is_fixture: false,
                autouse: false,
                bits,
                refs: refs.clone(),
                fixture_deps: Vec::new(),
            },
        );
    }
}

fn scan_fn_meta(
    f: &StmtFunctionDef,
    is_method: bool,
    enclosing_cls: Option<&str>,
    ctx: &ScanCtx<'_>,
) -> (FnMeta, Vec<ImportBinding>) {
    let fx_meta = extract_fixture_def_meta(f, ctx.line_idx);
    let mut locals = collect_bound_locals(f);
    // Keep names matching top-level imports out of local shadowing unless redefined by parameters.
    let ps = &f.parameters;
    let mut param_names = FxHashSet::default();
    let mut deps = Vec::new();
    for p in ps.posonlyargs.iter().chain(&ps.args).chain(&ps.kwonlyargs) {
        let pn = p.parameter.name.as_str();
        param_names.insert(pn.to_string());
        if !(is_method && matches!(pn, "self" | "cls")) {
            deps.push(pn.to_string());
        }
    }
    locals.retain(|n| param_names.contains(n) || !ctx.base_bits.contains_key(n));
    for dec in &f.decorator_list {
        collect_uf(&dec.expression, &mut deps);
    }
    let init_bits = if deps
        .iter()
        .any(|d| matches!(d.as_str(), "worker_id" | "testrun_uid"))
    {
        B_XDIST_ID
    } else {
        0
    };
    let mut sc = ctx.scanner(enclosing_cls, true, locals, init_bits);
    for bs in &f.body {
        visitor::Visitor::visit_stmt(&mut sc, bs);
    }
    deps.extend(sc.dyn_fixture_deps);
    if deps
        .iter()
        .any(|d| matches!(d.as_str(), "worker_id" | "testrun_uid"))
    {
        sc.bits |= B_XDIST_ID;
    }
    let (name, is_fixture, autouse) = match fx_meta {
        Some(m) => (m.name, true, m.autouse),
        None => (f.name.to_string(), false, false),
    };
    (
        FnMeta {
            name,
            is_fixture,
            autouse,
            bits: sc.bits,
            refs: sc.refs,
            fixture_deps: deps,
        },
        sc.dyn_imports,
    )
}

fn parse_module_blocking(
    root: &Path,
    rel: &str,
    profile: RuntimeProfile,
    is_conftest: bool,
) -> Option<ModuleBlockingInfo> {
    let src = read_source(&root.join(rel)).ok()?;
    let parsed = parse_module(&src).ok()?;
    let line_idx = LineIndex::from_source(&src);
    let sem = analyze_module_as(&parsed, &src, profile, None);
    let tc_spans: Vec<(u32, u32)> = sem
        .guards
        .iter()
        .filter(|g| g.kind == GuardKind::TypeChecking)
        .map(|g| (g.span.start, g.span.end))
        .collect();
    let (base_aliases, base_bits) = scan_module_imports(&sem, &tc_spans);
    let mut imports: Vec<ImportBinding> = Vec::new();
    for imp in &sem.imports {
        if sem.in_main_guard(imp.span.start)
            || tc_spans
                .iter()
                .any(|&(s, e)| imp.span.start >= s && imp.span.start < e)
        {
            continue;
        }
        imports.push(ImportBinding {
            level: imp.level,
            module: imp.module.clone(),
            imported_name: imp.imported_name.clone(),
            bound_name: imp.bound_name.clone(),
            is_from: imp.is_from,
            is_top_level: imp.scope.0 == 0,
        });
    }

    let mut helpers = FxHashMap::default();
    let mut fixtures = Vec::new();
    let mut runtest_hooks = Vec::new();
    let mut tests = Vec::new();
    let mut mod_usefixtures = Vec::new();
    let ctx = ScanCtx {
        sem: &sem,
        tc_spans: &tc_spans,
        line_idx: &line_idx,
        base_aliases: &base_aliases,
        base_bits: &base_bits,
    };
    let mut top_sc = ctx.scanner(None, false, FxHashSet::default(), 0);

    for stmt in parsed.suite() {
        match stmt {
            Stmt::Assign(a) => {
                if !is_conftest && a.targets.iter().any(|t| sym_of(t) == Some("pytestmark")) {
                    collect_uf(&a.value, &mut mod_usefixtures);
                }
                let mut stmt_sc = ctx.scanner(None, false, FxHashSet::default(), 0);
                visitor::Visitor::visit_expr(&mut stmt_sc, &a.value);
                for t in &a.targets {
                    if !matches!(t, Expr::Name(_)) {
                        visitor::Visitor::visit_expr(&mut stmt_sc, t);
                    }
                }
                top_sc.bits |= stmt_sc.bits;
                top_sc.refs.extend(stmt_sc.refs.iter().cloned());
                imports.extend(stmt_sc.dyn_imports);
                let mut target_names = Vec::new();
                for t in &a.targets {
                    collect_target_names(t, &mut target_names);
                }
                for name in target_names {
                    merge_helper_entry(&mut helpers, name, stmt_sc.bits, &stmt_sc.refs);
                }
            }
            Stmt::AnnAssign(aa) => {
                if !is_conftest
                    && sym_of(&aa.target) == Some("pytestmark")
                    && let Some(val) = &aa.value
                {
                    collect_uf(val, &mut mod_usefixtures);
                }
                if let Some(val) = &aa.value {
                    let mut stmt_sc = ctx.scanner(None, false, FxHashSet::default(), 0);
                    visitor::Visitor::visit_expr(&mut stmt_sc, val);
                    if !matches!(aa.target.as_ref(), Expr::Name(_)) {
                        visitor::Visitor::visit_expr(&mut stmt_sc, &aa.target);
                    }
                    top_sc.bits |= stmt_sc.bits;
                    top_sc.refs.extend(stmt_sc.refs.iter().cloned());
                    imports.extend(stmt_sc.dyn_imports);
                    let mut target_names = Vec::new();
                    collect_target_names(&aa.target, &mut target_names);
                    for name in target_names {
                        merge_helper_entry(&mut helpers, name, stmt_sc.bits, &stmt_sc.refs);
                    }
                }
            }
            Stmt::FunctionDef(f) => {
                let (mut meta, fn_dyn_imports) = scan_fn_meta(f, false, None, &ctx);
                imports.extend(fn_dyn_imports);
                if meta.is_fixture {
                    fixtures.push(meta.clone());
                    helpers.insert(f.name.to_string(), meta);
                } else if is_conftest && f.name.as_str().starts_with("pytest_runtest_") {
                    runtest_hooks.push(meta.clone());
                    helpers.insert(f.name.to_string(), meta);
                } else if !is_conftest && f.name.as_str().starts_with("test_") {
                    meta.fixture_deps.extend(mod_usefixtures.iter().cloned());
                    tests.push((format!("{rel}::{}", f.name), meta));
                } else {
                    helpers.insert(f.name.to_string(), meta);
                }
            }
            Stmt::ClassDef(cls) if !is_conftest && cls.name.as_str().starts_with("Test") => {
                let mut cls_uf = mod_usefixtures.clone();
                for dec in &cls.decorator_list {
                    collect_uf(&dec.expression, &mut cls_uf);
                }
                let mut cls_fixtures = Vec::new();
                let mut cls_tests = Vec::new();
                for child in &cls.body {
                    if let Stmt::FunctionDef(f) = child {
                        let (meta, fn_dyn_imports) =
                            scan_fn_meta(f, true, Some(cls.name.as_str()), &ctx);
                        imports.extend(fn_dyn_imports);
                        if meta.is_fixture {
                            cls_fixtures.push(meta.clone());
                            helpers.insert(format!("{}.{}", cls.name, f.name), meta);
                        } else if f.name.as_str().starts_with("test_") {
                            cls_tests.push((format!("{rel}::{}::{}", cls.name, f.name), meta));
                        } else {
                            helpers.insert(format!("{}.{}", cls.name, f.name), meta);
                        }
                    }
                }
                let cls_autouse: Vec<String> = cls_fixtures
                    .iter()
                    .filter(|fx| fx.autouse)
                    .map(|fx| fx.name.clone())
                    .collect();
                for (nid, mut tm) in cls_tests {
                    tm.fixture_deps.extend(cls_uf.iter().cloned());
                    tm.fixture_deps.extend(cls_autouse.iter().cloned());
                    let mut folded = FxHashSet::default();
                    loop {
                        let mut progressed = false;
                        for fx in &cls_fixtures {
                            if !folded.contains(&fx.name) && tm.fixture_deps.contains(&fx.name) {
                                folded.insert(fx.name.clone());
                                tm.bits |= fx.bits;
                                tm.refs.extend(fx.refs.iter().cloned());
                                for dep in &fx.fixture_deps {
                                    if !tm.fixture_deps.contains(dep) {
                                        tm.fixture_deps.push(dep.clone());
                                    }
                                }
                                progressed = true;
                            }
                        }
                        if !progressed {
                            break;
                        }
                    }
                    tests.push((nid, tm));
                }
            }
            Stmt::ClassDef(cls) => {
                let mut cls_sc =
                    ctx.scanner(Some(cls.name.as_str()), false, FxHashSet::default(), 0);
                visitor::Visitor::visit_stmt(&mut cls_sc, stmt);
                imports.extend(cls_sc.dyn_imports);
                helpers.insert(
                    cls.name.to_string(),
                    FnMeta {
                        name: cls.name.to_string(),
                        is_fixture: false,
                        autouse: false,
                        bits: cls_sc.bits,
                        refs: cls_sc.refs,
                        fixture_deps: Vec::new(),
                    },
                );
            }
            _ => {
                visitor::Visitor::visit_stmt(&mut top_sc, stmt);
            }
        }
    }
    imports.extend(top_sc.dyn_imports);

    Some(ModuleBlockingInfo {
        helpers,
        fixtures,
        runtest_hooks,
        tests,
        top_bits: top_sc.bits & B_XDIST_ID,
        top_refs: top_sc.refs,
        imports,
    })
}

fn module_init_xdist_bits_with(
    info: &ModuleBlockingInfo,
    helpers: &FxHashMap<String, FnMeta>,
) -> u8 {
    let synthetic = FnMeta {
        name: String::new(),
        is_fixture: false,
        autouse: false,
        bits: info.top_bits,
        refs: info.top_refs.clone(),
        fixture_deps: Vec::new(),
    };
    fold_bits(&synthetic, helpers) & B_XDIST_ID
}

fn resolve_fn_bits(
    meta: &FnMeta,
    helpers: &FxHashMap<String, FnMeta>,
    fixtures: &FxHashMap<String, FnMeta>,
    vis_helpers: &mut FxHashSet<String>,
    vis_fixtures: &mut FxHashSet<String>,
) -> u8 {
    let mut bits = meta.bits;
    for r in &meta.refs {
        if let Some(h) = helpers.get(r)
            && vis_helpers.insert(r.clone())
        {
            bits |= resolve_fn_bits(h, helpers, fixtures, vis_helpers, vis_fixtures);
        }
    }
    for dep in &meta.fixture_deps {
        if let Some(fx) = fixtures.get(dep)
            && vis_fixtures.insert(dep.clone())
        {
            bits |= resolve_fn_bits(fx, helpers, fixtures, vis_helpers, vis_fixtures);
        }
    }
    bits
}

struct ResolvedModuleBlocking {
    raw: ModuleBlockingInfo,
    effective_helpers: FxHashMap<String, FnMeta>,
    init_xdist_bits: u8,
    any_xdist_bits: u8,
}

fn module_ident_for_rel(rel: &str, source_roots: &[String]) -> (String, bool) {
    module_of_path(rel, source_roots).unwrap_or_else(|| {
        let stem = rel.strip_prefix("src/").unwrap_or(rel);
        let stem = stem.strip_suffix(".py").unwrap_or(stem);
        let pkg = stem == "__init__" || stem.ends_with("/__init__");
        let trimmed = stem
            .strip_suffix("/__init__")
            .unwrap_or(stem)
            .trim_end_matches("__init__");
        (trimmed.replace('/', "."), pkg)
    })
}

fn collect_helper_fixture_deps(meta: &FnMeta, helpers: &FxHashMap<String, FnMeta>) -> Vec<String> {
    let mut deps = Vec::new();
    let mut seen_deps = FxHashSet::default();
    let mut vis = FxHashSet::default();
    let mut stack = vec![meta];
    while let Some(cur) = stack.pop() {
        for dep in &cur.fixture_deps {
            if seen_deps.insert(dep.as_str()) {
                deps.push(dep.clone());
            }
        }
        for r in &cur.refs {
            if let Some(h) = helpers.get(r)
                && vis.insert(r.as_str())
            {
                stack.push(h);
            }
        }
    }
    deps
}

fn merge_imported_bits(
    map: &mut FxHashMap<String, FnMeta>,
    name: String,
    bits: u8,
    fixture_deps: &[String],
) {
    let masked = bits & (B_XDIST_ID | B_BLOCKING | B_MOCK);
    if let Some(existing) = map.get_mut(&name) {
        existing.bits |= masked;
        for dep in fixture_deps {
            if !existing.fixture_deps.contains(dep) {
                existing.fixture_deps.push(dep.clone());
            }
        }
    } else {
        map.insert(
            name.clone(),
            FnMeta {
                name,
                is_fixture: false,
                autouse: false,
                bits: masked,
                refs: FxHashSet::default(),
                fixture_deps: fixture_deps.to_vec(),
            },
        );
    }
}

struct ResolveCtx<'a> {
    root: &'a Path,
    source_roots: &'a [String],
    runtime_profile: RuntimeProfile,
    resolved_cache: FxHashMap<String, (u8, Option<Arc<ResolvedModuleBlocking>>)>,
    visiting: FxHashSet<String>,
}

fn fold_bits(meta: &FnMeta, helpers: &FxHashMap<String, FnMeta>) -> u8 {
    let empty_fx = FxHashMap::default();
    let (mut vh, mut vf) = (FxHashSet::default(), FxHashSet::default());
    resolve_fn_bits(meta, helpers, &empty_fx, &mut vh, &mut vf)
}

fn compute_any_xdist_bits(
    init_xdist_bits: u8,
    raw_helpers: &FxHashMap<String, FnMeta>,
    eff_helpers: &FxHashMap<String, FnMeta>,
) -> u8 {
    if init_xdist_bits != 0
        || raw_helpers
            .values()
            .any(|h| (fold_bits(h, eff_helpers) & B_XDIST_ID) != 0)
    {
        B_XDIST_ID
    } else {
        0
    }
}

fn resolve_module_blocking(
    ctx: &mut ResolveCtx<'_>,
    rel: &str,
    is_conftest: bool,
    depth: u8,
) -> (Option<Arc<ResolvedModuleBlocking>>, bool) {
    if let Some((cached_depth, cached)) = ctx.resolved_cache.get(rel)
        && *cached_depth <= depth
    {
        return (cached.clone(), false);
    }
    let hit_cycle = !ctx.visiting.insert(rel.to_string());
    if depth >= MAX_IMPORT_DEPTH || hit_cycle {
        let Some(raw) = parse_module_blocking(ctx.root, rel, ctx.runtime_profile, is_conftest)
        else {
            if !hit_cycle {
                ctx.visiting.remove(rel);
                ctx.resolved_cache.insert(rel.to_string(), (depth, None));
            }
            return (None, hit_cycle);
        };
        if !hit_cycle {
            ctx.visiting.remove(rel);
        }
        let init_xdist_bits = module_init_xdist_bits_with(&raw, &raw.helpers);
        let any_xdist_bits = compute_any_xdist_bits(init_xdist_bits, &raw.helpers, &raw.helpers);
        let effective_helpers = raw.helpers.clone();
        let out = Some(Arc::new(ResolvedModuleBlocking {
            raw,
            effective_helpers,
            init_xdist_bits,
            any_xdist_bits,
        }));
        if !hit_cycle {
            ctx.resolved_cache
                .insert(rel.to_string(), (depth, out.clone()));
        }
        return (out, hit_cycle);
    }

    let mut any_hit_cycle = false;
    let res = (|| {
        let raw = parse_module_blocking(ctx.root, rel, ctx.runtime_profile, is_conftest)?;
        let (imp_mod, is_pkg) = module_ident_for_rel(rel, ctx.source_roots);
        let mut init_xdist_bits = 0u8;
        let mut imported_helpers: FxHashMap<String, FnMeta> = FxHashMap::default();

        for ib in &raw.imports {
            let base_mod = if ib.level > 0 {
                resolve_relative_module(&imp_mod, is_pkg, ib.level, ib.module.as_deref(), false)
            } else if ib.is_from {
                ib.module.clone()
            } else {
                ib.module.clone().or_else(|| Some(ib.imported_name.clone()))
            };
            let importer_opt = (ib.level == 0).then_some(rel);
            if let Some(bm) = base_mod.as_deref().filter(|s| !s.is_empty()) {
                for dep_rel in
                    resolve_module_paths(ctx.root, bm, ctx.source_roots, importer_opt, true, &Disk)
                {
                    if dep_rel == rel {
                        continue;
                    }
                    let dep_is_cf = dep_rel == "conftest.py" || dep_rel.ends_with("/conftest.py");
                    let (dep_opt, child_cycle) =
                        resolve_module_blocking(ctx, &dep_rel, dep_is_cf, depth + 1);
                    any_hit_cycle |= child_cycle;
                    let Some(dep_res) = dep_opt else { continue };
                    if ib.is_top_level {
                        init_xdist_bits |= dep_res.init_xdist_bits;
                    }
                    let local_init = if ib.is_top_level {
                        0
                    } else {
                        dep_res.init_xdist_bits
                    };
                    if ib.is_from {
                        if ib.imported_name == "*" {
                            for (hk, hv) in &dep_res.effective_helpers {
                                let hb = fold_bits(hv, &dep_res.effective_helpers) | local_init;
                                let fdeps =
                                    collect_helper_fixture_deps(hv, &dep_res.effective_helpers);
                                if (hb & (B_XDIST_ID | B_BLOCKING | B_MOCK)) != 0
                                    || !fdeps.is_empty()
                                {
                                    merge_imported_bits(
                                        &mut imported_helpers,
                                        hk.clone(),
                                        hb,
                                        &fdeps,
                                    );
                                }
                            }
                        } else if let Some(hv) = dep_res.effective_helpers.get(&ib.imported_name) {
                            let hb = fold_bits(hv, &dep_res.effective_helpers) | local_init;
                            let fdeps = collect_helper_fixture_deps(hv, &dep_res.effective_helpers);
                            merge_imported_bits(
                                &mut imported_helpers,
                                ib.bound_name.clone(),
                                hb,
                                &fdeps,
                            );
                        } else if local_init != 0 {
                            merge_imported_bits(
                                &mut imported_helpers,
                                ib.bound_name.clone(),
                                local_init,
                                &[],
                            );
                        }
                    } else if (dep_res.any_xdist_bits | local_init) != 0 {
                        merge_imported_bits(
                            &mut imported_helpers,
                            ib.bound_name.clone(),
                            B_XDIST_ID,
                            &[],
                        );
                        merge_imported_bits(&mut imported_helpers, bm.to_string(), B_XDIST_ID, &[]);
                    }
                }
            }
            if ib.is_from && ib.imported_name != "*" && !ib.imported_name.is_empty() {
                let sub_mod = match base_mod.as_deref() {
                    Some(bm) if !bm.is_empty() => Some(format!("{bm}.{}", ib.imported_name)),
                    _ if ib.level > 0 => resolve_relative_module(
                        &imp_mod,
                        is_pkg,
                        ib.level,
                        Some(&ib.imported_name),
                        false,
                    ),
                    _ => None,
                };
                if let Some(sm) = sub_mod.as_deref().filter(|s| !s.is_empty()) {
                    for sub_rel in resolve_module_paths(
                        ctx.root,
                        sm,
                        ctx.source_roots,
                        importer_opt,
                        true,
                        &Disk,
                    ) {
                        if sub_rel == rel {
                            continue;
                        }
                        let sub_is_cf =
                            sub_rel == "conftest.py" || sub_rel.ends_with("/conftest.py");
                        let (sub_opt, child_cycle) =
                            resolve_module_blocking(ctx, &sub_rel, sub_is_cf, depth + 1);
                        any_hit_cycle |= child_cycle;
                        let Some(sub_res) = sub_opt else { continue };
                        if ib.is_top_level {
                            init_xdist_bits |= sub_res.init_xdist_bits;
                        }
                        let local_sub_init = if ib.is_top_level {
                            0
                        } else {
                            sub_res.init_xdist_bits
                        };
                        if (sub_res.any_xdist_bits | local_sub_init) != 0 {
                            merge_imported_bits(
                                &mut imported_helpers,
                                ib.bound_name.clone(),
                                B_XDIST_ID,
                                &[],
                            );
                        }
                    }
                }
            }
        }

        let mut effective_helpers = imported_helpers;
        for (k, v) in &raw.helpers {
            let mut v2 = v.clone();
            if let Some(prev_imp) = effective_helpers.get(k) {
                v2.bits |= prev_imp.bits;
                for dep in &prev_imp.fixture_deps {
                    if !v2.fixture_deps.contains(dep) {
                        v2.fixture_deps.push(dep.clone());
                    }
                }
            }
            effective_helpers.insert(k.clone(), v2);
        }
        init_xdist_bits |= module_init_xdist_bits_with(&raw, &effective_helpers);
        let any_xdist_bits =
            compute_any_xdist_bits(init_xdist_bits, &raw.helpers, &effective_helpers);
        Some(Arc::new(ResolvedModuleBlocking {
            raw,
            effective_helpers,
            init_xdist_bits,
            any_xdist_bits,
        }))
    })();

    ctx.visiting.remove(rel);
    if !any_hit_cycle {
        ctx.resolved_cache
            .insert(rel.to_string(), (depth, res.clone()));
    }
    (res, any_hit_cycle)
}

pub(super) fn collect_blocking_io_targets(
    root: &Path,
    surviving_test_files: &[String],
    runtime_profile: RuntimeProfile,
) -> (Vec<String>, Vec<String>) {
    let mut blocking_files = Vec::new();
    let mut blocking_nodes = Vec::new();
    let mut seen = FxHashSet::default();
    let source_roots = detect_project_source_roots(root);
    let mut rctx = ResolveCtx {
        root,
        source_roots: &source_roots,
        runtime_profile,
        resolved_cache: FxHashMap::default(),
        visiting: FxHashSet::default(),
    };
    let empty_helpers = FxHashMap::default();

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
        let (Some(mod_res), _) = resolve_module_blocking(&mut rctx, &rel, false, 0) else {
            continue;
        };
        if mod_res.raw.tests.is_empty() {
            continue;
        }

        let mut mod_xdist_bits = mod_res.init_xdist_bits;
        let mut fx_map: FxHashMap<String, FnMeta> = FxHashMap::default();
        let mut autouse_bits = 0u8;
        let mut cf_paths = Vec::new();
        for d in Path::new(&rel)
            .parent()
            .into_iter()
            .flat_map(Path::ancestors)
        {
            let cf = d.join("conftest.py");
            if root.join(&cf).is_file() {
                cf_paths.push(cf.to_string_lossy().replace('\\', "/"));
            }
        }
        cf_paths.reverse();
        let mut cf_hooks: Vec<FnMeta> = Vec::new();
        for cf_rel in cf_paths {
            let (Some(cf_res), _) = resolve_module_blocking(&mut rctx, &cf_rel, true, 0) else {
                continue;
            };
            mod_xdist_bits |= cf_res.init_xdist_bits;
            for fx in &cf_res.raw.fixtures {
                let mut fx_folded = fx.clone();
                fx_folded.bits |= fold_bits(fx, &cf_res.effective_helpers);
                fx_map.insert(fx_folded.name.clone(), fx_folded);
            }
            for hook in &cf_res.raw.runtest_hooks {
                let mut hk_folded = hook.clone();
                hk_folded.bits |= fold_bits(hook, &cf_res.effective_helpers);
                cf_hooks.push(hk_folded);
            }
        }
        for fx in &mod_res.raw.fixtures {
            let mut fx_folded = fx.clone();
            fx_folded.bits |= fold_bits(fx, &mod_res.effective_helpers);
            fx_map.insert(fx_folded.name.clone(), fx_folded);
        }
        for fx in fx_map.values() {
            if fx.autouse {
                let mut vh = FxHashSet::default();
                let mut vf = FxHashSet::default();
                vf.insert(fx.name.clone());
                autouse_bits |=
                    resolve_fn_bits(fx, &mod_res.effective_helpers, &fx_map, &mut vh, &mut vf);
            }
        }
        for hook in &cf_hooks {
            let mut vh = FxHashSet::default();
            let mut vf = FxHashSet::default();
            let hook_bits = resolve_fn_bits(hook, &empty_helpers, &fx_map, &mut vh, &mut vf);
            autouse_bits |= hook_bits & B_XDIST_ID;
        }

        let mut blocking_test_nids = Vec::new();
        let mut mod_has_xdist_test = mod_xdist_bits != 0;
        for (nid, tm) in &mod_res.raw.tests {
            let mut vh = FxHashSet::default();
            let mut vf = FxHashSet::default();
            let bits = autouse_bits
                | mod_xdist_bits
                | resolve_fn_bits(tm, &mod_res.effective_helpers, &fx_map, &mut vh, &mut vf);
            if (bits & B_XDIST_ID) != 0 {
                mod_has_xdist_test = true;
            }
            if (bits & B_BLOCKING) != 0 && (bits & (B_MOCK | B_XDIST_ID)) == 0 {
                blocking_test_nids.push(nid.clone());
            }
        }
        let total = mod_res.raw.tests.len();
        if !mod_has_xdist_test && total <= 500 && blocking_test_nids.len() * 4 >= total {
            blocking_files.push(rel);
        } else {
            blocking_nodes.extend(blocking_test_nids);
        }
    }

    blocking_files.sort();
    blocking_files.dedup();
    blocking_nodes.sort();
    blocking_nodes.dedup();
    (blocking_files, blocking_nodes)
}
