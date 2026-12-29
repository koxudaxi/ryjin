//! Symbol-scoped nondeterminism classification for `--replay-cache`.
//!
//! Splits `NON_DETERMINISTIC_CALLS` into RNG/entropy, wall-clock, and monotonic
//! timer buckets so telemetry calls in shared helpers do not deny replay of
//! unrelated deterministic tests while assertions on clocks, RNG, and unmocked
//! wall-clock reads fail closed.

use super::ModuleFp;
use crate::semantic_hazards::NON_DETERMINISTIC_CALLS;
use heki_ast::raw_ast::visitor::{self, Visitor};
use heki_ast::raw_ast::{Decorator, Expr, Stmt};
use heki_semantic::SemanticModel;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleNondetInfo {
    #[serde(default)]
    pub top_level_nondet_rng: bool,
    #[serde(default)]
    pub top_level_nondet_wallclock: bool,
    #[serde(default)]
    pub top_level_nondet_timer: bool,
    #[serde(default)]
    pub nondet_rng_symbols: BTreeSet<String>,
    #[serde(default)]
    pub nondet_wallclock_symbols: BTreeSet<String>,
    #[serde(default)]
    pub nondet_timer_assert_symbols: BTreeSet<String>,
    #[serde(default)]
    pub nondet_timer_symbols: BTreeSet<String>,
    #[serde(default)]
    pub defines_time_freezer: bool,
    #[serde(default)]
    pub autouse_time_freeze_fixtures: BTreeSet<String>,
}

