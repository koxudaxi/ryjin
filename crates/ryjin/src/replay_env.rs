//! Alias-aware environment-read tracking, canonical target normalization,
//! and strict `--test-part` validation for `--replay-cache`.

use super::{ModuleFp, is_volatile_replay_env_key};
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

/// Return all current volatile CI/runner environment variables whose values
/// may affect test execution if a module reads them (excluding shell metadata).
pub fn capture_volatile_replay_env() -> BTreeMap<String, String> {
    std::env::vars()
        .filter(|(k, _)| {
            is_volatile_replay_env_key(k)
                && !matches!(
                    k.as_str(),
                    "_" | "SHLVL" | "PWD" | "OLDPWD" | "RYJIN_RPC_TOKEN"
                )
        })
        .collect()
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

pub(super) fn collect_env_access(stmts: &[Stmt], unsafe_ast_shift: bool) -> EnvAccess {
    if unsafe_ast_shift {
        return EnvAccess::All;
    }

    struct EnvVisitor {
        os_aliases: FxHashSet<String>,
        environ_aliases: FxHashSet<String>,
        getenv_aliases: FxHashSet<String>,
        access: EnvAccess,
    }

    impl EnvVisitor {
        fn is_os_expr(&self, expr: &Expr) -> bool {
            matches!(expr, Expr::Name(n) if self.os_aliases.contains(n.id.as_str()))
        }

        fn is_environ_expr(&self, expr: &Expr) -> bool {
            match expr {
                Expr::Name(n) => self.environ_aliases.contains(n.id.as_str()),
                Expr::Attribute(a) => a.attr.as_str() == "environ" && self.is_os_expr(&a.value),
                _ => false,
            }
        }

        fn is_getenv_expr(&self, expr: &Expr) -> bool {
            match expr {
                Expr::Name(n) => self.getenv_aliases.contains(n.id.as_str()),
                Expr::Attribute(a) => a.attr.as_str() == "getenv" && self.is_os_expr(&a.value),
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
            if let Some(Expr::StringLiteral(s)) = expr {
                self.access.insert_key(s.value.to_str().to_string());
            } else {
                self.access = EnvAccess::All;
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
                        for alias in &imp.names {
                            let local = alias
                                .asname
                                .as_ref()
                                .map(|a| a.as_str())
                                .unwrap_or(alias.name.as_str());
                            match alias.name.as_str() {
                                "*" => {
                                    self.environ_aliases.insert("environ".to_string());
                                    self.getenv_aliases.insert("getenv".to_string());
                                    self.os_aliases.insert("os".to_string());
                                }
                                "environ" | "environb" => {
                                    self.environ_aliases.insert(local.to_string());
                                }
                                "getenv" | "getenvb" => {
                                    self.getenv_aliases.insert(local.to_string());
                                }
                                "putenv" | "unsetenv" => {
                                    self.access = EnvAccess::All;
                                }
                                _ => {}
                            }
                        }
                    }
                }
                Stmt::Assign(a) => {
                    if a.targets.iter().any(|t| {
                        self.is_environ_expr(t)
                            || matches!(t, Expr::Subscript(s) if self.is_environ_expr(&s.value))
                    }) {
                        self.access = EnvAccess::All;
                        return;
                    }
                    visitor::walk_stmt(self, stmt);
                }
                Stmt::AugAssign(a) => {
                    if self.is_environ_expr(&a.target)
                        || matches!(&*a.target, Expr::Subscript(s) if self.is_environ_expr(&s.value))
                    {
                        self.access = EnvAccess::All;
                        return;
                    }
                    visitor::walk_stmt(self, stmt);
                }
                Stmt::Delete(d) => {
                    if d.targets.iter().any(|t| {
                        self.is_environ_expr(t)
                            || matches!(t, Expr::Subscript(s) if self.is_environ_expr(&s.value))
                    }) {
                        self.access = EnvAccess::All;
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

    let mut v = EnvVisitor {
        os_aliases: FxHashSet::default(),
        environ_aliases: FxHashSet::default(),
        getenv_aliases: FxHashSet::default(),
        access: EnvAccess::None,
    };
    for s in stmts {
        v.visit_stmt(s);
        if matches!(v.access, EnvAccess::All) {
            break;
        }
    }
    v.access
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

pub fn volatile_env_fresh(
    cap: &super::super::CapsuleRecord,
    old_fps: &BTreeMap<String, ModuleFp>,
    new_fps: &BTreeMap<String, ModuleFp>,
    conftest_rels: &BTreeMap<String, String>,
    current_volatile_env: &BTreeMap<String, String>,
) -> bool {
    if !cap.used_binaries.is_empty() {
        return cap.has_volatile_env && cap.volatile_env == *current_volatile_env;
    }
    let mut access = EnvAccess::None;
    for mrel in cap.touched_modules.iter().chain(conftest_rels.keys()) {
        if let Some(old_m) = old_fps.get(mrel) {
            access.merge(&old_m.env_access);
        }
        if let Some(new_m) = new_fps.get(mrel) {
            access.merge(&new_m.env_access);
        }
    }
    match access {
        EnvAccess::None => true,
        EnvAccess::All => cap.has_volatile_env && cap.volatile_env == *current_volatile_env,
        EnvAccess::Keys(keys) => {
            let needs_check = keys.iter().any(|k| is_volatile_replay_env_key(k));
            if !needs_check {
                return true;
            }
            cap.has_volatile_env
                && keys.iter().all(|k| {
                    !is_volatile_replay_env_key(k)
                        || cap.volatile_env.get(k) == current_volatile_env.get(k)
                })
        }
    }
}
