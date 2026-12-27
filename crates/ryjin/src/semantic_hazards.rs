//! Shared target Python version resolution, alias-aware AST hazard flags,
//! `module_init_fp` hashing, Fail-Closed `if TYPE_CHECKING:` pruning checks,
//! and unified pytest fixture definition/usage extraction.

use heki_ast::raw_ast::visitor::{self, Visitor};
use heki_ast::raw_ast::{Expr, Stmt, TypeParam};
use heki_ast::{ParsedModule, Ranged, parse_module};
use heki_env::environment::{Choices, LibraryTypesConfig, Process, Selection, select};
use heki_env::{PythonVersion, RuntimeProfile, requires_python_lower_bound};
use heki_semantic::{SemanticModel, analyze_module, semantic_fingerprint};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
#[path = "fixture_usage.rs"]
mod fixture_usage;
#[path = "tc_guard.rs"]
mod tc_guard;
pub use fixture_usage::*;
use std::path::Path;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ModuleHazardFlags(u32);

impl ModuleHazardFlags {
    pub const EMPTY: Self = Self(0);
    pub const INTROSPECTS_SOURCE_OR_DOC: Self = Self(1 << 0);
    pub const MUTATES_PROCESS_GLOBALS: Self = Self(1 << 1);
    pub const MUTATES_SYS_MODULES: Self = Self(1 << 2);
    pub const MUTATES_GLOBAL_STATE: Self = Self(1 << 3);
    pub const HAS_IMPORT_SIDE_EFFECTS: Self = Self(1 << 4);
    pub const USES_NON_DETERMINISTIC_CALLS: Self = Self(1 << 5);
    pub const MOCKS_TIME_OR_RNG: Self = Self(1 << 6);