impl ModuleNondetInfo {
    pub fn any_unmocked(&self) -> bool {
        self.top_level_nondet_rng
            || self.top_level_nondet_wallclock
            || self.top_level_nondet_timer
            || !self.nondet_rng_symbols.is_empty()
            || !self.nondet_wallclock_symbols.is_empty()
            || !self.nondet_timer_assert_symbols.is_empty()
            || !self.nondet_timer_symbols.is_empty()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NondetBucket {
    Rng,
    WallClock,
    Timer,
}

fn classify_nondet_call(dotted: &str) -> Option<NondetBucket> {
    if !NON_DETERMINISTIC_CALLS.contains(&dotted) {
        return None;
    }
    match dotted {
        "time.perf_counter" | "time.perf_counter_ns" | "time.monotonic" | "time.monotonic_ns" => {
            Some(NondetBucket::Timer)
        }
        "time.time"
        | "time.time_ns"
        | "datetime.now"
        | "datetime.utcnow"
        | "datetime.today"
        | "datetime.datetime.now"
        | "datetime.datetime.utcnow"
        | "datetime.date.today" => Some(NondetBucket::WallClock),
        _ => Some(NondetBucket::Rng),
    }
}

fn resolve_expr(expr: &Expr, aliases: &FxHashMap<String, String>) -> Option<String> {
    match expr {
        Expr::Name(n) => Some(
            aliases
                .get(n.id.as_str())
                .cloned()
                .unwrap_or_else(|| n.id.to_string()),
        ),
        Expr::Attribute(a) => Some(format!("{}.{}", resolve_expr(&a.value, aliases)?, a.attr)),
        _ => None,
    }
}

fn is_time_freezer_name(name: &str) -> bool {
    name == "time_machine"
        || name.starts_with("time_machine.")
        || name == "freezegun"
        || name.starts_with("freezegun.")
        || name == "freeze_time"
        || name.ends_with(".freeze_time")
}

fn is_autouse_fixture_decorator(dec: &Decorator, aliases: &FxHashMap<String, String>) -> bool {
    let Expr::Call(call) = &dec.expression else {
        return false;
    };
    let Some(name) = resolve_expr(&call.func, aliases) else {
        return false;
    };
    if name != "pytest.fixture" && name != "fixture" && !name.ends_with(".fixture") {
        return false;
    }
    call.arguments.keywords.iter().any(|kw| {
        kw.arg.as_ref().is_some_and(|a| a.as_str() == "autouse")
            && matches!(kw.value, Expr::BooleanLiteral(ref b) if b.value)
    })
}

fn has_autouse_time_freeze_with_yield(stmts: &[Stmt], aliases: &FxHashMap<String, String>) -> bool {
    struct UnconditionalFreezeChecker<'a> {
        aliases: &'a FxHashMap<String, String>,
        inside_freeze_with: bool,
        yield_count: usize,
        unfrozen_yield: bool,
        early_return: bool,
    }
    impl UnconditionalFreezeChecker<'_> {
        fn is_freeze_with(&self, w: &heki_ast::raw_ast::StmtWith) -> bool {
            w.items.iter().any(|item| {
                let Expr::Call(call) = &item.context_expr else {
                    return false;
                };
                let Some(name) = resolve_expr(&call.func, self.aliases) else {
                    return false;
                };
                if !is_time_freezer_name(&name) {
                    return false;
                }
                let ticks = call.arguments.keywords.iter().any(|kw| {
                    kw.arg.as_ref().is_some_and(|a| a.as_str() == "tick")
                        && matches!(kw.value, Expr::BooleanLiteral(ref b) if b.value)
                });
                !ticks
            })
        }
    }
    impl<'a> Visitor<'a> for UnconditionalFreezeChecker<'_> {
        fn visit_stmt(&mut self, stmt: &'a Stmt) {
            if matches!(stmt, Stmt::FunctionDef(_) | Stmt::ClassDef(_)) {
                return;
            }
            if let Stmt::Return(_) = stmt {
                if !self.inside_freeze_with {
                    self.early_return = true;
                }
                visitor::walk_stmt(self, stmt);
                return;
            }
            if let Stmt::With(w) = stmt {
                for item in &w.items {
                    self.visit_expr(&item.context_expr);
                }
                let prev = self.inside_freeze_with;
                if self.is_freeze_with(w) {
                    self.inside_freeze_with = true;
                }
                for body_stmt in &w.body {
                    self.visit_stmt(body_stmt);
                }
                self.inside_freeze_with = prev;
                return;
            }
            visitor::walk_stmt(self, stmt);
        }
        fn visit_expr(&mut self, expr: &'a Expr) {
            if matches!(expr, Expr::Lambda(_)) {
                return;
            }
            if matches!(expr, Expr::Yield(_) | Expr::YieldFrom(_)) {
                self.yield_count += 1;
                if !self.inside_freeze_with {
                    self.unfrozen_yield = true;
                }
            }
            visitor::walk_expr(self, expr);
        }
    }
    let mut checker = UnconditionalFreezeChecker {
        aliases,
        inside_freeze_with: false,
        yield_count: 0,
        unfrozen_yield: false,
        early_return: false,
    };
    for s in stmts {
        checker.visit_stmt(s);
    }
    checker.yield_count >= 1 && !checker.unfrozen_yield && !checker.early_return
}

#[derive(Default)]
struct ScopeResult {
    rng: bool,
    wallclock: bool,
    timer: bool,
    timer_affects_outcome: bool,
}

impl ScopeResult {
    fn merge(&mut self, other: &Self) {
        self.rng |= other.rng;
        self.wallclock |= other.wallclock;
        self.timer |= other.timer;
        self.timer_affects_outcome |= other.timer_affects_outcome;
    }
}

fn collect_param_names(params: &heki_ast::raw_ast::Parameters) -> FxHashSet<String> {
    let mut out = FxHashSet::default();
    for p in params
        .posonlyargs
        .iter()
        .chain(&params.args)
        .chain(&params.kwonlyargs)
    {
        out.insert(p.parameter.name.as_str().to_string());
    }
    if let Some(ref va) = params.vararg {
        out.insert(va.name.as_str().to_string());
    }
    if let Some(ref ka) = params.kwarg {
        out.insert(ka.name.as_str().to_string());
    }
    out
}

fn root_name_of_target(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::Name(n) => Some(n.id.as_str()),
        Expr::Attribute(a) => root_name_of_target(&a.value),
        Expr::Subscript(s) => root_name_of_target(&s.value),
        _ => None,
    }
}

