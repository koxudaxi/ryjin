//! Alias-aware environment-read tracking, canonical target normalization,
//! and strict `--test-part` validation for `--replay-cache`.

use super::ModuleFp;
use crate::pytest_config::ActivePytestSettings;
use heki_ast::raw_ast::visitor::{self, Visitor};
use heki_ast::raw_ast::{CmpOp, Expr, Stmt};
use rustc_hash::FxHashSet;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum EnvAccess {
    #[default]
    None,
    Keys(BTreeSet<String>),
    All,
}

impl EnvAccess {
    pub fn merge(&mut self, other: &Self) {
        match (&mut *self, other) {
            (Self::All, _) | (_, Self::None) => {}
            (_, Self::All) => *self = Self::All,
            (Self::None, Self::Keys(k)) => *self = Self::Keys(k.clone()),
            (Self::Keys(dst), Self::Keys(src)) => dst.extend(src.iter().cloned()),
        }
    }

    pub fn insert_key(&mut self, key: String) {
        match self {
            Self::All => {}
            Self::None => {
                let mut s = BTreeSet::new();
                s.insert(key);
                *self = Self::Keys(s);
            }
            Self::Keys(s) => {
                s.insert(key);
            }
        }
    }
}

pub fn is_collection_sensitive(
    settings: &ActivePytestSettings,
    fps: &BTreeMap<String, ModuleFp>,
) -> bool {
    settings.has_active_external_plugins
        || fps.iter().any(|(rel, fp)| {
            (rel == "conftest.py" || rel.ends_with("/conftest.py"))
                && (fp.unsafe_ast_shift || fp.symbols.keys().any(|s| s.starts_with("pytest_")))
        })
}

