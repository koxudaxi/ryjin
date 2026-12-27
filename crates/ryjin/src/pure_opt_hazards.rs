//! AST hazard scanners for process-global and cross-test state mutations.

use heki_ast::raw_ast::{ExceptHandler, Expr, Stmt};
use rustc_hash::FxHashSet;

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

#[derive(Default)]
struct EnvModMutationScanner {
    os_aliases: FxHashSet<String>,
    sys_aliases: FxHashSet<String>,
    env_aliases: FxHashSet<String>,
    mod_aliases: FxHashSet<String>,
    mutates_env: bool,
    mutates_sys_modules: bool,
    fn_depth: usize,
    finally_depth: usize,
    pending_dyn_writes: FxHashSet<String>,
    has_untrackable_dyn_write: bool,
    has_unpaired_pop_outside_finally: bool,
}

impl EnvModMutationScanner {
    fn classify_target(&self, expr: &Expr) -> (bool, bool) {
        match expr {
            Expr::Attribute(attr) => match &*attr.value {
                Expr::Name(base) => {
                    let is_env = attr.attr.as_str() == "environ"
                        && (base.id.as_str() == "os" || self.os_aliases.contains(base.id.as_str()));
                    let is_mod = attr.attr.as_str() == "modules"
                        && (base.id.as_str() == "sys"
                            || self.sys_aliases.contains(base.id.as_str()));
                    (is_env, is_mod)
                }
                _ => (false, false),
            },
            Expr::Name(n) => (
                self.env_aliases.contains(n.id.as_str()),
                self.mod_aliases.contains(n.id.as_str()),
            ),
            _ => (false, false),
        }
    }

    fn scan_mutation_target(&mut self, expr: &Expr, allow_dyn_mod_write: bool) {
        match expr {
            Expr::Subscript(sub) => {
                let (is_env, is_mod) = self.classify_target(&sub.value);
                self.mutates_env |= is_env;
                if is_mod {
                    if allow_dyn_mod_write && self.fn_depth > 0 && !is_static_module_key(&sub.slice)
                    {
                        if let Expr::Name(n) = &*sub.slice {
                            self.pending_dyn_writes.insert(n.id.to_string());
                        } else {
                            self.has_untrackable_dyn_write = true;
                        }
                    } else {
                        self.mutates_sys_modules = true;
                    }
                }
                heki_ast::raw_ast::visitor::Visitor::visit_expr(self, &sub.slice);
            }
            Expr::Tuple(t) => t
                .elts
                .iter()
                .for_each(|e| self.scan_mutation_target(e, allow_dyn_mod_write)),
            Expr::List(l) => l
                .elts
                .iter()
                .for_each(|e| self.scan_mutation_target(e, allow_dyn_mod_write)),
            Expr::Starred(s) => self.scan_mutation_target(&s.value, allow_dyn_mod_write),
            _ => {}
        }
    }
}

impl<'a> heki_ast::raw_ast::visitor::Visitor<'a> for EnvModMutationScanner {
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        match stmt {
            Stmt::Import(im) => {
                for alias in &im.names {
                    let bound = alias
                        .asname
                        .as_ref()
                        .map(|a| a.as_str())
                        .unwrap_or_else(|| alias.name.split('.').next().unwrap_or(""));
                    if alias.name.as_str() == "os" {
                        self.os_aliases.insert(bound.to_string());
                    } else if alias.name.as_str() == "sys" {
                        self.sys_aliases.insert(bound.to_string());
                    }
                }
            }
            Stmt::ImportFrom(im) => {
                if im.level == 0 {
                    for alias in &im.names {
                        let bound = alias.asname.as_ref().unwrap_or(&alias.name).as_str();
                        if im.module.as_deref() == Some("os") && alias.name.as_str() == "environ" {
                            self.env_aliases.insert(bound.to_string());
                        } else if im.module.as_deref() == Some("sys")
                            && alias.name.as_str() == "modules"
                        {
                            self.mod_aliases.insert(bound.to_string());
                        }
                    }
                }
            }
            Stmt::FunctionDef(f) => {
                if f.decorator_list
                    .iter()
                    .any(|d| is_run_in_subprocess_expr(&d.expression))
                {
                    return;
                }
                let saved = (
                    self.os_aliases.clone(),
                    self.sys_aliases.clone(),
                    self.env_aliases.clone(),
                    self.mod_aliases.clone(),
                );
                let top_fn = self.fn_depth == 0;
                if top_fn {
                    self.pending_dyn_writes.clear();
                    self.has_untrackable_dyn_write = false;
                    self.has_unpaired_pop_outside_finally = false;
                }
                self.fn_depth += 1;
                heki_ast::raw_ast::visitor::walk_stmt(self, stmt);
                self.fn_depth -= 1;
                if top_fn
                    && (!self.pending_dyn_writes.is_empty()
                        || self.has_untrackable_dyn_write
                        || self.has_unpaired_pop_outside_finally)
                {
                    self.mutates_sys_modules = true;
                }
                (
                    self.os_aliases,
                    self.sys_aliases,
                    self.env_aliases,
                    self.mod_aliases,
                ) = saved;
            }
            Stmt::ClassDef(_) => {
                let saved = (
                    self.os_aliases.clone(),
                    self.sys_aliases.clone(),
                    self.env_aliases.clone(),
                    self.mod_aliases.clone(),
                );
                heki_ast::raw_ast::visitor::walk_stmt(self, stmt);
                (
                    self.os_aliases,
                    self.sys_aliases,
                    self.env_aliases,
                    self.mod_aliases,
                ) = saved;
            }
            Stmt::Try(t) => {
                t.body.iter().for_each(|s| self.visit_stmt(s));
                t.handlers
                    .iter()
                    .for_each(|h| heki_ast::raw_ast::visitor::walk_except_handler(self, h));
                t.orelse.iter().for_each(|s| self.visit_stmt(s));
                self.finally_depth += 1;
                t.finalbody.iter().for_each(|s| self.visit_stmt(s));
                self.finally_depth -= 1;
            }
            Stmt::Assign(a) => {
                a.targets
                    .iter()
                    .for_each(|t| self.scan_mutation_target(t, true));
                self.visit_expr(&a.value);
            }
            Stmt::AugAssign(a) => {
                let (is_env, is_mod) = self.classify_target(&a.target);
                self.mutates_env |= is_env;
                self.mutates_sys_modules |= is_mod;
                self.scan_mutation_target(&a.target, false);
                self.visit_expr(&a.value);
            }
            Stmt::AnnAssign(a) => {
                if let Some(ref val) = a.value {
                    self.scan_mutation_target(&a.target, true);
                    self.visit_expr(val);
                }
            }
            Stmt::Delete(d) => {
                d.targets
                    .iter()
                    .for_each(|t| self.scan_mutation_target(t, false));
            }
            _ => heki_ast::raw_ast::visitor::walk_stmt(self, stmt),
        }
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        if let Expr::Call(call) = expr
            && let Expr::Attribute(attr) = &*call.func
            && matches!(
                attr.attr.as_str(),
                "update"
                    | "pop"
                    | "setdefault"
                    | "clear"
                    | "popitem"
                    | "__setitem__"
                    | "__delitem__"
                    | "__ior__"
            )
        {
            let (is_env, is_mod) = self.classify_target(&attr.value);
            self.mutates_env |= is_env;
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
                    self.mutates_sys_modules = true;
                }
            }
        }
        heki_ast::raw_ast::visitor::walk_expr(self, expr);
    }
}