fn collect_assigned_names(target: &Expr, out: &mut FxHashSet<String>) {
    match target {
        Expr::Name(n) => {
            out.insert(n.id.as_str().to_string());
        }
        Expr::Tuple(t) => {
            for e in &t.elts {
                collect_assigned_names(e, out);
            }
        }
        Expr::List(l) => {
            for e in &l.elts {
                collect_assigned_names(e, out);
            }
        }
        Expr::Starred(s) => collect_assigned_names(&s.value, out),
        _ => {}
    }
}

fn expr_contains_timer_or_tainted(
    expr: &Expr,
    aliases: &FxHashMap<String, String>,
    timer_vars: &FxHashSet<String>,
) -> bool {
    struct TaintFinder<'a> {
        aliases: &'a FxHashMap<String, String>,
        timer_vars: &'a FxHashSet<String>,
        found: bool,
    }
    impl<'a> Visitor<'a> for TaintFinder<'_> {
        fn visit_expr(&mut self, expr: &'a Expr) {
            if self.found || matches!(expr, Expr::Lambda(_)) {
                return;
            }
            if let Expr::Name(n) = expr
                && self.timer_vars.contains(n.id.as_str())
            {
                self.found = true;
                return;
            }
            if let Expr::Call(call) = expr
                && let Some(dotted) = resolve_expr(&call.func, self.aliases)
                && classify_nondet_call(&dotted) == Some(NondetBucket::Timer)
            {
                self.found = true;
                return;
            }
            visitor::walk_expr(self, expr);
        }
    }
    let mut finder = TaintFinder {
        aliases,
        timer_vars,
        found: false,
    };
    finder.visit_expr(expr);
    finder.found
}

struct ScopeCheck<'a> {
    aliases: &'a FxHashMap<String, String>,
    param_names: &'a FxHashSet<String>,
    nondet_calls: Vec<(String, NondetBucket)>,
    patched_targets: FxHashSet<String>,
    timer_vars: FxHashSet<String>,
    time_mocked: bool,
    has_assert: bool,
    returns_value: bool,
    branches_on_timer: bool,
    mutates_param_with_timer: bool,
}

impl ScopeCheck<'_> {
    fn check_param_target_mutation(&mut self, target: &Expr, value: &Expr) {
        if matches!(target, Expr::Attribute(_) | Expr::Subscript(_))
            && let Some(root) = root_name_of_target(target)
            && self.param_names.contains(root)
            && expr_contains_timer_or_tainted(value, self.aliases, &self.timer_vars)
        {
            self.mutates_param_with_timer = true;
        }
    }
}