/// Return true for environment keys that directly alter Python, pytest, or ryjin
/// runtime semantics across the entire replay scope key.
pub fn is_runtime_scope_env_key(k: &str) -> bool {
    matches!(
        k,
        "PYTHONPATH"
            | "PYTHONHASHSEED"
            | "PYTHONWARNINGS"
            | "PYTHONUTF8"
            | "PYTHONIOENCODING"
            | "PYTHONDEVMODE"
            | "PYTHONOPTIMIZE"
            | "PYTHONSAFEPATH"
            | "PYTHONNOUSERSITE"
            | "PYTHONDONTWRITEBYTECODE"
            | "PYTHONCOERCECLOCALE"
            | "PYTHONMALLOC"
            | "PYTHONFAULTHANDLER"
            | "PYTHONINTMAXSTRDIGITS"
            | "TZ"
            | "LC_ALL"
            | "LC_CTYPE"
            | "LANG"
            | "PYTEST_ADDOPTS"
            | "PYTEST_PLUGINS"
            | "PYTEST_DISABLE_PLUGIN_AUTOLOAD"
    ) || (k.starts_with("RYJIN_")
        && !matches!(
            k,
            "RYJIN_RPC_TOKEN" | "RYJIN_TEST_PYTHON" | "RYJIN_REPLAY_EXPLAIN_ALL"
        ))
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CollectionEnvDeps {
    #[serde(default)]
    pub global_keys: Vec<String>,
    #[serde(default)]
    pub global_all: bool,
    #[serde(default)]
    pub module_keys: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub module_all: BTreeSet<String>,
    #[serde(default)]
    pub module_import_symbols: BTreeMap<String, Vec<(String, String)>>,
}

impl CollectionEnvDeps {
    pub fn retain_unchanged<F>(&mut self, mod_unchanged: F)
    where
        F: Fn(&str) -> bool,
    {
        self.module_keys.retain(|m, _| mod_unchanged(m));
        self.module_all.retain(|m| mod_unchanged(m));
        self.module_import_symbols.retain(|m, _| mod_unchanged(m));
    }

    pub fn absorb_meta(&mut self, meta: &super::super::CollectionReplayMeta) {
        if meta.global_env_all {
            self.global_all = true;
        }
        let mut gset: BTreeSet<String> = self.global_keys.iter().cloned().collect();
        gset.extend(meta.global_env_keys.iter().cloned());
        self.global_keys = gset.into_iter().collect();
        for (m, ks) in &meta.module_env_keys {
            let entry = self.module_keys.entry(m.clone()).or_default();
            let mut mset: BTreeSet<String> = entry.iter().cloned().collect();
            mset.extend(ks.iter().cloned());
            *entry = mset.into_iter().collect();
        }
        self.module_all.extend(meta.module_env_all.iter().cloned());
        self.absorb_import_symbols(&meta.module_import_symbols);
    }

    pub fn absorb_import_symbols(&mut self, incoming: &BTreeMap<String, Vec<(String, String)>>) {
        for (m, syms) in incoming {
            let entry = self.module_import_symbols.entry(m.clone()).or_default();
            let mut set: BTreeSet<(String, String)> = entry.iter().cloned().collect();
            set.extend(syms.iter().cloned());
            *entry = set.into_iter().collect();
        }
    }
}

pub(super) fn collect_stateful_symbol_callees(
    stmts: &[Stmt],
    model: &heki_semantic::SemanticModel,
    mod_hazards: &heki_semantic::ModuleHazards,
    self_rel: &str,
    identity: heki_semantic::ModuleIdentity<'_>,
    import_idx: Option<&super::RepoImportIndex>,
) -> BTreeMap<String, Vec<(String, String)>> {
    let stateful_qns: FxHashSet<&str> = mod_hazards
        .functions
        .iter()
        .filter(|f| {
            f.hazards
                .may(heki_semantic::ModuleHazardFlags::MUTATES_SHARED_STATE)
        })
        .map(|f| f.qualname.as_str())
        .collect();
    if stateful_qns.is_empty() {
        return BTreeMap::new();
    }

    let mut imported_symbols: rustc_hash::FxHashMap<String, (String, String)> =
        rustc_hash::FxHashMap::default();
    let mut imported_modules: rustc_hash::FxHashMap<String, String> =
        rustc_hash::FxHashMap::default();
    if let Some(idx) = import_idx {
        for imp in &model.imports {
            let base_mod = if imp.level > 0 {
                heki_semantic::resolve_relative_module(
                    identity.name,
                    identity.is_package,
                    imp.level,
                    imp.module.as_deref(),
                    false,
                )
            } else {
                imp.module.clone()
            };
            if imp.is_from && imp.imported_name != "*" {
                if let Some(base) = base_mod.as_deref() {
                    let sub_mod = format!("{base}.{}", imp.imported_name);
                    if let Some(rel) = idx.mod_to_rel.get(&sub_mod) {
                        imported_modules.insert(imp.bound_name.clone(), rel.clone());
                    } else if let Some(rel) = idx.mod_to_rel.get(base) {
                        imported_symbols.insert(
                            imp.bound_name.clone(),
                            (rel.clone(), imp.imported_name.clone()),
                        );
                    }
                }
            } else if !imp.is_from
                && let Some(base) = base_mod.as_deref()
                && let Some(rel) = idx.mod_to_rel.get(base)
            {
                imported_modules.insert(imp.bound_name.clone(), rel.clone());
            }
        }
    }

    fn collect_fn_bodies<'a>(
        stmts: &'a [Stmt],
        cls_prefix: Option<&str>,
        out: &mut rustc_hash::FxHashMap<String, (Option<String>, &'a [Stmt])>,
    ) {
        for s in stmts {
            match s {
                Stmt::FunctionDef(f) => {
                    let qn = match cls_prefix {
                        Some(p) => format!("{p}.{}", f.name.as_str()),
                        None => f.name.as_str().to_string(),
                    };
                    out.insert(qn, (cls_prefix.map(str::to_string), f.body.as_slice()));
                }
                Stmt::ClassDef(c) => {
                    let next = match cls_prefix {
                        Some(p) => format!("{p}.{}", c.name.as_str()),
                        None => c.name.as_str().to_string(),
                    };
                    collect_fn_bodies(&c.body, Some(&next), out);
                }
                Stmt::If(i) => {
                    collect_fn_bodies(&i.body, cls_prefix, out);
                    for cl in &i.elif_else_clauses {
                        collect_fn_bodies(&cl.body, cls_prefix, out);
                    }
                }
                Stmt::Try(t) => {
                    collect_fn_bodies(&t.body, cls_prefix, out);
                    collect_fn_bodies(&t.orelse, cls_prefix, out);
                    collect_fn_bodies(&t.finalbody, cls_prefix, out);
                }
                _ => {}
            }
        }
    }

    struct CalleeCollector<'a, 'b> {
        self_rel: &'a str,
        cls_prefix: Option<&'a str>,
        fn_bodies: &'b rustc_hash::FxHashMap<String, (Option<String>, &'b [Stmt])>,
        imported_symbols: &'b rustc_hash::FxHashMap<String, (String, String)>,
        imported_modules: &'b rustc_hash::FxHashMap<String, String>,
        deps: BTreeSet<(String, String)>,
        local_queue: Vec<String>,
    }

    impl<'a, 'b, 'c> Visitor<'c> for CalleeCollector<'a, 'b> {
        fn visit_expr(&mut self, expr: &'c Expr) {
            if let Expr::Call(call) = expr {
                match call.func.as_ref() {
                    Expr::Name(n) => {
                        let name = n.id.as_str();
                        if self.fn_bodies.contains_key(name) {
                            self.deps
                                .insert((self.self_rel.to_string(), name.to_string()));
                            self.local_queue.push(name.to_string());
                        } else if let Some((trel, tsym)) = self.imported_symbols.get(name) {
                            self.deps.insert((trel.clone(), tsym.clone()));
                        }
                    }
                    Expr::Attribute(a) => {
                        if let Expr::Name(n) = a.value.as_ref() {
                            let base = n.id.as_str();
                            let attr = a.attr.as_str();
                            if matches!(base, "self" | "cls")
                                && let Some(cls) = self.cls_prefix
                            {
                                let qn = format!("{cls}.{attr}");
                                if self.fn_bodies.contains_key(&qn) {
                                    self.deps.insert((self.self_rel.to_string(), qn.clone()));
                                    self.local_queue.push(qn);
                                }
                            } else if let Some(trel) = self.imported_modules.get(base) {
                                self.deps.insert((trel.clone(), attr.to_string()));
                            } else {
                                let qn = format!("{base}.{attr}");
                                if self.fn_bodies.contains_key(&qn) {
                                    self.deps.insert((self.self_rel.to_string(), qn.clone()));
                                    self.local_queue.push(qn);
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            visitor::walk_expr(self, expr);
        }
    }

    let mut fn_bodies = rustc_hash::FxHashMap::default();
    collect_fn_bodies(stmts, None, &mut fn_bodies);
    let mut out = BTreeMap::new();
    for root_qn in stateful_qns {
        if !fn_bodies.contains_key(root_qn) {
            continue;
        }
        let mut visited: FxHashSet<String> = FxHashSet::default();
        let mut deps = BTreeSet::new();
        let mut work = vec![root_qn.to_string()];
        visited.insert(root_qn.to_string());
        while let Some(cur_qn) = work.pop() {
            let Some((cls_opt, body)) = fn_bodies.get(&cur_qn) else {
                continue;
            };
            let mut collector = CalleeCollector {
                self_rel,
                cls_prefix: cls_opt.as_deref(),
                fn_bodies: &fn_bodies,
                imported_symbols: &imported_symbols,
                imported_modules: &imported_modules,
                deps: BTreeSet::new(),
                local_queue: Vec::new(),
            };
            for s in *body {
                collector.visit_stmt(s);
            }
            deps.extend(collector.deps);
            for next in collector.local_queue {
                if visited.insert(next.clone()) {
                    work.push(next);
                }
            }
        }
        deps.remove(&(self_rel.to_string(), root_qn.to_string()));
        if !deps.is_empty() {
            out.insert(root_qn.to_string(), deps.into_iter().collect());
        }
    }
    out
}

fn os_str_bytes(s: &std::ffi::OsStr) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        s.as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        s.to_string_lossy().into_owned().into_bytes()
    }
}

fn is_internal_ignored_env_key(k: &[u8]) -> bool {
    matches!(
        k,
        b"_" | b"SHLVL"
            | b"PWD"
            | b"OLDPWD"
            | b"RYJIN_RPC_TOKEN"
            | b"COVERAGE_FILE"
            | b"PYTEST_CURRENT_TEST"
            | b"RYJIN_TEST_PYTHON"
            | b"RYJIN_REPLAY_EXPLAIN_ALL"
    )
}

/// Capture user-visible environment variables plus a digest of all non-internal variables
/// (including volatile runner keys such as `CI` and `HOME`) for `EnvAccess::All` validation.
pub fn capture_replay_user_env() -> (BTreeMap<String, String>, String) {
    let mut env_map = BTreeMap::new();
    let mut raw_pairs: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    for (k, v) in std::env::vars_os() {
        let kb = os_str_bytes(&k);
        if is_internal_ignored_env_key(&kb) {
            continue;
        }
        let vb = os_str_bytes(&v);
        if let (Ok(ks), Ok(vs)) = (k.into_string(), v.into_string()) {
            env_map.insert(ks, vs);
        }
        raw_pairs.push((kb, vb));
    }
    raw_pairs.sort();
    let mut h = blake3::Hasher::new();
    h.update(&(raw_pairs.len() as u32).to_le_bytes());
    for (k, v) in raw_pairs {
        h.update(&k);
        h.update(b"\0");
        h.update(&v);
        h.update(b"\0");
    }
    (env_map, h.finalize().to_hex().to_string())
}

pub(super) fn collect_env_access_by_symbol(
    stmts: &[Stmt],
    unsafe_ast_shift: bool,
) -> (EnvAccess, BTreeMap<String, EnvAccess>, bool) {
    if unsafe_ast_shift {
        return (EnvAccess::All, BTreeMap::new(), true);
    }

    struct EnvVisitor {
        os_aliases: FxHashSet<String>,
        environ_aliases: FxHashSet<String>,
        getenv_aliases: FxHashSet<String>,
        access: EnvAccess,
        has_unhooked_env: bool,
    }

    impl EnvVisitor {
        fn is_os_expr(&self, expr: &Expr) -> bool {
            matches!(expr, Expr::Name(n) if self.os_aliases.contains(n.id.as_str()))
        }

        fn is_environ_expr(&self, expr: &Expr) -> bool {
            match expr {
                Expr::Name(n) => self.environ_aliases.contains(n.id.as_str()),
                Expr::Attribute(a) => {
                    matches!(a.attr.as_str(), "environ" | "environb") && self.is_os_expr(&a.value)
                }
                _ => false,
            }
        }

        fn is_getenv_expr(&self, expr: &Expr) -> bool {
            match expr {
                Expr::Name(n) => self.getenv_aliases.contains(n.id.as_str()),
                Expr::Attribute(a) => {
                    matches!(a.attr.as_str(), "getenv" | "getenvb") && self.is_os_expr(&a.value)
                }
                _ => false,
            }
        }

        fn is_env_mutator(&self, expr: &Expr) -> bool {
            match expr {
                Expr::Name(n) => {
                    matches!(n.id.as_str(), "putenv" | "unsetenv") && !self.os_aliases.is_empty()
                }
                Expr::Attribute(a) => {
                    matches!(a.attr.as_str(), "putenv" | "unsetenv") && self.is_os_expr(&a.value)
                }
                _ => false,
            }
        }

        fn record_key_arg(&mut self, expr: Option<&Expr>) {
            match expr {
                Some(Expr::StringLiteral(s)) => {
                    self.access.insert_key(s.value.to_str().to_string());
                }
                Some(Expr::BytesLiteral(b)) => {
                    let raw: Vec<u8> = b.value.bytes().collect();
                    match std::str::from_utf8(&raw) {
                        Ok(s) => self.access.insert_key(s.to_string()),
                        Err(_) => self.access = EnvAccess::All,
                    }
                }
                _ => {
                    self.access = EnvAccess::All;
                }
            }
        }

        fn record_target_mutation(&mut self, target: &Expr) -> bool {
            if self.is_environ_expr(target) {
                self.access = EnvAccess::All;
                return true;
            }
            if let Expr::Subscript(s) = target
                && self.is_environ_expr(&s.value)
            {
                self.record_key_arg(Some(&s.slice));
                self.visit_expr(&s.slice);
                return true;
            }
            false
        }

        fn clone_aliases(&self) -> Self {
            Self {
                os_aliases: self.os_aliases.clone(),
                environ_aliases: self.environ_aliases.clone(),
                getenv_aliases: self.getenv_aliases.clone(),
                access: EnvAccess::None,
                has_unhooked_env: false,
            }
        }
    }

    impl<'a> Visitor<'a> for EnvVisitor {
        fn visit_stmt(&mut self, stmt: &'a Stmt) {
            if matches!(self.access, EnvAccess::All) {
                return;
            }
            match stmt {
                Stmt::Import(imp) => {
                    for alias in &imp.names {
                        if matches!(alias.name.as_str(), "os" | "posix" | "nt") {
                            if matches!(alias.name.as_str(), "posix" | "nt") {
                                self.has_unhooked_env = true;
                            }
                            let local = alias
                                .asname
                                .as_ref()
                                .map(|a| a.as_str())
                                .unwrap_or(alias.name.as_str());
                            self.os_aliases.insert(local.to_string());
                        }
                    }
                }
                Stmt::ImportFrom(imp) => {
                    if imp.level == 0
                        && matches!(imp.module.as_deref(), Some("os" | "posix" | "nt"))
                    {
                        if matches!(imp.module.as_deref(), Some("posix" | "nt")) {
                            self.has_unhooked_env = true;
                        }
                        for alias in &imp.names {
                            let local = alias
                                .asname
                                .as_ref()
                                .map(|a| a.as_str())
                                .unwrap_or(alias.name.as_str());
                            match alias.name.as_str() {
                                "*" => {
                                    self.environ_aliases.insert("environ".to_string());
                                    self.environ_aliases.insert("environb".to_string());
                                    self.getenv_aliases.insert("getenv".to_string());
                                    self.getenv_aliases.insert("getenvb".to_string());
                                    self.os_aliases.insert("os".to_string());
                                }
                                "environ" | "environb" => {
                                    self.environ_aliases.insert(local.to_string());
                                }
                                "getenv" | "getenvb" => {
                                    self.getenv_aliases.insert(local.to_string());
                                }
                                "putenv" | "unsetenv" => {
                                    self.has_unhooked_env = true;
                                    self.access = EnvAccess::All;
                                }
                                _ => {}
                            }
                        }
                    }
                }
                Stmt::Assign(a) => {
                    let mut handled = false;
                    for t in &a.targets {
                        handled |= self.record_target_mutation(t);
                    }
                    if handled {
                        self.visit_expr(&a.value);
                        return;
                    }
                    visitor::walk_stmt(self, stmt);
                }
                Stmt::AugAssign(a) => {
                    if self.record_target_mutation(&a.target) {
                        self.visit_expr(&a.value);
                        return;
                    }
                    visitor::walk_stmt(self, stmt);
                }
                Stmt::Delete(d) => {
                    let mut handled = false;
                    for t in &d.targets {
                        handled |= self.record_target_mutation(t);
                    }
                    if handled {
                        return;
                    }
                    visitor::walk_stmt(self, stmt);
                }
                _ => visitor::walk_stmt(self, stmt),
            }
        }

        fn visit_expr(&mut self, expr: &'a Expr) {
            if matches!(self.access, EnvAccess::All) {
                return;
            }
            match expr {
                Expr::Call(call) => {
                    if self.is_env_mutator(&call.func) {
                        self.has_unhooked_env = true;
                        self.access = EnvAccess::All;
                        return;
                    }
                    let is_dyn_imp = match call.func.as_ref() {
                        Expr::Name(n) => matches!(n.id.as_str(), "__import__" | "import_module"),
                        Expr::Attribute(a) => a.attr.as_str() == "import_module",
                        _ => false,
                    };
                    if is_dyn_imp
                        && let Some(Expr::StringLiteral(sl)) = call.arguments.args.first()
                        && matches!(sl.value.to_str(), "posix" | "nt")
                    {
                        self.has_unhooked_env = true;
                        self.access = EnvAccess::All;
                        return;
                    }
                    if self.is_getenv_expr(&call.func) {
                        self.record_key_arg(call.arguments.args.first());
                        for arg in &call.arguments.args {
                            self.visit_expr(arg);
                        }
                        for kw in &call.arguments.keywords {
                            self.visit_expr(&kw.value);
                        }
                        return;
                    }
                    if let Expr::Attribute(attr) = &*call.func
                        && self.is_environ_expr(&attr.value)
                    {
                        if attr.attr.as_str() == "get" {
                            self.record_key_arg(call.arguments.args.first());
                            for arg in &call.arguments.args {
                                self.visit_expr(arg);
                            }
                            for kw in &call.arguments.keywords {
                                self.visit_expr(&kw.value);
                            }
                        } else {
                            self.access = EnvAccess::All;
                        }
                        return;
                    }
                    visitor::walk_expr(self, expr);
                }
                Expr::Subscript(sub) if self.is_environ_expr(&sub.value) => {
                    self.record_key_arg(Some(&sub.slice));
                    self.visit_expr(&sub.slice);
                }
                Expr::Compare(cmp)
                    if cmp.ops.len() == 1
                        && matches!(cmp.ops[0], CmpOp::In | CmpOp::NotIn)
                        && cmp.operands.len() == 2
                        && self.is_environ_expr(&cmp.operands[1]) =>
                {
                    self.record_key_arg(Some(&cmp.operands[0]));
                    self.visit_expr(&cmp.operands[0]);
                }
                _ if self.is_environ_expr(expr) => {
                    self.access = EnvAccess::All;
                }
                _ => visitor::walk_expr(self, expr),
            }
        }
    }

    fn collect_aliases_pass(stmts: &[Stmt], v: &mut EnvVisitor) {
        for s in stmts {
            match s {
                Stmt::Import(imp) => {
                    for alias in &imp.names {
                        if matches!(alias.name.as_str(), "os" | "posix" | "nt") {
                            if matches!(alias.name.as_str(), "posix" | "nt") {
                                v.has_unhooked_env = true;
                            }
                            let local = alias
                                .asname
                                .as_ref()
                                .map(|a| a.as_str())
                                .unwrap_or(alias.name.as_str());
                            v.os_aliases.insert(local.to_string());
                        }
                    }
                }
                Stmt::ImportFrom(imp) => {
                    if imp.level == 0
                        && matches!(imp.module.as_deref(), Some("os" | "posix" | "nt"))
                    {
                        if matches!(imp.module.as_deref(), Some("posix" | "nt")) {
                            v.has_unhooked_env = true;
                        }
                        for alias in &imp.names {
                            let local = alias
                                .asname
                                .as_ref()
                                .map(|a| a.as_str())
                                .unwrap_or(alias.name.as_str());
                            match alias.name.as_str() {
                                "*" => {
                                    v.environ_aliases.insert("environ".to_string());
                                    v.environ_aliases.insert("environb".to_string());
                                    v.getenv_aliases.insert("getenv".to_string());
                                    v.getenv_aliases.insert("getenvb".to_string());
                                    v.os_aliases.insert("os".to_string());
                                }
                                "environ" | "environb" => {
                                    v.environ_aliases.insert(local.to_string());
                                }
                                "getenv" | "getenvb" => {
                                    v.getenv_aliases.insert(local.to_string());
                                }
                                "putenv" | "unsetenv" => {
                                    v.has_unhooked_env = true;
                                }
                                _ => {}
                            }
                        }
                    }
                }
                Stmt::If(i) => {
                    collect_aliases_pass(&i.body, v);
                    for c in &i.elif_else_clauses {
                        collect_aliases_pass(&c.body, v);
                    }
                }
                Stmt::Try(t) => {
                    collect_aliases_pass(&t.body, v);
                    for h in &t.handlers {
                        let heki_ast::raw_ast::ExceptHandler::ExceptHandler(eh) = h;
                        collect_aliases_pass(&eh.body, v);
                    }
                    collect_aliases_pass(&t.orelse, v);
                    collect_aliases_pass(&t.finalbody, v);
                }
                Stmt::With(w) => collect_aliases_pass(&w.body, v),
                _ => {}
            }
        }
    }

    struct ScopedEnvWalker<'a> {
        top_access: &'a mut EnvAccess,
        sym_access: &'a mut BTreeMap<String, EnvAccess>,
        unhooked: &'a mut bool,
    }

    impl ScopedEnvWalker<'_> {
        fn walk(&mut self, stmt: &Stmt, cls: Option<&str>, base: &EnvVisitor) {
            match stmt {
                Stmt::FunctionDef(f) => {
                    let mut hdr = base.clone_aliases();
                    for d in &f.decorator_list {
                        hdr.visit_expr(&d.expression);
                    }
                    for p in f
                        .parameters
                        .posonlyargs
                        .iter()
                        .chain(&f.parameters.args)
                        .chain(&f.parameters.kwonlyargs)
                    {
                        if let Some(ref def) = p.default {
                            hdr.visit_expr(def);
                        }
                        if let Some(ref ann) = p.parameter.annotation {
                            hdr.visit_expr(ann);
                        }
                    }
                    if let Some(ref ret) = f.returns {
                        hdr.visit_expr(ret);
                    }
                    *self.unhooked |= hdr.has_unhooked_env;
                    self.top_access.merge(&hdr.access);
                    let qn = cls
                        .map(|p| format!("{p}.{}", f.name.as_str()))
                        .unwrap_or_else(|| f.name.as_str().to_string());
                    let mut fv = base.clone_aliases();
                    for bs in &f.body {
                        fv.visit_stmt(bs);
                        if matches!(fv.access, EnvAccess::All) {
                            break;
                        }
                    }
                    *self.unhooked |= fv.has_unhooked_env;
                    if !matches!(fv.access, EnvAccess::None) {
                        self.sym_access.entry(qn).or_default().merge(&fv.access);
                    }
                }
                Stmt::ClassDef(c) => {
                    let mut hdr = base.clone_aliases();
                    for d in &c.decorator_list {
                        hdr.visit_expr(&d.expression);
                    }
                    if let Some(ref args) = c.arguments {
                        for a in &args.args {
                            hdr.visit_expr(a);
                        }
                        for kw in &args.keywords {
                            hdr.visit_expr(&kw.value);
                        }
                    }
                    *self.unhooked |= hdr.has_unhooked_env;
                    self.top_access.merge(&hdr.access);
                    let next = cls
                        .map(|p| format!("{p}.{}", c.name.as_str()))
                        .unwrap_or_else(|| c.name.as_str().to_string());
                    let mut cls_aliases = base.clone_aliases();
                    collect_aliases_pass(&c.body, &mut cls_aliases);
                    *self.unhooked |= cls_aliases.has_unhooked_env;
                    for bs in &c.body {
                        self.walk(bs, Some(&next), &cls_aliases);
                    }
                }
                Stmt::If(i) => {
                    let mut tv = base.clone_aliases();
                    tv.visit_expr(&i.test);
                    *self.unhooked |= tv.has_unhooked_env;
                    self.top_access.merge(&tv.access);
                    for bs in &i.body {
                        self.walk(bs, cls, base);
                    }
                    for cl in &i.elif_else_clauses {
                        if let Some(ref t) = cl.test {
                            let mut cv = base.clone_aliases();
                            cv.visit_expr(t);
                            *self.unhooked |= cv.has_unhooked_env;
                            self.top_access.merge(&cv.access);
                        }
                        for bs in &cl.body {
                            self.walk(bs, cls, base);
                        }
                    }
                }
                Stmt::Try(t) => {
                    for bs in &t.body {
                        self.walk(bs, cls, base);
                    }
                    for h in &t.handlers {
                        let heki_ast::raw_ast::ExceptHandler::ExceptHandler(eh) = h;
                        if let Some(ref ty) = eh.type_ {
                            let mut hv = base.clone_aliases();
                            hv.visit_expr(ty);
                            *self.unhooked |= hv.has_unhooked_env;
                            self.top_access.merge(&hv.access);
                        }
                        for bs in &eh.body {
                            self.walk(bs, cls, base);
                        }
                    }
                    for bs in &t.orelse {
                        self.walk(bs, cls, base);
                    }
                    for bs in &t.finalbody {
                        self.walk(bs, cls, base);
                    }
                }
                Stmt::With(w) => {
                    let mut wv = base.clone_aliases();
                    for item in &w.items {
                        wv.visit_expr(&item.context_expr);
                    }
                    *self.unhooked |= wv.has_unhooked_env;
                    self.top_access.merge(&wv.access);
                    for bs in &w.body {
                        self.walk(bs, cls, base);
                    }
                }
                _ => {
                    let mut tv = base.clone_aliases();
                    tv.visit_stmt(stmt);
                    *self.unhooked |= tv.has_unhooked_env;
                    self.top_access.merge(&tv.access);
                }
            }
        }
    }

    let mut base_aliases = EnvVisitor {
        os_aliases: FxHashSet::default(),
        environ_aliases: FxHashSet::default(),
        getenv_aliases: FxHashSet::default(),
        access: EnvAccess::None,
        has_unhooked_env: false,
    };
    collect_aliases_pass(stmts, &mut base_aliases);
    let mut top_access = EnvAccess::None;
    let mut sym_access = BTreeMap::new();
    let mut has_unhooked_env = base_aliases.has_unhooked_env;
    let mut walker = ScopedEnvWalker {
        top_access: &mut top_access,
        sym_access: &mut sym_access,
        unhooked: &mut has_unhooked_env,
    };
    for s in stmts {
        walker.walk(s, None, &base_aliases);
    }
    (top_access, sym_access, has_unhooked_env)
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

pub fn normalize_rel_path(root: &Path, raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let root_canon = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let p = Path::new(trimmed);
    let joined = if p.is_absolute() {
        p.to_path_buf()
    } else {
        root.join(p)
    };
    let resolved = std::fs::canonicalize(&joined).unwrap_or_else(|_| normalize_lexical(&joined));
    let rel_buf = resolved
        .strip_prefix(&root_canon)
        .or_else(|_| resolved.strip_prefix(root))
        .unwrap_or(&resolved);
    let mut s = rel_buf.to_string_lossy().replace('\\', "/");
    while let Some(rest) = s.strip_prefix("./") {
        s = rest.to_string();
    }
    (!s.is_empty()).then_some(s)
}

/// Validate and collect canonical file-local `--test-part=BASE@K/N` entries.
/// Returns `None` if any `--test-part` token is malformed or does not resolve to an existing
/// `.py` file under `root` (fail-closed).
pub fn validate_and_collect_test_parts(
    root: &Path,
    tokens: &[String],
    out: &mut BTreeSet<String>,
) -> Option<()> {
    let mut i = 0usize;
    while i < tokens.len() {
        let tok = tokens[i].as_str();
        let val_opt = if let Some(v) = tok.strip_prefix("--test-part=") {
            Some(v)
        } else if tok == "--test-part" {
            i += 1;
            Some(tokens.get(i)?.as_str())
        } else {
            None
        };
        if let Some(val) = val_opt {
            let (base, frac) = val.split_once('@')?;
            let (k_s, n_s) = frac.split_once('/')?;
            let k: usize = k_s.parse().ok()?;
            let n: usize = n_s.parse().ok()?;
            if n == 0 || k == 0 || k > n {
                return None;
            }
            let file_part = base.split("::").next().unwrap_or(base);
            let norm = normalize_rel_path(root, file_part)?;
            if !norm.ends_with(".py")
                || norm.starts_with("../")
                || Path::new(&norm).is_absolute()
                || !root.join(&norm).is_file()
            {
                return None;
            }
            out.insert(norm);
        }
        i += 1;
    }
    Some(())
}

fn merge_binary_env_keys(
    access: &mut EnvAccess,
    used_binaries: &[super::super::UsedBinaryEntry],
    current_user_env: &BTreeMap<String, String>,
    tracked_env_values: &BTreeMap<String, Option<String>>,
) {
    if used_binaries.is_empty() {
        return;
    }
    for fixed in ["NO_COLOR", "FORCE_COLOR", "XDG_CONFIG_HOME"] {
        access.insert_key(fixed.to_string());
    }
    let prefixes: Vec<String> = used_binaries
        .iter()
        .filter_map(|entry| {
            let base = entry
                .path
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(&entry.path)
                .trim();
            let stem = base
                .strip_suffix(".exe")
                .or_else(|| base.strip_suffix(".EXE"))
                .unwrap_or(base);
            let clean: String = stem
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() {
                        c.to_ascii_uppercase()
                    } else {
                        '_'
                    }
                })
                .collect();
            (!clean.is_empty()).then(|| format!("{clean}_"))
        })
        .collect();
    for k in current_user_env.keys().chain(tracked_env_values.keys()) {
        if prefixes.iter().any(|p| k.starts_with(p)) {
            access.insert_key(k.clone());
        }
    }
}

pub fn compute_scope_env_access(
    conftest_rels: &BTreeMap<String, String>,
    global_collection_symbols: &[(String, String)],
    fps: &BTreeMap<String, ModuleFp>,
    env_deps: &CollectionEnvDeps,
    has_scope_env: bool,
) -> EnvAccess {
    if env_deps.global_all {
        return EnvAccess::All;
    }
    let mut access = EnvAccess::None;
    for k in &env_deps.global_keys {
        access.insert_key(k.clone());
    }
    for cf in conftest_rels.keys() {
        if let Some(m) = fps.get(cf)
            && (!has_scope_env || m.has_unhooked_env)
        {
            access.merge(&m.top_level_env_access);
            for (qn, ea) in &m.symbol_env_access {
                if qn.starts_with("pytest_") {
                    access.merge(ea);
                }
            }
        }
    }
    for (mrel, qn) in global_collection_symbols {
        if let Some(m) = fps.get(mrel)
            && (!has_scope_env || m.has_unhooked_env)
        {
            access.merge(&m.top_level_env_access);
            if let Some(ea) = m.symbol_env_access.get(qn) {
                access.merge(ea);
            }
        }
    }
    access
}

#[allow(clippy::too_many_arguments)]
pub fn compute_capsule_env_access(
    cap: &super::super::CapsuleRecord,
    eff_mods: &BTreeSet<String>,
    ancestors: &[&str],
    old_fps: &BTreeMap<String, ModuleFp>,
    new_fps: &BTreeMap<String, ModuleFp>,
    current_user_env: &BTreeMap<String, String>,
    env_deps: &CollectionEnvDeps,
) -> EnvAccess {
    let mut access = EnvAccess::None;
    if cap.runtime_env_all || env_deps.global_all {
        access = EnvAccess::All;
    } else {
        for k in cap.runtime_env_keys.iter().chain(&env_deps.global_keys) {
            access.insert_key(k.clone());
        }
    }
    for mrel in eff_mods {
        if env_deps.module_all.contains(mrel) {
            access = EnvAccess::All;
        } else if let Some(ks) = env_deps.module_keys.get(mrel) {
            for k in ks {
                access.insert_key(k.clone());
            }
        }
    }
    for mrel in eff_mods {
        if let Some(m) = old_fps.get(mrel)
            && (!cap.has_recorded_env || m.has_unhooked_env)
        {
            access.merge(&m.top_level_env_access);
        }
        if let Some(m) = new_fps.get(mrel)
            && (!cap.has_recorded_env || m.has_unhooked_env)
        {
            access.merge(&m.top_level_env_access);
        }
    }
    for cf in ancestors {
        for m in [old_fps.get(*cf), new_fps.get(*cf)].into_iter().flatten() {
            if !cap.has_recorded_env || m.has_unhooked_env {
                access.merge(&m.top_level_env_access);
                for (qn, ea) in &m.symbol_env_access {
                    if qn.starts_with("pytest_") {
                        access.merge(ea);
                    }
                }
            }
        }
    }
    if cap.touched_symbols.is_empty() {
        if let Some(m) = old_fps.get(&cap.test_file)
            && (!cap.has_recorded_env || m.has_unhooked_env)
        {
            access.merge(&m.env_access);
        }
        if let Some(m) = new_fps.get(&cap.test_file)
            && (!cap.has_recorded_env || m.has_unhooked_env)
        {
            access.merge(&m.env_access);
        }
    } else {
        for (mrel, qn) in &cap.touched_symbols {
            if let Some(m) = old_fps.get(mrel)
                && (!cap.has_recorded_env || m.has_unhooked_env)
                && let Some(ea) = m.symbol_env_access.get(qn)
            {
                access.merge(ea);
            }
            if let Some(m) = new_fps.get(mrel)
                && (!cap.has_recorded_env || m.has_unhooked_env)
                && let Some(ea) = m.symbol_env_access.get(qn)
            {
                access.merge(ea);
            }
        }
    }
    merge_binary_env_keys(
        &mut access,
        &cap.used_binaries,
        current_user_env,
        &cap.tracked_env_values,
    );
    access
}

fn hash_env_val(val: &str) -> String {
    format!("blake3:{}", blake3::hash(val.as_bytes()).to_hex())
}

pub fn snapshot_env_values(
    access: &EnvAccess,
    current_user_env: &BTreeMap<String, String>,
) -> BTreeMap<String, Option<String>> {
    match access {
        EnvAccess::Keys(keys) => keys
            .iter()
            .map(|k| (k.clone(), current_user_env.get(k).map(|v| hash_env_val(v))))
            .collect(),
        EnvAccess::None | EnvAccess::All => BTreeMap::new(),
    }
}

pub fn env_values_match(
    access: &EnvAccess,
    has_recorded_env: bool,
    recorded_all_env_hash: &str,
    tracked_env_values: &BTreeMap<String, Option<String>>,
    current_user_env: &BTreeMap<String, String>,
    current_all_env_hash: &str,
) -> bool {
    if !has_recorded_env {
        return false;
    }
    match access {
        EnvAccess::None => true,
        EnvAccess::All => recorded_all_env_hash == current_all_env_hash,
        EnvAccess::Keys(keys) => keys.iter().all(|k| {
            let cur_digest = current_user_env.get(k).map(|v| hash_env_val(v));
            tracked_env_values
                .get(k)
                .is_some_and(|recorded| recorded.as_deref() == cur_digest.as_deref())
        }),
    }
}
