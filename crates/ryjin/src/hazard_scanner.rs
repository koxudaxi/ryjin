//! AST hazard visitor tracking process-global mutations, balanced per-function
//! `sys.modules` cleanup/restoration, and dynamic introspection.

use super::{
    DICT_MUT_METHODS, INTROSPECTION_NAMES, ModuleHazardFlags, NON_DETERMINISTIC_CALLS,
    PROC_GLOBAL_FIXTURE_NAMES, STATEFUL_FIXTURE_NAMES, collect_annotation_names,
    collect_type_params_names, is_run_in_subprocess_expr, is_static_module_key,
};
use heki_ast::Ranged;
use heki_ast::raw_ast::visitor::{self, Visitor};
use heki_ast::raw_ast::{Expr, Stmt};
use heki_semantic::SemanticModel;
use rustc_hash::{FxHashMap, FxHashSet};

fn dyn_mod_key(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Name(n) => Some(n.id.to_string()),
        Expr::Attribute(a) => Some(format!("{}.{}", dyn_mod_key(&a.value)?, a.attr)),
        _ => None,
    }
}

fn extract_for_iter_keys(expr: &Expr) -> Option<Vec<String>> {
    match expr {
        Expr::Tuple(t) => {
            let mut out = Vec::with_capacity(t.elts.len());
            for elt in &t.elts {
                let inner = match elt {
                    Expr::Starred(s) => s.value.as_ref(),
                    other => other,
                };
                out.push(dyn_mod_key(inner)?);
            }
            (!out.is_empty()).then_some(out)
        }
        Expr::List(l) => {
            let mut out = Vec::with_capacity(l.elts.len());
            for elt in &l.elts {
                let inner = match elt {
                    Expr::Starred(s) => s.value.as_ref(),
                    other => other,
                };
                out.push(dyn_mod_key(inner)?);
            }
            (!out.is_empty()).then_some(out)
        }
        other => dyn_mod_key(other).map(|k| vec![k]),
    }
}

pub(super) struct HazardScanner<'m> {
    pub(super) sem: &'m SemanticModel,
    pub(super) flags: ModuleHazardFlags,
    aliases: FxHashMap<String, String>,
    fn_depth: usize,
    finally_depth: usize,
    pending_dyn_writes: FxHashSet<String>,
    for_iter_keys: FxHashMap<String, Vec<String>>,
    for_iter_is_sys_modules: FxHashSet<String>,
    has_untrackable_dyn_write: bool,
    has_unpaired_pop_outside_finally: bool,
    pub(super) all_is_open: bool,
    pub(super) has_dynamic_eval_or_globals: bool,
    pub(super) non_tc_or_ann_names: FxHashSet<String>,
}