impl<'a> Visitor<'a> for ScopeCheck<'_> {
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        if matches!(stmt, Stmt::FunctionDef(_) | Stmt::ClassDef(_)) {
            return;
        }
        match stmt {
            Stmt::Assert(_) => {
                self.has_assert = true;
            }
            Stmt::Return(r) => {
                if r.value.is_some() {
                    self.returns_value = true;
                }
            }
            Stmt::If(if_stmt) => {
                if expr_contains_timer_or_tainted(&if_stmt.test, self.aliases, &self.timer_vars) {
                    self.branches_on_timer = true;
                }
            }
            Stmt::While(while_stmt) => {
                if expr_contains_timer_or_tainted(&while_stmt.test, self.aliases, &self.timer_vars)
                {
                    self.branches_on_timer = true;
                }
            }
            Stmt::Raise(raise_stmt) => {
                if let Some(ref exc) = raise_stmt.exc
                    && expr_contains_timer_or_tainted(exc, self.aliases, &self.timer_vars)
                {
                    self.branches_on_timer = true;
                }
            }
            Stmt::Assign(a) => {
                if expr_contains_timer_or_tainted(&a.value, self.aliases, &self.timer_vars) {
                    for t in &a.targets {
                        collect_assigned_names(t, &mut self.timer_vars);
                        self.check_param_target_mutation(t, &a.value);
                    }
                }
            }
            Stmt::AnnAssign(a) => {
                if let Some(ref val) = a.value
                    && expr_contains_timer_or_tainted(val, self.aliases, &self.timer_vars)
                {
                    collect_assigned_names(&a.target, &mut self.timer_vars);
                    self.check_param_target_mutation(&a.target, val);
                }
            }
            Stmt::AugAssign(a)
                if expr_contains_timer_or_tainted(&a.value, self.aliases, &self.timer_vars) =>
            {
                collect_assigned_names(&a.target, &mut self.timer_vars);
                self.check_param_target_mutation(&a.target, &a.value);
            }
            _ => {}
        }
        visitor::walk_stmt(self, stmt);
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        match expr {
            Expr::Named(n) => {
                if expr_contains_timer_or_tainted(&n.value, self.aliases, &self.timer_vars) {
                    collect_assigned_names(&n.target, &mut self.timer_vars);
                }
            }
            Expr::Yield(y) => {
                if y.value.is_some() {
                    self.returns_value = true;
                }
            }
            Expr::YieldFrom(_) => {
                self.returns_value = true;
            }
            Expr::Compare(_) => {
                if expr_contains_timer_or_tainted(expr, self.aliases, &self.timer_vars) {
                    self.branches_on_timer = true;
                }
            }
            Expr::Name(n) => {
                if n.id.as_str() == "AssertionError" {
                    self.has_assert = true;
                }
            }
            Expr::Call(call) => {
                if let Expr::Attribute(attr) = call.func.as_ref()
                    && let Some(root) = root_name_of_target(&attr.value)
                    && self.param_names.contains(root)
                {
                    let has_tainted_arg = call
                        .arguments
                        .args
                        .iter()
                        .chain(call.arguments.keywords.iter().map(|kw| &kw.value))
                        .any(|arg| {
                            expr_contains_timer_or_tainted(arg, self.aliases, &self.timer_vars)
                        });
                    if has_tainted_arg {
                        self.mutates_param_with_timer = true;
                    }
                }
                if let Some(dotted) = resolve_expr(&call.func, self.aliases) {
                    if let Some(bucket) = classify_nondet_call(&dotted) {
                        self.nondet_calls.push((dotted.clone(), bucket));
                    }
                    if is_time_freezer_name(&dotted) {
                        self.time_mocked = true;
                    }
                    if dotted == "pytest.fail"
                        || dotted == "AssertionError"
                        || dotted == "builtins.AssertionError"
                        || (dotted.starts_with("self.assert") && dotted.len() > "self.assert".len())
                    {
                        self.has_assert = true;
                    }
                    if matches!(dotted.as_str(), "monkeypatch.setattr" | "mock.patch") {
                        if let Some(Expr::StringLiteral(s)) = call.arguments.args.first()
                            && call.arguments.args.len() >= 2
                        {
                            self.patched_targets.insert(s.value.to_str().to_string());
                        } else if call.arguments.args.len() >= 2
                            && let Some(obj) = resolve_expr(&call.arguments.args[0], self.aliases)
                            && let Expr::StringLiteral(attr) = &call.arguments.args[1]
                        {
                            self.patched_targets
                                .insert(format!("{obj}.{}", attr.value.to_str()));
                        }
                    }
                }
            }
            _ => {}
        }
        visitor::walk_expr(self, expr);
    }
}

