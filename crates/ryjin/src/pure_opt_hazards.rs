//! AST hazard classification for process-global and cross-test state mutations,
//! delegated to `crate::semantic_hazards::analyze_module_hazards`.

use crate::semantic_hazards::{ModuleHazardFlags, analyze_module_hazards};
use heki_ast::Ranged;
use heki_ast::raw_ast::visitor::{self, Visitor};
use heki_ast::raw_ast::{Expr, Stmt};
use heki_env::{PythonVersion, RuntimeProfile};
use heki_semantic::{SemanticModel, analyze_module};
use rustc_hash::FxHashMap;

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

/// Checks whether a module performs mutations that are not automatically restored
/// by per-test pytest fixtures (`global`, direct `os.environ` writes, or direct
/// OS-process mutation calls such as `os.chdir`/`os.umask`/`os.putenv`).
struct UnrestoredStateScanner<'m> {
    sem: &'m SemanticModel,
    aliases: FxHashMap<String, String>,
    unrestored: bool,
}

impl<'m> UnrestoredStateScanner<'m> {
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
            aliases,
            unrestored: false,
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

    fn is_os_environ(&self, expr: &Expr) -> bool {
        self.resolve_dotted(expr).as_deref() == Some("os.environ")
    }

    fn scan_target(&mut self, expr: &Expr) {
        if self.unrestored {
            return;
        }
        match expr {
            Expr::Subscript(sub) => {
                if self.is_os_environ(&sub.value) {
                    self.unrestored = true;
                    return;
                }
                visitor::Visitor::visit_expr(self, &sub.slice);
            }
            Expr::Tuple(t) => t.elts.iter().for_each(|e| self.scan_target(e)),
            Expr::List(l) => l.elts.iter().for_each(|e| self.scan_target(e)),
            Expr::Starred(s) => self.scan_target(&s.value),
            _ => {}
        }
    }
}

impl<'a, 'm> Visitor<'a> for UnrestoredStateScanner<'m> {
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        if self.unrestored {
            return;
        }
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
                        self.aliases.insert(bound.to_string(), full);
                    }
                }
            }
            Stmt::Global(_) => {
                if !in_tc {
                    self.unrestored = true;
                }
            }
            Stmt::FunctionDef(f) => {
                for d in &f.decorator_list {
                    self.visit_expr(&d.expression);
                }
                for p in f
                    .parameters
                    .posonlyargs
                    .iter()
                    .chain(&f.parameters.args)
                    .chain(&f.parameters.kwonlyargs)
                {
                    if let Some(ref def) = p.default {
                        self.visit_expr(def);
                    }
                }
                if f.decorator_list
                    .iter()
                    .any(|d| is_run_in_subprocess_expr(&d.expression))
                {
                    return;
                }
                let saved = self.aliases.clone();
                f.body.iter().for_each(|s| self.visit_stmt(s));
                self.aliases = saved;
            }
            Stmt::ClassDef(_) => {
                let saved = self.aliases.clone();
                visitor::walk_stmt(self, stmt);
                self.aliases = saved;
            }
            Stmt::Assign(a) => {
                if !in_tc {
                    a.targets.iter().for_each(|t| self.scan_target(t));
                    self.visit_expr(&a.value);
                }
            }
            Stmt::AugAssign(a) => {
                if !in_tc {
                    if self.is_os_environ(&a.target) {
                        self.unrestored = true;
                        return;
                    }
                    self.scan_target(&a.target);
                    self.visit_expr(&a.value);
                }
            }
            Stmt::AnnAssign(a) => {
                if !in_tc && let Some(ref val) = a.value {
                    self.scan_target(&a.target);
                    self.visit_expr(val);
                }
            }
            Stmt::Delete(d) => {
                if !in_tc {
                    d.targets.iter().for_each(|t| self.scan_target(t));
                }
            }
            _ => visitor::walk_stmt(self, stmt),
        }
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        if self.unrestored {
            return;
        }
        let start = expr.range().start().to_u32();
        if !self.sem.in_type_checking(start)
            && let Expr::Call(call) = expr
        {
            if let Some(dotted) = self.resolve_dotted(&call.func)
                && matches!(
                    dotted.as_str(),
                    "os.chdir"
                        | "os.fchdir"
                        | "os.umask"
                        | "os.putenv"
                        | "os.unsetenv"
                        | "signal.signal"
                        | "locale.setlocale"
                )
            {
                self.unrestored = true;
                return;
            }
            if let Expr::Attribute(attr) = &*call.func
                && DICT_MUT_METHODS.contains(&attr.attr.as_str())
                && self.is_os_environ(&attr.value)
            {
                self.unrestored = true;
                return;
            }
        }
        visitor::walk_expr(self, expr);
    }
}

fn has_unrestored_state_mutation(stmts: &[Stmt], sem: &SemanticModel) -> bool {
    let mut scanner = UnrestoredStateScanner::new(sem);
    for stmt in stmts {
        scanner.visit_stmt(stmt);
        if scanner.unrestored {
            return true;
        }
    }
    false
}

#[allow(dead_code)]
pub(super) fn classify_hazard_flags(
    src: &str,
    parsed: Option<&heki_ast::ParsedModule>,
) -> (bool, bool) {
    classify_hazard_flags_with_profile(src, parsed, RuntimeProfile::from(PythonVersion::PY314))
}

pub(super) fn classify_hazard_flags_with_profile(
    src: &str,
    parsed: Option<&heki_ast::ParsedModule>,
    profile: RuntimeProfile,
) -> (bool, bool) {
    let Some(parsed) = parsed else {
        return (false, false);
    };
    let sem = analyze_module(parsed, src, profile);
    let flags = analyze_module_hazards(parsed, src, &sem).flags;
    let proc_global_hazard = flags.contains(ModuleHazardFlags::MUTATES_PROCESS_GLOBALS);
    let stateful_order_locked = flags.contains(ModuleHazardFlags::MUTATES_SYS_MODULES)
        || crate::io_lanes::suite_mutates_module_vars(parsed.suite())
        || ((proc_global_hazard || flags.contains(ModuleHazardFlags::MUTATES_GLOBAL_STATE))
            && has_unrestored_state_mutation(parsed.suite(), &sem));
    (proc_global_hazard, stateful_order_locked)
}