impl<'m> HazardScanner<'m> {
    pub(super) fn new(sem: &'m SemanticModel) -> Self {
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
            for_iter_keys: FxHashMap::default(),
            for_iter_is_sys_modules: FxHashSet::default(),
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

    fn is_sys_modules_iter(&self, expr: &Expr) -> bool {
        let mut cur = expr;
        loop {
            if self.is_env_or_sys_mod(cur).1 {
                return true;
            }
            match cur {
                Expr::Call(call) => match call.func.as_ref() {
                    Expr::Name(n)
                        if matches!(n.id.as_str(), "tuple" | "list" | "set" | "frozenset")
                            && call.arguments.args.len() == 1 =>
                    {
                        cur = &call.arguments.args[0];
                    }
                    Expr::Attribute(attr)
                        if matches!(attr.attr.as_str(), "copy" | "keys")
                            && call.arguments.args.is_empty() =>
                    {
                        cur = &attr.value;
                    }
                    _ => return false,
                },
                _ => return false,
            }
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
                        if let Expr::Name(n) = &*sub.slice
                            && let Some(keys) = self.for_iter_keys.get(n.id.as_str())
                        {
                            if keys.is_empty() {
                                self.has_untrackable_dyn_write = true;
                            } else {
                                self.pending_dyn_writes.extend(keys.iter().cloned());
                            }
                        } else if let Some(key) = dyn_mod_key(&sub.slice) {
                            self.pending_dyn_writes.insert(key);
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
                let saved_for_keys = self.for_iter_keys.clone();
                let saved_sys_iters = self.for_iter_is_sys_modules.clone();
                let top_fn = self.fn_depth == 0;
                if top_fn {
                    self.pending_dyn_writes.clear();
                    self.for_iter_keys.clear();
                    self.for_iter_is_sys_modules.clear();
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
                self.for_iter_keys = saved_for_keys;
                self.for_iter_is_sys_modules = saved_sys_iters;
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
            Stmt::For(f) => {
                self.visit_expr(&f.iter);
                let saved_keys = self.for_iter_keys.clone();
                let saved_sys_iters = self.for_iter_is_sys_modules.clone();
                if self.fn_depth > 0
                    && let Expr::Name(loop_var) = f.target.as_ref()
                {
                    let vname = loop_var.id.to_string();
                    if self.is_sys_modules_iter(&f.iter) {
                        self.for_iter_keys.remove(&vname);
                        self.for_iter_is_sys_modules.insert(vname);
                    } else if let Some(keys) = extract_for_iter_keys(&f.iter) {
                        self.for_iter_is_sys_modules.remove(&vname);
                        self.for_iter_keys.insert(vname, keys);
                    } else {
                        self.for_iter_keys.remove(&vname);
                        self.for_iter_is_sys_modules.remove(&vname);
                    }
                }
                f.body.iter().for_each(|s| self.visit_stmt(s));
                self.for_iter_keys = saved_keys;
                self.for_iter_is_sys_modules = saved_sys_iters;
                f.orelse.iter().for_each(|s| self.visit_stmt(s));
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
                                let first_arg = call.arguments.args.first();
                                if attr.attr.as_str() == "pop" && self.fn_depth > 0 {
                                    if self.finally_depth > 0 {
                                        if let Some(arg) = first_arg {
                                            if let Expr::Name(n) = arg
                                                && self
                                                    .for_iter_is_sys_modules
                                                    .contains(n.id.as_str())
                                            {
                                                self.flags
                                                    .insert(ModuleHazardFlags::MUTATES_SYS_MODULES);
                                            } else if let Expr::Name(n) = arg
                                                && let Some(keys) =
                                                    self.for_iter_keys.get(n.id.as_str())
                                            {
                                                for k in keys {
                                                    self.pending_dyn_writes.remove(k);
                                                }
                                            } else if let Some(k) = dyn_mod_key(arg) {
                                                self.pending_dyn_writes.remove(&k);
                                            } else {
                                                self.flags
                                                    .insert(ModuleHazardFlags::MUTATES_SYS_MODULES);
                                            }
                                        } else {
                                            self.flags
                                                .insert(ModuleHazardFlags::MUTATES_SYS_MODULES);
                                        }
                                    } else if let Some(arg) = first_arg
                                        && !is_static_module_key(arg)
                                    {
                                        if let Expr::Name(n) = arg
                                            && let Some(keys) =
                                                self.for_iter_keys.get(n.id.as_str())
                                        {
                                            let mut all_matched = !keys.is_empty();
                                            for k in keys {
                                                if !self.pending_dyn_writes.remove(k) {
                                                    all_matched = false;
                                                }
                                            }
                                            if !all_matched {
                                                self.has_unpaired_pop_outside_finally = true;
                                            }
                                        } else if let Some(k) = dyn_mod_key(arg) {
                                            if !self.pending_dyn_writes.remove(&k) {
                                                self.has_unpaired_pop_outside_finally = true;
                                            }
                                        } else {
                                            self.has_unpaired_pop_outside_finally = true;
                                        }
                                    } else {
                                        self.flags.insert(ModuleHazardFlags::MUTATES_SYS_MODULES);
                                    }
                                } else if attr.attr.as_str() == "setdefault"
                                    && self.fn_depth > 0
                                    && let Some(arg) = first_arg
                                    && !is_static_module_key(arg)
                                {
                                    if let Some(k) = dyn_mod_key(arg) {
                                        self.pending_dyn_writes.insert(k);
                                    } else {
                                        self.has_untrackable_dyn_write = true;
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