fn check_scope(
    body: &[Stmt],
    decorators: &[Decorator],
    aliases: &FxHashMap<String, String>,
    param_names: &FxHashSet<String>,
) -> ScopeResult {
    let mut sc = ScopeCheck {
        aliases,
        param_names,
        nondet_calls: Vec::new(),
        patched_targets: FxHashSet::default(),
        timer_vars: FxHashSet::default(),
        time_mocked: false,
        has_assert: false,
        returns_value: false,
        branches_on_timer: false,
        mutates_param_with_timer: false,
    };
    for d in decorators {
        if let Some(name) = resolve_expr(&d.expression, aliases)
            && is_time_freezer_name(&name)
        {
            sc.time_mocked = true;
        }
        if let Expr::Call(c) = &d.expression
            && let Some(name) = resolve_expr(&c.func, aliases)
            && is_time_freezer_name(&name)
        {
            sc.time_mocked = true;
        }
    }
    for s in body {
        sc.visit_stmt(s);
    }
    let mut res = ScopeResult {
        timer_affects_outcome: sc.has_assert
            || sc.returns_value
            || sc.branches_on_timer
            || sc.mutates_param_with_timer,
        ..Default::default()
    };
    for (call_name, bucket) in &sc.nondet_calls {
        if sc.patched_targets.contains(call_name) {
            continue;
        }
        let is_time_call = call_name.starts_with("time.") || call_name.starts_with("datetime.");
        if sc.time_mocked && is_time_call {
            continue;
        }
        match bucket {
            NondetBucket::Rng => res.rng = true,
            NondetBucket::WallClock => res.wallclock = true,
            NondetBucket::Timer => res.timer = true,
        }
    }
    res
}

fn collect_nested_defs(
    stmts: &[Stmt],
    parent_decs: &[Decorator],
    aliases: &FxHashMap<String, String>,
    enclosing_params: &FxHashSet<String>,
    out: &mut ScopeResult,
) {
    for stmt in stmts {
        match stmt {
            Stmt::FunctionDef(f) => {
                let mut decs = parent_decs.to_vec();
                decs.extend(f.decorator_list.iter().cloned());
                let mut params = enclosing_params.clone();
                params.extend(collect_param_names(&f.parameters));
                out.merge(&check_scope(&f.body, &decs, aliases, &params));
                collect_nested_defs(&f.body, &[], aliases, &params, out);
            }
            Stmt::ClassDef(c) => {
                let mut decs = parent_decs.to_vec();
                decs.extend(c.decorator_list.iter().cloned());
                out.merge(&check_scope(&c.body, &decs, aliases, enclosing_params));
                collect_nested_defs(&c.body, &decs, aliases, enclosing_params, out);
            }
            _ => {}
        }
    }
}