fn scan_process_and_module_mutations(stmts: &[Stmt]) -> (bool, bool) {
    let mut scanner = EnvModMutationScanner::default();
    for s in stmts {
        heki_ast::raw_ast::visitor::Visitor::visit_stmt(&mut scanner, s);
    }
    (scanner.mutates_env, scanner.mutates_sys_modules)
}

pub(super) fn classify_hazard_flags(
    src: &str,
    parsed: Option<&heki_ast::ParsedModule>,
) -> (bool, bool) {
    let (mut_env, mut_sys_mod) = parsed
        .map(|m| scan_process_and_module_mutations(m.suite()))
        .unwrap_or((false, false));

    let proc_global_hazard = mut_env
        || src.contains("os.umask(")
        || src.contains("os.chdir(")
        || src.contains("monkeypatch.chdir(")
        || src.contains("monkeypatch.setenv(")
        || src.contains("monkeypatch.delenv(")
        || src.contains("os.putenv(")
        || src.contains("os.unsetenv(")
        || src.contains("tracemalloc")
        || src.contains("faulthandler")
        || src.contains("time_machine")
        || src.contains("_time_machine")
        || src.contains("pytester")
        || src.contains("testdir");

    let stateful_order_locked = mut_env
        || mut_sys_mod
        || src.contains("os.chdir(")
        || src.contains("os.umask(")
        || parsed.is_some_and(|m| {
            suite_has_global_stmt(m.suite())
                || crate::io_lanes::suite_mutates_module_vars(m.suite())
        });

    (proc_global_hazard, stateful_order_locked)
}

fn suite_has_global_stmt(stmts: &[Stmt]) -> bool {
    for s in stmts {
        match s {
            Stmt::Global(_) => return true,
            Stmt::FunctionDef(f) if suite_has_global_stmt(&f.body) => return true,
            Stmt::ClassDef(c) if suite_has_global_stmt(&c.body) => return true,
            Stmt::If(i) => {
                if suite_has_global_stmt(&i.body)
                    || i.elif_else_clauses
                        .iter()
                        .any(|c| suite_has_global_stmt(&c.body))
                {
                    return true;
                }
            }
            Stmt::For(f) if suite_has_global_stmt(&f.body) || suite_has_global_stmt(&f.orelse) => {
                return true;
            }
            Stmt::While(w)
                if suite_has_global_stmt(&w.body) || suite_has_global_stmt(&w.orelse) =>
            {
                return true;
            }
            Stmt::With(w) if suite_has_global_stmt(&w.body) => return true,
            Stmt::Try(t) => {
                if suite_has_global_stmt(&t.body)
                    || suite_has_global_stmt(&t.orelse)
                    || suite_has_global_stmt(&t.finalbody)
                    || t.handlers.iter().any(|h| {
                        let ExceptHandler::ExceptHandler(eh) = h;
                        suite_has_global_stmt(&eh.body)
                    })
                {
                    return true;
                }
            }
            Stmt::Match(m) if m.cases.iter().any(|c| suite_has_global_stmt(&c.body)) => {
                return true;
            }
            _ => {}
        }
    }
    false
}