    pub const fn bits(self) -> u32 {
        self.0
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    pub fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

#[derive(Debug, Clone, Default)]
pub struct ModuleHazardAnalysis {
    pub flags: ModuleHazardFlags,
    pub all_is_open: bool,
    pub has_dynamic_eval_or_globals: bool,
    pub module_init_fp: String,
    pub prunable_type_checking_bindings: FxHashSet<String>,
}

impl ModuleHazardAnalysis {
    /// Fail-Closed check: returns `true` only when `bound_name` is imported exclusively
    /// inside `if TYPE_CHECKING:` and proven unused in runtime code, annotations (including
    /// stringified annotations), type aliases, and dynamic introspection/open-export modules.
    pub fn can_prune_type_checking_binding(&self, bound_name: &str) -> bool {
        if self
            .flags
            .contains(ModuleHazardFlags::INTROSPECTS_SOURCE_OR_DOC)
            || self.all_is_open
            || self.has_dynamic_eval_or_globals
        {
            return false;
        }
        self.prunable_type_checking_bindings.contains(bound_name)
    }
}

fn clamp_python_version(major: u8, minor: u8) -> PythonVersion {
    if major < 3 || minor <= 11 {
        PythonVersion::PY311
    } else if minor == 12 {
        PythonVersion::PY312
    } else if minor == 13 {
        PythonVersion::PY313
    } else if minor == 14 {
        PythonVersion::PY314
    } else {
        PythonVersion::PY315
    }
}

fn parse_py_minor_str(raw: &str) -> Option<PythonVersion> {
    let trimmed = raw.trim().trim_matches(|c| c == '"' || c == '\'');
    let mut parts = trimmed.split('.');
    let maj: u8 = parts.next()?.trim().parse().ok()?;
    let min_raw = parts.next()?.trim();
    let min_digits: String = min_raw.chars().take_while(|c| c.is_ascii_digit()).collect();
    let min: u8 = min_digits.parse().ok()?;
    if maj == 3 {
        Some(clamp_python_version(maj, min))
    } else {
        None
    }
}

fn detect_pyvenv_cfg_version(venv_dir: &Path) -> Option<PythonVersion> {
    let cfg = std::fs::read_to_string(venv_dir.join("pyvenv.cfg")).ok()?;
    for line in cfg.lines() {
        if let Some((k, v)) = line.split_once('=') {
            let key = k.trim();
            if (key == "version" || key == "version_info")
                && let Some(ver) = parse_py_minor_str(v)
            {
                return Some(ver);
            }
        }
    }
    None
}

fn detect_unambiguous_lib_version(venv_dir: &Path) -> Option<PythonVersion> {
    let mut found: Option<PythonVersion> = None;
    for lib in ["lib", "lib64"] {
        let Ok(rd) = std::fs::read_dir(venv_dir.join(lib)) else {
            continue;
        };
        for entry in rd.flatten() {
            let name = entry.file_name();
            let s = name.to_string_lossy();
            if let Some(rest) = s.strip_prefix("python3.")
                && let Some(ver) = parse_py_minor_str(&format!("3.{rest}"))
            {
                if let Some(prev) = found {
                    if prev != ver {
                        return None;
                    }
                } else {
                    found = Some(ver);
                }
            }
        }
    }
    found
}

fn detect_version_in_venv_dir(venv_dir: &Path) -> Option<PythonVersion> {
    detect_pyvenv_cfg_version(venv_dir).or_else(|| detect_unambiguous_lib_version(venv_dir))
}

/// Resolve the target environment's `PythonVersion` when directly known from
/// `pyvenv.cfg`, the interpreter binary name, library directories, or `heki_env::environment::select`
/// without guessing from `requires-python` or a default fallback.
pub fn resolve_known_target_python_version(
    root: &Path,
    python: Option<&Path>,
) -> Option<PythonVersion> {
    let py = crate::daemon::resolve_python(root, python);
    if let Some(venv_dir) = py.parent().and_then(Path::parent)
        && let Some(ver) = detect_pyvenv_cfg_version(venv_dir)
    {
        return Some(ver);
    }
    if let Some(fname) = py.file_name().and_then(|s| s.to_str())
        && let Some(rest) = fname.strip_prefix("python3.")
        && let Some(ver) = parse_py_minor_str(&format!("3.{rest}"))
    {
        return Some(ver);
    }
    if let Some(venv_dir) = py.parent().and_then(Path::parent)
        && let Some(ver) = detect_unambiguous_lib_version(venv_dir)
    {
        return Some(ver);
    }
    let has_dir = py.parent().is_some_and(|p| !p.as_os_str().is_empty());
    if let Ok(Selection::Found(env)) = select(
        root,
        &LibraryTypesConfig::default(),
        Choices {
            python: has_dir.then_some(py.as_path()),
            discover: Some(true),
        },
        &Process::current(),
    ) && let Some(ver) = env
        .version
        .as_deref()
        .and_then(parse_py_minor_str)
        .or_else(|| detect_version_in_venv_dir(&env.dir))
    {
        return Some(ver);
    }
    None
}

/// Resolve the target environment's `PythonVersion` without calling `Path::canonicalize`
/// on interpreter symlinks (preserving `.venv/bin/python` `pyvenv.cfg` discovery).
pub fn resolve_target_python_version(root: &Path, python: Option<&Path>) -> PythonVersion {
    if let Some(ver) = resolve_known_target_python_version(root, python) {
        return ver;
    }
    if let Ok(txt) = std::fs::read_to_string(root.join("pyproject.toml"))
        && let Ok(doc) = toml::from_str::<toml::Table>(&txt)
        && let Some(spec) = doc
            .get("project")
            .and_then(|p| p.get("requires-python"))
            .and_then(toml::Value::as_str)
        && let Some(rp) = requires_python_lower_bound(spec)
    {
        return rp.version;
    }
    PythonVersion::PY314
}

pub fn resolve_target_runtime_profile(root: &Path, python: Option<&Path>) -> RuntimeProfile {
    RuntimeProfile::from(resolve_target_python_version(root, python))
}

pub const NON_DETERMINISTIC_CALLS: &[&str] = &[
    "random.random",
    "random.randint",
    "random.randrange",
    "random.choice",
    "random.choices",
    "random.shuffle",
    "random.sample",
    "random.uniform",
    "secrets.token_bytes",
    "secrets.token_hex",
    "secrets.token_urlsafe",
    "secrets.randbelow",
    "uuid.uuid1",
    "uuid.uuid4",
    "time.time",
    "time.time_ns",
    "time.monotonic",
    "time.monotonic_ns",
    "time.perf_counter",
    "time.perf_counter_ns",
    "datetime.now",
    "datetime.utcnow",
    "datetime.today",
    "datetime.datetime.now",
    "datetime.datetime.utcnow",
    "datetime.date.today",
    "os.urandom",
];

const INTROSPECTION_NAMES: &[&str] = &[
    "__doc__",
    "doctest",
    "getsource",
    "getsourcelines",
    "findsource",
    "linecache",
    "f_lineno",
    "co_firstlineno",
    "co_lines",
    "tb_lineno",
];

const STATEFUL_FIXTURE_NAMES: &[&str] = &[
    "monkeypatch",
    "mocker",
    "module_mocker",
    "class_mocker",
    "session_mocker",
    "capsys",
    "capsysbinary",
    "capfd",
    "capfdbinary",
    "caplog",
];

const PROC_GLOBAL_FIXTURE_NAMES: &[&str] = &["pytester", "testdir"];

const DICT_MUT_METHODS: &[&str] = &[
    "update",
    "pop",
    "setdefault",
    "clear",
    "popitem",
    "__setitem__",
    "__delitem__",
    "__ior__",
];

fn is_run_in_subprocess_expr(expr: &Expr) -> bool {
    match expr {
        Expr::Name(n) => n.id.as_str() == "run_in_subprocess",
        Expr::Attribute(a) => a.attr.as_str() == "run_in_subprocess",
        Expr::Call(c) => is_run_in_subprocess_expr(&c.func),
        _ => false,
    }
}

fn is_static_module_key(expr: &Expr) -> bool {
    matches!(
        expr,
        Expr::StringLiteral(_) | Expr::BytesLiteral(_) | Expr::NumberLiteral(_)
    )
}

fn is_pure_literal_expr(expr: &Expr) -> bool {
    match expr {
        Expr::StringLiteral(_)
        | Expr::BytesLiteral(_)
        | Expr::NumberLiteral(_)
        | Expr::BooleanLiteral(_)
        | Expr::NoneLiteral(_)
        | Expr::EllipsisLiteral(_) => true,
        Expr::List(l) => l.elts.iter().all(is_pure_literal_expr),
        Expr::Tuple(t) => t.elts.iter().all(is_pure_literal_expr),
        Expr::Set(s) => s.elts.iter().all(is_pure_literal_expr),
        Expr::Dict(d) => d.items.iter().all(|it| {
            it.key.as_ref().is_some_and(is_pure_literal_expr) && is_pure_literal_expr(&it.value)
        }),
        Expr::UnaryOp(u) => is_pure_literal_expr(&u.operand),
        _ => false,
    }
}

fn stmt_body_has_call(stmts: &[Stmt]) -> bool {
    struct CallFinder(bool);
    impl<'a> Visitor<'a> for CallFinder {
        fn visit_expr(&mut self, expr: &'a Expr) {
            if self.0 {
                return;
            }
            if matches!(expr, Expr::Call(_)) {
                self.0 = true;
                return;
            }
            visitor::walk_expr(self, expr);
        }
    }
    let mut finder = CallFinder(false);
    for s in stmts {
        finder.visit_stmt(s);
        if finder.0 {
            return true;
        }
    }
    false
}

fn is_docstring_stmt(stmt: &Stmt) -> bool {
    matches!(stmt, Stmt::Expr(e) if matches!(e.value.as_ref(), Expr::StringLiteral(_)))
}

fn is_all_literal_strings(expr: &Expr) -> bool {
    match expr {
        Expr::List(l) => l.elts.iter().all(|e| matches!(e, Expr::StringLiteral(_))),
        Expr::Tuple(t) => t.elts.iter().all(|e| matches!(e, Expr::StringLiteral(_))),
        _ => false,
    }
}

fn check_module_init_side_effects_and_open_all(
    stmts: &[Stmt],
    sem: &SemanticModel,
) -> (bool, bool) {
    let mut has_side_effects = false;
    let mut all_is_open = !sem.star_imports.is_empty();
    let mut all_assign_count = 0usize;

    for (idx, stmt) in stmts.iter().enumerate() {
        let start = stmt.range().start().to_u32();
        if sem.in_type_checking(start) || sem.in_main_guard(start) {
            continue;
        }
        if idx == 0 && is_docstring_stmt(stmt) {
            continue;
        }
        match stmt {
            Stmt::Pass(_) | Stmt::TypeAlias(_) => {}
            Stmt::Import(_) => {}
            Stmt::ImportFrom(im) => {
                if im.names.iter().any(|a| a.name.as_str() == "*") {
                    has_side_effects = true;
                    all_is_open = true;
                }
            }
            Stmt::FunctionDef(f) => {
                if f.name.as_str() == "__getattr__" || f.name.as_str() == "__dir__" {
                    all_is_open = true;
                }
                let has_impure_default = f
                    .parameters
                    .posonlyargs
                    .iter()
                    .chain(&f.parameters.args)
                    .chain(&f.parameters.kwonlyargs)
                    .filter_map(|p| p.default.as_deref())
                    .any(|d| !is_pure_literal_expr(d));
                if !f.decorator_list.is_empty() || has_impure_default {
                    has_side_effects = true;
                }
            }
            Stmt::ClassDef(c) => {
                if !c.decorator_list.is_empty()
                    || !c.arguments.as_ref().is_none_or(|a| {
                        a.args.iter().all(|e| !matches!(e, Expr::Call(_)))
                            && a.keywords
                                .iter()
                                .all(|kw| !matches!(kw.value, Expr::Call(_)))
                    })
                    || stmt_body_has_call(&c.body)
                {
                    has_side_effects = true;
                }
            }
            Stmt::Assign(a) => {
                let assigns_all = a
                    .targets
                    .iter()
                    .any(|t| matches!(t, Expr::Name(n) if n.id.as_str() == "__all__"));
                if assigns_all {
                    all_assign_count += 1;
                    if all_assign_count > 1 || !is_all_literal_strings(&a.value) {
                        all_is_open = true;
                    }
                }
                if a.targets
                    .iter()
                    .any(|t| matches!(t, Expr::Name(n) if matches!(n.id.as_str(), "__getattr__" | "__dir__")))
                {
                    all_is_open = true;
                }
                if !is_pure_literal_expr(&a.value) {
                    has_side_effects = true;
                }
            }
            Stmt::AnnAssign(a) => {
                if matches!(a.target.as_ref(), Expr::Name(n) if n.id.as_str() == "__all__") {
                    all_assign_count += 1;
                    if all_assign_count > 1
                        || !a.value.as_ref().is_some_and(|v| is_all_literal_strings(v))
                    {
                        all_is_open = true;
                    }
                }
                if let Some(ref v) = a.value
                    && !is_pure_literal_expr(v)
                {
                    has_side_effects = true;
                }
            }
            Stmt::AugAssign(a) => {
                if matches!(a.target.as_ref(), Expr::Name(n) if n.id.as_str() == "__all__") {
                    all_is_open = true;
                }
                has_side_effects = true;
            }
            Stmt::If(if_stmt) => {
                let body_all = if_stmt
                    .body
                    .iter()
                    .chain(if_stmt.elif_else_clauses.iter().flat_map(|c| c.body.iter()));
                let branch_mutates_all = body_all.clone().any(|s| match s {
                    Stmt::Assign(a) => a
                        .targets
                        .iter()
                        .any(|t| matches!(t, Expr::Name(n) if n.id.as_str() == "__all__")),
                    Stmt::AugAssign(a) => {
                        matches!(a.target.as_ref(), Expr::Name(n) if n.id.as_str() == "__all__")
                    }
                    Stmt::FunctionDef(f) => matches!(f.name.as_str(), "__getattr__" | "__dir__"),
                    _ => false,
                });
                if branch_mutates_all {
                    all_is_open = true;
                }
                has_side_effects = true;
            }
            _ => {
                has_side_effects = true;
            }
        }
    }
    (has_side_effects, all_is_open)
}

fn push_ident_tokens(text: &str, out: &mut FxHashSet<String>) {
    let mut iter = text.char_indices().peekable();
    while let Some((start, ch)) = iter.next() {
        if ch.is_alphabetic() || ch == '_' {
            let mut end = start + ch.len_utf8();
            while let Some(&(idx, nxt)) = iter.peek() {
                if nxt.is_alphanumeric() || nxt == '_' {
                    end = idx + nxt.len_utf8();
                    iter.next();
                } else {
                    break;
                }
            }
            out.insert(text[start..end].to_string());
        }
    }
}

fn collect_annotation_names(expr: &Expr, out: &mut FxHashSet<String>) {
    match expr {
        Expr::Name(n) => {
            out.insert(n.id.to_string());
        }
        Expr::StringLiteral(s) => push_ident_tokens(s.value.to_str(), out),
        Expr::Attribute(a) => collect_annotation_names(&a.value, out),
        Expr::Subscript(s) => {
            collect_annotation_names(&s.value, out);
            collect_annotation_names(&s.slice, out);
        }
        Expr::Tuple(t) => t.elts.iter().for_each(|e| collect_annotation_names(e, out)),
        Expr::List(l) => l.elts.iter().for_each(|e| collect_annotation_names(e, out)),
        Expr::BinOp(b) => {
            collect_annotation_names(&b.left, out);
            collect_annotation_names(&b.right, out);
        }
        Expr::Call(c) => {
            collect_annotation_names(&c.func, out);
            c.arguments
                .args
                .iter()
                .for_each(|e| collect_annotation_names(e, out));
            c.arguments
                .keywords
                .iter()
                .for_each(|kw| collect_annotation_names(&kw.value, out));
        }
        Expr::Slice(s) => {
            if let Some(ref l) = s.lower {
                collect_annotation_names(l, out);
            }
            if let Some(ref u) = s.upper {
                collect_annotation_names(u, out);
            }
            if let Some(ref st) = s.step {
                collect_annotation_names(st, out);
            }
        }
        _ => {}
    }
}

fn collect_type_params_names(params: &[TypeParam], out: &mut FxHashSet<String>) {
    for tp in params {
        match tp {
            TypeParam::TypeVar(tv) => {
                if let Some(ref b) = tv.bound {
                    collect_annotation_names(b, out);
                }
                if let Some(ref d) = tv.default {
                    collect_annotation_names(d, out);
                }
            }
            TypeParam::TypeVarTuple(tvt) => {
                if let Some(ref d) = tvt.default {
                    collect_annotation_names(d, out);
                }
            }
            TypeParam::ParamSpec(ps) => {
                if let Some(ref d) = ps.default {
                    collect_annotation_names(d, out);
                }
            }
        }
    }
}

struct HazardScanner<'m> {
    sem: &'m SemanticModel,
    flags: ModuleHazardFlags,
    aliases: FxHashMap<String, String>,
    fn_depth: usize,
    finally_depth: usize,
    pending_dyn_writes: FxHashSet<String>,
    has_untrackable_dyn_write: bool,
    has_unpaired_pop_outside_finally: bool,
    all_is_open: bool,
    has_dynamic_eval_or_globals: bool,
    non_tc_or_ann_names: FxHashSet<String>,
}

impl<'m> HazardScanner<'m> {
    fn new(sem: &'m SemanticModel) -> Self {
        let mut aliases = FxHashMap::default();
        for imp in &sem.imports {
            if imp.level > 0 {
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
            if imp.scope.0 == 0 && (imp.has_alias || imp.is_from) {
                aliases.insert(imp.bound_name.clone(), full);
            }
        }
        Self {
            sem,
            flags: ModuleHazardFlags::EMPTY,
            aliases,
            fn_depth: 0,
            finally_depth: 0,
            pending_dyn_writes: FxHashSet::default(),
            has_untrackable_dyn_write: false,
            has_unpaired_pop_outside_finally: false,
            all_is_open: false,
            has_dynamic_eval_or_globals: false,
            non_tc_or_ann_names: FxHashSet::default(),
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

    fn is_env_or_sys_mod(&self, expr: &Expr) -> (bool, bool) {
        match self.resolve_dotted(expr).as_deref() {
            Some("os.environ") => (true, false),
            Some("sys.modules") => (false, true),
            _ => (false, false),
        }
    }

    fn scan_target(&mut self, expr: &Expr, allow_dyn_mod_write: bool) {
        match expr {
            Expr::Subscript(sub) => {
                let (is_env, is_mod) = self.is_env_or_sys_mod(&sub.value);
                if is_env {
                    self.flags
                        .insert(ModuleHazardFlags::MUTATES_PROCESS_GLOBALS);
                    self.flags.insert(ModuleHazardFlags::MUTATES_GLOBAL_STATE);
                }
                if is_mod {
                    if allow_dyn_mod_write && self.fn_depth > 0 && !is_static_module_key(&sub.slice)
                    {
                        if let Expr::Name(n) = &*sub.slice {
                            self.pending_dyn_writes.insert(n.id.to_string());
                        } else {
                            self.has_untrackable_dyn_write = true;
                        }
                    } else {
                        self.flags.insert(ModuleHazardFlags::MUTATES_SYS_MODULES);
                    }
                }
                visitor::Visitor::visit_expr(self, &sub.slice);
            }
            Expr::Tuple(t) => t
                .elts
                .iter()
                .for_each(|e| self.scan_target(e, allow_dyn_mod_write)),
            Expr::List(l) => l
                .elts
                .iter()
                .for_each(|e| self.scan_target(e, allow_dyn_mod_write)),
            Expr::Starred(s) => self.scan_target(&s.value, allow_dyn_mod_write),
            _ => {}
        }
    }

    fn record_dotted_hazard(&mut self, dotted: &str, is_call: bool) {
        if let Some(last) = dotted.rsplit('.').next()
            && INTROSPECTION_NAMES.contains(&last)
        {
            self.flags
                .insert(ModuleHazardFlags::INTROSPECTS_SOURCE_OR_DOC);
        }
        let is_proc_call = matches!(
            dotted,
            "os.putenv"
                | "os.unsetenv"
                | "os.umask"
                | "os.chdir"
                | "os.fchdir"
                | "monkeypatch.chdir"
                | "monkeypatch.setenv"
                | "monkeypatch.delenv"
                | "signal.signal"
                | "locale.setlocale"
        );
        let is_proc_mod = matches!(
            dotted,
            "tracemalloc" | "faulthandler" | "pytester" | "testdir"
        ) || dotted.starts_with("tracemalloc.")
            || dotted.starts_with("faulthandler.");
        if is_proc_mod || (is_call && is_proc_call) {
            self.flags
                .insert(ModuleHazardFlags::MUTATES_PROCESS_GLOBALS);
        }
        if dotted == "time_machine"
            || dotted == "_time_machine"
            || dotted == "freezegun"
            || dotted.starts_with("time_machine.")
            || dotted.starts_with("_time_machine.")
            || dotted.starts_with("freezegun.")
        {
            self.flags
                .insert(ModuleHazardFlags::MUTATES_PROCESS_GLOBALS);
            self.flags.insert(ModuleHazardFlags::MUTATES_GLOBAL_STATE);
            self.flags.insert(ModuleHazardFlags::MOCKS_TIME_OR_RNG);
        }
        if dotted == "monkeypatch" || dotted.starts_with("monkeypatch.") {
            self.flags.insert(ModuleHazardFlags::MUTATES_GLOBAL_STATE);
            self.flags.insert(ModuleHazardFlags::MOCKS_TIME_OR_RNG);
        }
        if is_call && NON_DETERMINISTIC_CALLS.contains(&dotted) {
            self.flags
                .insert(ModuleHazardFlags::USES_NON_DETERMINISTIC_CALLS);
        }
        if is_call
            && matches!(
                dotted,
                "globals" | "locals" | "vars" | "getattr" | "eval" | "exec"
            )
        {
            self.has_dynamic_eval_or_globals = true;
            if dotted == "globals" && self.fn_depth == 0 {
                self.all_is_open = true;
            }
        }
    }
}

impl<'a, 'm> Visitor<'a> for HazardScanner<'m> {
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        let start = stmt.range().start().to_u32();
        let in_tc = self.sem.in_type_checking(start);
        match stmt {
            Stmt::Import(im) => {
                if !in_tc {
                    for a in &im.names {
                        let bound = a
                            .asname
                            .as_ref()
                            .map(|n| n.as_str())
                            .unwrap_or_else(|| a.name.split('.').next().unwrap_or(""));
                        let mapped = if a.asname.is_some() {
                            a.name.to_string()
                        } else {
                            bound.to_string()
                        };
                        self.aliases.insert(bound.to_string(), mapped);
                        self.record_dotted_hazard(a.name.as_str(), false);
                    }
                }
            }
            Stmt::ImportFrom(im) => {
                if !in_tc && im.level == 0 {
                    let mod_name = im.module.as_deref().unwrap_or("");
                    for a in &im.names {
                        let bound = a.asname.as_ref().unwrap_or(&a.name).as_str();
                        let full = if mod_name.is_empty() {
                            a.name.to_string()
                        } else {
                            format!("{mod_name}.{}", a.name)
                        };
                        self.aliases.insert(bound.to_string(), full.clone());
                        self.record_dotted_hazard(&full, false);
                    }
                }
            }
            Stmt::Global(_) => {
                self.flags.insert(ModuleHazardFlags::MUTATES_GLOBAL_STATE);
            }
            Stmt::FunctionDef(f) => {
                for d in &f.decorator_list {
                    self.visit_expr(&d.expression);
                }
                let ps = &f.parameters;
                for p in ps.posonlyargs.iter().chain(&ps.args).chain(&ps.kwonlyargs) {
                    if let Some(ref def) = p.default {
                        self.visit_expr(def);
                    }
                    if let Some(ref ann) = p.parameter.annotation {
                        collect_annotation_names(ann, &mut self.non_tc_or_ann_names);
                    }
                }
                if let Some(ref va) = ps.vararg
                    && let Some(ref ann) = va.annotation
                {
                    collect_annotation_names(ann, &mut self.non_tc_or_ann_names);
                }
                if let Some(ref kw) = ps.kwarg
                    && let Some(ref ann) = kw.annotation
                {
                    collect_annotation_names(ann, &mut self.non_tc_or_ann_names);
                }
                if let Some(ref ret) = f.returns {
                    collect_annotation_names(ret, &mut self.non_tc_or_ann_names);
                }
                if let Some(ref tps) = f.type_params {
                    collect_type_params_names(&tps.type_params, &mut self.non_tc_or_ann_names);
                }
                if f.decorator_list
                    .iter()
                    .any(|d| is_run_in_subprocess_expr(&d.expression))
                {
                    return;
                }
                for p in ps.posonlyargs.iter().chain(&ps.args).chain(&ps.kwonlyargs) {
                    let pname = p.parameter.name.as_str();
                    if PROC_GLOBAL_FIXTURE_NAMES.contains(&pname) {
                        self.flags
                            .insert(ModuleHazardFlags::MUTATES_PROCESS_GLOBALS);
                    }
                    if STATEFUL_FIXTURE_NAMES.contains(&pname) {
                        self.flags.insert(ModuleHazardFlags::MUTATES_GLOBAL_STATE);
                    }
                    if pname == "monkeypatch" {
                        self.flags.insert(ModuleHazardFlags::MOCKS_TIME_OR_RNG);
                    }
                }
                let saved_aliases = self.aliases.clone();
                let top_fn = self.fn_depth == 0;
                if top_fn {
                    self.pending_dyn_writes.clear();
                    self.has_untrackable_dyn_write = false;
                    self.has_unpaired_pop_outside_finally = false;
                }
                self.fn_depth += 1;
                f.body.iter().for_each(|s| self.visit_stmt(s));
                self.fn_depth -= 1;
                if top_fn
                    && (!self.pending_dyn_writes.is_empty()
                        || self.has_untrackable_dyn_write
                        || self.has_unpaired_pop_outside_finally)
                {
                    self.flags.insert(ModuleHazardFlags::MUTATES_SYS_MODULES);
                }
                self.aliases = saved_aliases;
            }
            Stmt::ClassDef(c) => {
                if let Some(ref tps) = c.type_params {
                    collect_type_params_names(&tps.type_params, &mut self.non_tc_or_ann_names);
                }
                let saved_aliases = self.aliases.clone();
                visitor::walk_stmt(self, stmt);
                self.aliases = saved_aliases;
            }
            Stmt::TypeAlias(ta) => {
                if let Some(ref tps) = ta.type_params {
                    collect_type_params_names(&tps.type_params, &mut self.non_tc_or_ann_names);
                }
                collect_annotation_names(&ta.value, &mut self.non_tc_or_ann_names);
            }
            Stmt::Try(t) => {
                t.body.iter().for_each(|s| self.visit_stmt(s));
                t.handlers
                    .iter()
                    .for_each(|h| visitor::walk_except_handler(self, h));
                t.orelse.iter().for_each(|s| self.visit_stmt(s));
                self.finally_depth += 1;
                t.finalbody.iter().for_each(|s| self.visit_stmt(s));
                self.finally_depth -= 1;
            }
            Stmt::Assign(a) => {
                a.targets.iter().for_each(|t| self.scan_target(t, true));
                self.visit_expr(&a.value);
            }
            Stmt::AugAssign(a) => {
                let (is_env, is_mod) = self.is_env_or_sys_mod(&a.target);
                if is_env {
                    self.flags
                        .insert(ModuleHazardFlags::MUTATES_PROCESS_GLOBALS);
                    self.flags.insert(ModuleHazardFlags::MUTATES_GLOBAL_STATE);
                }
                if is_mod {
                    self.flags.insert(ModuleHazardFlags::MUTATES_SYS_MODULES);
                }
                self.scan_target(&a.target, false);
                self.visit_expr(&a.value);
            }
            Stmt::AnnAssign(a) => {
                collect_annotation_names(&a.annotation, &mut self.non_tc_or_ann_names);
                if let Some(ref val) = a.value {
                    if matches!(
                        self.resolve_dotted(&a.annotation).as_deref(),
                        Some("TypeAlias" | "typing.TypeAlias" | "typing_extensions.TypeAlias")
                    ) {
                        collect_annotation_names(val, &mut self.non_tc_or_ann_names);
                    }
                    self.scan_target(&a.target, true);
                    self.visit_expr(val);
                }
            }
            Stmt::Delete(d) => {
                d.targets.iter().for_each(|t| self.scan_target(t, false));
            }
            _ => visitor::walk_stmt(self, stmt),
        }
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        let start = expr.range().start().to_u32();
        let in_tc = self.sem.in_type_checking(start);
        match expr {
            Expr::Name(n) => {
                if !in_tc {
                    self.non_tc_or_ann_names.insert(n.id.to_string());
                    self.record_dotted_hazard(n.id.as_str(), false);
                }
            }
            Expr::Attribute(a) => {
                if !in_tc {
                    if INTROSPECTION_NAMES.contains(&a.attr.as_str()) {
                        self.flags
                            .insert(ModuleHazardFlags::INTROSPECTS_SOURCE_OR_DOC);
                    }
                    if let Some(dotted) = self.resolve_dotted(expr) {
                        self.record_dotted_hazard(&dotted, false);
                    }
                }
                visitor::walk_expr(self, expr);
            }
            Expr::Call(call) => {
                if !in_tc {
                    if let Some(dotted) = self.resolve_dotted(&call.func) {
                        self.record_dotted_hazard(&dotted, true);
                        if matches!(dotted.as_str(), "getattr" | "hasattr") {
                            match call.arguments.args.get(1) {
                                Some(Expr::StringLiteral(sl)) => {
                                    if INTROSPECTION_NAMES.contains(&sl.value.to_str()) {
                                        self.flags
                                            .insert(ModuleHazardFlags::INTROSPECTS_SOURCE_OR_DOC);
                                    }
                                }
                                Some(_) => {
                                    self.flags
                                        .insert(ModuleHazardFlags::INTROSPECTS_SOURCE_OR_DOC);
                                }
                                None => {}
                            }
                        }
                    }
                    if let Expr::Attribute(attr) = &*call.func {
                        if attr.attr.as_str() == "getfixturevalue"
                            && let Some(Expr::StringLiteral(sl)) = call.arguments.args.first()
                        {
                            let v = sl.value.to_str();
                            if PROC_GLOBAL_FIXTURE_NAMES.contains(&v) {
                                self.flags
                                    .insert(ModuleHazardFlags::MUTATES_PROCESS_GLOBALS);
                            }
                            if STATEFUL_FIXTURE_NAMES.contains(&v) {
                                self.flags.insert(ModuleHazardFlags::MUTATES_GLOBAL_STATE);
                            }
                        }
                        if DICT_MUT_METHODS.contains(&attr.attr.as_str()) {
                            let (is_env, is_mod) = self.is_env_or_sys_mod(&attr.value);
                            if is_env {
                                self.flags
                                    .insert(ModuleHazardFlags::MUTATES_PROCESS_GLOBALS);
                                self.flags.insert(ModuleHazardFlags::MUTATES_GLOBAL_STATE);
                            }
                            if is_mod {
                                if attr.attr.as_str() == "pop"
                                    && self.fn_depth > 0
                                    && call
                                        .arguments
                                        .args
                                        .first()
                                        .is_some_and(|a| !is_static_module_key(a))
                                {
                                    if let Some(Expr::Name(n)) = call.arguments.args.first() {
                                        let matched = self.pending_dyn_writes.remove(n.id.as_str());
                                        if !matched && self.finally_depth == 0 {
                                            self.has_unpaired_pop_outside_finally = true;
                                        }
                                    } else if self.finally_depth == 0 {
                                        self.has_unpaired_pop_outside_finally = true;
                                    }
                                } else {
                                    self.flags.insert(ModuleHazardFlags::MUTATES_SYS_MODULES);
                                }
                            }
                        }
                        if matches!(
                            attr.attr.as_str(),
                            "append" | "extend" | "insert" | "remove"
                        ) && matches!(attr.value.as_ref(), Expr::Name(n) if n.id.as_str() == "__all__")
                        {
                            self.all_is_open = true;
                        }
                    }
                }
                visitor::walk_expr(self, expr);
            }
            _ => visitor::walk_expr(self, expr),
        }
    }
}

fn compute_module_init_fp(
    parsed: &ParsedModule,
    src: &str,
    sem: &SemanticModel,
    flags: ModuleHazardFlags,
    tc_guard_unsafe: bool,
) -> String {
    if flags.contains(ModuleHazardFlags::INTROSPECTS_SOURCE_OR_DOC) || tc_guard_unsafe {
        return blake3::hash(src.as_bytes()).to_hex().to_string();
    }
    if flags.contains(ModuleHazardFlags::HAS_IMPORT_SIDE_EFFECTS) {
        return semantic_fingerprint(parsed, src, sem).to_hex().to_string();
    }
    let mut stub_ranges: Vec<(usize, usize)> = Vec::new();
    for stmt in parsed.suite() {
        match stmt {
            Stmt::FunctionDef(f) if f.decorator_list.is_empty() => {
                if let (Some(first), Some(last)) = (f.body.first(), f.body.last()) {
                    let s = first.range().start().to_usize();
                    let e = last.range().end().to_usize();
                    if s < e && e <= src.len() {
                        stub_ranges.push((s, e));
                    }
                }
            }
            Stmt::ClassDef(c) if c.decorator_list.is_empty() => {
                for cs in &c.body {
                    if let Stmt::FunctionDef(f) = cs
                        && f.decorator_list.is_empty()
                        && let (Some(first), Some(last)) = (f.body.first(), f.body.last())
                    {
                        let s = first.range().start().to_usize();
                        let e = last.range().end().to_usize();
                        if s < e && e <= src.len() {
                            stub_ranges.push((s, e));
                        }
                    }
                }
            }
            _ => {}
        }
    }
    if stub_ranges.is_empty() {
        return semantic_fingerprint(parsed, src, sem).to_hex().to_string();
    }
    stub_ranges.sort_by_key(|(s, _)| *s);
    let mut skeleton = String::with_capacity(src.len());
    let mut cursor = 0usize;
    for (s, e) in stub_ranges {
        if s >= cursor && e <= src.len() {
            skeleton.push_str(&src[cursor..s]);
            skeleton.push_str("pass");
            cursor = e;
        }
    }
    skeleton.push_str(&src[cursor..]);
    if let Ok(sk_parsed) = parse_module(&skeleton) {
        let sk_sem = analyze_module(
            &sk_parsed,
            &skeleton,
            RuntimeProfile::from(PythonVersion::PY314),
        );
        semantic_fingerprint(&sk_parsed, &skeleton, &sk_sem)
            .to_hex()
            .to_string()
    } else {
        blake3::hash(skeleton.as_bytes()).to_hex().to_string()
    }
}

pub fn analyze_module_hazards(
    parsed: &ParsedModule,
    src: &str,
    sem: &SemanticModel,
) -> ModuleHazardAnalysis {
    let mut scanner = HazardScanner::new(sem);
    for stmt in parsed.suite() {
        scanner.visit_stmt(stmt);
    }
    let (has_side_effects, init_open_all) =
        check_module_init_side_effects_and_open_all(parsed.suite(), sem);
    if has_side_effects {
        scanner
            .flags
            .insert(ModuleHazardFlags::HAS_IMPORT_SIDE_EFFECTS);
    }
    let all_is_open = scanner.all_is_open || init_open_all;

    let has_tc_block = sem.imports.iter().any(|imp| imp.in_type_checking);
    let tc_guard_proven_dead = has_tc_block
        && !scanner.has_dynamic_eval_or_globals
        && tc_guard::is_type_checking_guard_proven_dead(parsed.suite());
    let tc_guard_unsafe = has_tc_block && !tc_guard_proven_dead;
    let mut tc_only: FxHashSet<String> = FxHashSet::default();
    let mut non_tc: FxHashSet<String> = FxHashSet::default();
    if tc_guard_proven_dead {
        for imp in &sem.imports {
            if imp.in_type_checking {
                tc_only.insert(imp.bound_name.clone());
            } else {
                non_tc.insert(imp.bound_name.clone());
            }
        }
    }
    let prunable_type_checking_bindings: FxHashSet<String> = tc_only
        .into_iter()
        .filter(|name| !non_tc.contains(name) && !scanner.non_tc_or_ann_names.contains(name))
        .collect();

    ModuleHazardAnalysis {
        flags: scanner.flags,
        all_is_open,
        has_dynamic_eval_or_globals: scanner.has_dynamic_eval_or_globals,
        module_init_fp: compute_module_init_fp(parsed, src, sem, scanner.flags, tc_guard_unsafe),
        prunable_type_checking_bindings,
    }
}