pub fn analyze_module_nondet(stmts: &[Stmt], sem: &SemanticModel) -> ModuleNondetInfo {
    let mut base_aliases = FxHashMap::default();
    let mut defines_time_freezer = false;
    for imp in &sem.imports {
        if imp.level > 0 || imp.in_type_checking {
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
        if full == "time_machine"
            || full.starts_with("time_machine.")
            || full == "freezegun"
            || full.starts_with("freezegun.")
        {
            defines_time_freezer = true;
        }
        if imp.scope.0 == 0 && (imp.has_alias || imp.is_from) {
            base_aliases.insert(imp.bound_name.clone(), full);
        }
    }

    let mut info = ModuleNondetInfo {
        defines_time_freezer,
        ..Default::default()
    };

    let empty_params = FxHashSet::default();
    let top = check_scope(stmts, &[], &base_aliases, &empty_params);
    info.top_level_nondet_rng |= top.rng;
    info.top_level_nondet_wallclock |= top.wallclock;
    info.top_level_nondet_timer |= top.timer;

    fn record_symbol(info: &mut ModuleNondetInfo, qn: String, res: &ScopeResult) {
        if res.rng {
            info.nondet_rng_symbols.insert(qn.clone());
        }
        if res.wallclock {
            info.nondet_wallclock_symbols.insert(qn.clone());
        }
        if res.timer {
            if res.timer_affects_outcome {
                info.nondet_timer_assert_symbols.insert(qn);
            } else {
                info.nondet_timer_symbols.insert(qn);
            }
        }
    }

    fn walk_module_items(
        stmts: &[Stmt],
        class_prefix: Option<&str>,
        class_decs: &[Decorator],
        aliases: &FxHashMap<String, String>,
        info: &mut ModuleNondetInfo,
    ) {
        let empty_params = FxHashSet::default();
        for stmt in stmts {
            match stmt {
                Stmt::FunctionDef(f) => {
                    let qn = match class_prefix {
                        Some(p) => format!("{p}.{}", f.name.as_str()),
                        None => f.name.as_str().to_string(),
                    };
                    let mut decs = class_decs.to_vec();
                    decs.extend(f.decorator_list.iter().cloned());
                    if class_prefix.is_none()
                        && f.decorator_list
                            .iter()
                            .any(|d| is_autouse_fixture_decorator(d, aliases))
                        && has_autouse_time_freeze_with_yield(&f.body, aliases)
                    {
                        info.autouse_time_freeze_fixtures.insert(qn.clone());
                    }
                    let params = collect_param_names(&f.parameters);
                    let mut res = check_scope(&f.body, &decs, aliases, &params);
                    collect_nested_defs(&f.body, &[], aliases, &params, &mut res);
                    record_symbol(info, qn, &res);
                }
                Stmt::ClassDef(c) => {
                    let prefix = match class_prefix {
                        Some(p) => format!("{p}.{}", c.name.as_str()),
                        None => c.name.as_str().to_string(),
                    };
                    let mut decs = class_decs.to_vec();
                    decs.extend(c.decorator_list.iter().cloned());
                    let body_res = check_scope(&c.body, &decs, aliases, &empty_params);
                    info.top_level_nondet_rng |= body_res.rng;
                    info.top_level_nondet_wallclock |= body_res.wallclock;
                    info.top_level_nondet_timer |= body_res.timer;
                    walk_module_items(&c.body, Some(&prefix), &decs, aliases, info);
                }
                _ => {}
            }
        }
    }

    walk_module_items(stmts, None, &[], &base_aliases, &mut info);
    info
}

pub fn ancestor_conftest_rels<'a>(
    cap_test_file: &str,
    conftest_rels: &'a BTreeMap<String, String>,
) -> Vec<&'a str> {
    let mut out = Vec::new();
    if let Some((k, _)) = conftest_rels.get_key_value("conftest.py") {
        out.push(k.as_str());
    }
    let parts: Vec<&str> = cap_test_file.split('/').collect();
    if parts.len() > 1 {
        let mut dir = String::new();
        for seg in &parts[..parts.len() - 1] {
            if !dir.is_empty() {
                dir.push('/');
            }
            dir.push_str(seg);
            let cand = format!("{dir}/conftest.py");
            if let Some((k, _)) = conftest_rels.get_key_value(&cand) {
                out.push(k.as_str());
            }
        }
    }
    out
}

/// Return a concrete reason if a capsule executed or imported any unmocked
/// nondeterministic operation that should deny `--replay-cache` reuse.
pub fn explain_capsule_nondeterminism(
    cap_test_file: &str,
    touched_modules: &[String],
    touched_symbols: &[(String, String)],
    old_fps: &BTreeMap<String, ModuleFp>,
    new_fps: &BTreeMap<String, ModuleFp>,
    conftest_rels: &BTreeMap<String, String>,
) -> Option<String> {
    if touched_symbols.is_empty() {
        for (mrel, side) in std::iter::once(cap_test_file)
            .chain(touched_modules.iter().map(String::as_str))
            .flat_map(|m| [(m, old_fps.get(m)), (m, new_fps.get(m))])
        {
            if let Some(m) = side
                && m.uses_unmocked_nondeterminism
            {
                let bucket =
                    if m.nondet.top_level_nondet_rng || !m.nondet.nondet_rng_symbols.is_empty() {
                        "rng"
                    } else if m.nondet.top_level_nondet_wallclock
                        || !m.nondet.nondet_wallclock_symbols.is_empty()
                    {
                        "wall-clock"
                    } else {
                        "timer"
                    };
                return Some(format!("unmocked nondeterministic call: {mrel} ({bucket})"));
            }
        }
        return None;
    }

    let touched_set: FxHashSet<(&str, &str)> = touched_symbols
        .iter()
        .map(|(m, q)| (m.as_str(), q.as_str()))
        .collect();
    let ancestors = ancestor_conftest_rels(cap_test_file, conftest_rels);
    let ancestor_defines_freezer = ancestors.iter().any(|cf| {
        old_fps
            .get(*cf)
            .is_some_and(|m| m.nondet.defines_time_freezer)
            && new_fps
                .get(*cf)
                .is_some_and(|m| m.nondet.defines_time_freezer)
    });
    let wallclock_frozen_by_autouse = ancestor_defines_freezer
        && ancestors.iter().any(|cf| {
            let (Some(old_cf), Some(new_cf)) = (old_fps.get(*cf), new_fps.get(*cf)) else {
                return false;
            };
            old_cf.nondet.autouse_time_freeze_fixtures.iter().any(|fx| {
                new_cf.nondet.autouse_time_freeze_fixtures.contains(fx)
                    && touched_set.contains(&(*cf, fx.as_str()))
            })
        });

    for mrel in std::iter::once(cap_test_file).chain(touched_modules.iter().map(String::as_str)) {
        let (Some(old_m), Some(new_m)) = (old_fps.get(mrel), new_fps.get(mrel)) else {
            return Some(format!("missing fingerprint for module: {mrel}"));
        };
        if old_m.nondet.top_level_nondet_rng || new_m.nondet.top_level_nondet_rng {
            return Some(format!(
                "unmocked nondeterministic call: {mrel}::<module> (rng)"
            ));
        }
        if old_m.nondet.top_level_nondet_wallclock || new_m.nondet.top_level_nondet_wallclock {
            return Some(format!(
                "unmocked nondeterministic call: {mrel}::<module> (wall-clock)"
            ));
        }
        if mrel == cap_test_file
            && (old_m.nondet.top_level_nondet_timer || new_m.nondet.top_level_nondet_timer)
        {
            return Some(format!(
                "unmocked nondeterministic call: {mrel}::<module> (timer)"
            ));
        }
    }

    for (mrel, qn) in touched_symbols {
        let (Some(old_m), Some(new_m)) = (old_fps.get(mrel), new_fps.get(mrel)) else {
            continue;
        };
        if old_m.nondet.nondet_rng_symbols.contains(qn)
            || new_m.nondet.nondet_rng_symbols.contains(qn)
        {
            return Some(format!(
                "unmocked nondeterministic call: {mrel}::{qn} (rng)"
            ));
        }
        if old_m.nondet.nondet_timer_assert_symbols.contains(qn)
            || new_m.nondet.nondet_timer_assert_symbols.contains(qn)
        {
            return Some(format!(
                "unmocked nondeterministic call: {mrel}::{qn} (timer)"
            ));
        }
        if !wallclock_frozen_by_autouse
            && (old_m.nondet.nondet_wallclock_symbols.contains(qn)
                || new_m.nondet.nondet_wallclock_symbols.contains(qn))
        {
            return Some(format!(
                "unmocked nondeterministic call: {mrel}::{qn} (wall-clock)"
            ));
        }
        if mrel == cap_test_file
            && (old_m.nondet.nondet_timer_symbols.contains(qn)
                || new_m.nondet.nondet_timer_symbols.contains(qn))
        {
            return Some(format!(
                "unmocked nondeterministic call: {mrel}::{qn} (timer)"
            ));
        }
    }
    None
}

/// Return `true` if a capsule executed or imported any unmocked nondeterministic
/// operation that should deny `--replay-cache` reuse.
pub fn capsule_has_unmocked_nondeterminism(
    cap_test_file: &str,
    touched_modules: &[String],
    touched_symbols: &[(String, String)],
    old_fps: &BTreeMap<String, ModuleFp>,
    new_fps: &BTreeMap<String, ModuleFp>,
    conftest_rels: &BTreeMap<String, String>,
) -> bool {
    explain_capsule_nondeterminism(
        cap_test_file,
        touched_modules,
        touched_symbols,
        old_fps,
        new_fps,
        conftest_rels,
    )
    .is_some()
}
