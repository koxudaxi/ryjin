//! Pure semantic and static AST optimizations:
//! 3-valued static `-k`/`-m` filtering, zero-`assert` checks, chunked queue sizing,
//! and semantic AST early cutoff.

use crate::collector::read_norecursedirs;
use heki_ast::raw_ast::{ExceptHandler, Expr, Stmt};
use heki_ast::{parse_module, read_source};
use ignore::WalkBuilder;
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::time::Instant;

// 3-valued logic for static `-k` and `-m` file pruning.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KBool {
    True,
    False,
    Unknown,
}

impl KBool {
    #[allow(clippy::should_implement_trait)]
    pub fn not(self) -> Self {
        match self {
            Self::True => Self::False,
            Self::False => Self::True,
            Self::Unknown => Self::Unknown,
        }
    }

    pub fn and(self, rhs: Self) -> Self {
        match (self, rhs) {
            (Self::False, _) | (_, Self::False) => Self::False,
            (Self::True, Self::True) => Self::True,
            _ => Self::Unknown,
        }
    }

    pub fn or(self, rhs: Self) -> Self {
        match (self, rhs) {
            (Self::True, _) | (_, Self::True) => Self::True,
            (Self::False, Self::False) => Self::False,
            _ => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilterExpr {
    Atom(String),
    Not(Box<FilterExpr>),
    And(Box<FilterExpr>, Box<FilterExpr>),
    Or(Box<FilterExpr>, Box<FilterExpr>),
}

impl FilterExpr {
    pub fn eval3(&self, eval_atom: &impl Fn(&str) -> KBool) -> KBool {
        match self {
            Self::Atom(a) => eval_atom(a),
            Self::Not(sub) => sub.eval3(eval_atom).not(),
            Self::And(l, r) => l.eval3(eval_atom).and(r.eval3(eval_atom)),
            Self::Or(l, r) => l.eval3(eval_atom).or(r.eval3(eval_atom)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Tok {
    LParen,
    RParen,
    Not,
    And,
    Or,
    Ident(String),
}

fn tokenize_filter(input: &str) -> Vec<Tok> {
    let mut out = Vec::new();
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        if c == '(' {
            out.push(Tok::LParen);
            i += 1;
            continue;
        }
        if c == ')' {
            out.push(Tok::RParen);
            i += 1;
            continue;
        }
        let start = i;
        let mut bracket_depth = 0usize;
        while i < chars.len() {
            let ch = chars[i];
            if ch == '[' {
                bracket_depth += 1;
                i += 1;
                continue;
            }
            if ch == ']' {
                bracket_depth = bracket_depth.saturating_sub(1);
                i += 1;
                continue;
            }
            if bracket_depth == 0 && (ch.is_whitespace() || ch == '(' || ch == ')') {
                break;
            }
            i += 1;
        }
        let word: String = chars[start..i].iter().collect();
        match word.as_str() {
            "not" | "NOT" => out.push(Tok::Not),
            "and" | "AND" => out.push(Tok::And),
            "or" | "OR" => out.push(Tok::Or),
            _ => out.push(Tok::Ident(word)),
        }
    }
    out
}

struct Parser {
    toks: Vec<Tok>,
    pos: usize,
}

impl Parser {
    fn parse_or(&mut self) -> Option<FilterExpr> {
        let mut left = self.parse_and()?;
        while self.toks.get(self.pos) == Some(&Tok::Or) {
            self.pos += 1;
            let right = self.parse_and()?;
            left = FilterExpr::Or(Box::new(left), Box::new(right));
        }
        Some(left)
    }

    fn parse_and(&mut self) -> Option<FilterExpr> {
        let mut left = self.parse_not()?;
        while self.toks.get(self.pos) == Some(&Tok::And) {
            self.pos += 1;
            let right = self.parse_not()?;
            left = FilterExpr::And(Box::new(left), Box::new(right));
        }
        Some(left)
    }

    fn parse_not(&mut self) -> Option<FilterExpr> {
        if self.toks.get(self.pos) == Some(&Tok::Not) {
            self.pos += 1;
            let inner = self.parse_not()?;
            return Some(FilterExpr::Not(Box::new(inner)));
        }
        self.parse_primary()
    }

    fn parse_primary(&mut self) -> Option<FilterExpr> {
        match self.toks.get(self.pos)?.clone() {
            Tok::LParen => {
                self.pos += 1;
                let e = self.parse_or()?;
                if self.toks.get(self.pos) == Some(&Tok::RParen) {
                    self.pos += 1;
                    Some(e)
                } else {
                    None
                }
            }
            Tok::Ident(s) => {
                self.pos += 1;
                Some(FilterExpr::Atom(s))
            }
            _ => None,
        }
    }
}

pub fn parse_filter_expr(input: &str) -> Option<FilterExpr> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    let toks = tokenize_filter(trimmed);
    if toks.is_empty() {
        return None;
    }
    let mut p = Parser { toks, pos: 0 };
    let expr = p.parse_or()?;
    if p.pos == p.toks.len() {
        Some(expr)
    } else {
        None
    }
}

/// Extract default `-m <expr>` from `pyproject.toml` `addopts` when CLI `-m` is not passed.
pub fn read_pyproject_default_markexpr(root: &Path) -> Option<String> {
    let text = std::fs::read_to_string(root.join("pyproject.toml")).ok()?;
    let tbl = toml::from_str::<toml::Table>(&text).ok()?;
    let pytest_tbl = tbl.get("tool")?.get("pytest")?.as_table()?;
    let ini_tbl = pytest_tbl
        .get("ini_options")
        .and_then(|v| v.as_table())
        .unwrap_or(pytest_tbl);
    let addopts = ini_tbl.get("addopts")?;

    let tokens: Vec<String> = if let Some(arr) = addopts.as_array() {
        arr.iter()
            .filter_map(|v| v.as_str().map(ToOwned::to_owned))
            .collect()
    } else {
        let s = addopts.as_str()?;
        // Simple quote-aware split for strings like `-m 'not stress'`
        let mut out = Vec::new();
        let mut cur = String::new();
        let mut quote: Option<char> = None;
        for ch in s.chars() {
            match quote {
                Some(q) if ch == q => quote = None,
                Some(_) => cur.push(ch),
                None if ch == '\'' || ch == '"' => quote = Some(ch),
                None if ch.is_whitespace() => {
                    if !cur.is_empty() {
                        out.push(std::mem::take(&mut cur));
                    }
                }
                None => cur.push(ch),
            }
        }
        if !cur.is_empty() {
            out.push(cur);
        }
        out
    };

    for i in 0..tokens.len() {
        if tokens[i] == "-m" && i + 1 < tokens.len() {
            return Some(tokens[i + 1].clone());
        }
        if let Some(rest) = tokens[i].strip_prefix("-m=") {
            return Some(rest.to_string());
        }
    }
    None
}

// Zero-assert AST scan and module-level `pytestmark` extraction.

pub fn stmt_contains_assert(stmts: &[Stmt]) -> bool {
    for s in stmts {
        match s {
            Stmt::Assert(_) => return true,
            Stmt::FunctionDef(f) if stmt_contains_assert(&f.body) => return true,
            Stmt::ClassDef(c) if stmt_contains_assert(&c.body) => return true,
            Stmt::If(i) => {
                if stmt_contains_assert(&i.body)
                    || i.elif_else_clauses
                        .iter()
                        .any(|c| stmt_contains_assert(&c.body))
                {
                    return true;
                }
            }
            Stmt::For(f) if stmt_contains_assert(&f.body) || stmt_contains_assert(&f.orelse) => {
                return true;
            }
            Stmt::While(w) if stmt_contains_assert(&w.body) || stmt_contains_assert(&w.orelse) => {
                return true;
            }
            Stmt::With(w) if stmt_contains_assert(&w.body) => return true,
            Stmt::Try(t) => {
                if stmt_contains_assert(&t.body)
                    || stmt_contains_assert(&t.orelse)
                    || stmt_contains_assert(&t.finalbody)
                    || t.handlers.iter().any(|h| {
                        let ExceptHandler::ExceptHandler(eh) = h;
                        stmt_contains_assert(&eh.body)
                    })
                {
                    return true;
                }
            }
            Stmt::Match(m) if m.cases.iter().any(|c| stmt_contains_assert(&c.body)) => {
                return true;
            }
            _ => {}
        }
    }
    false
}

fn is_run_in_subprocess_expr(expr: &Expr) -> bool {
    match expr {
        Expr::Name(n) => n.id.as_str() == "run_in_subprocess",
        Expr::Attribute(a) => a.attr.as_str() == "run_in_subprocess",
        Expr::Call(c) => is_run_in_subprocess_expr(&c.func),
        _ => false,
    }
}

#[derive(Default)]
struct EnvModMutationScanner {
    os_aliases: FxHashSet<String>,
    sys_aliases: FxHashSet<String>,
    env_aliases: FxHashSet<String>,
    mod_aliases: FxHashSet<String>,
    mutates_env: bool,
    mutates_sys_modules: bool,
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

    fn scan_mutation_target(&mut self, expr: &Expr) {
        match expr {
            Expr::Subscript(sub) => {
                let (is_env, is_mod) = self.classify_target(&sub.value);
                self.mutates_env |= is_env;
                self.mutates_sys_modules |= is_mod;
                heki_ast::raw_ast::visitor::Visitor::visit_expr(self, &sub.slice);
            }
            Expr::Tuple(t) => {
                for elt in &t.elts {
                    self.scan_mutation_target(elt);
                }
            }
            Expr::List(l) => {
                for elt in &l.elts {
                    self.scan_mutation_target(elt);
                }
            }
            Expr::Starred(s) => self.scan_mutation_target(&s.value),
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
                heki_ast::raw_ast::visitor::walk_stmt(self, stmt);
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
            Stmt::Assign(a) => {
                for t in &a.targets {
                    self.scan_mutation_target(t);
                }
                self.visit_expr(&a.value);
            }
            Stmt::AugAssign(a) => {
                let (is_env, is_mod) = self.classify_target(&a.target);
                self.mutates_env |= is_env;
                self.mutates_sys_modules |= is_mod;
                self.scan_mutation_target(&a.target);
                self.visit_expr(&a.value);
            }
            Stmt::AnnAssign(a) => {
                if let Some(ref val) = a.value {
                    self.scan_mutation_target(&a.target);
                    self.visit_expr(val);
                }
            }
            Stmt::Delete(d) => {
                for t in &d.targets {
                    self.scan_mutation_target(t);
                }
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
            self.mutates_sys_modules |= is_mod;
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

fn classify_hazard_flags(src: &str, parsed: Option<&heki_ast::ParsedModule>) -> (bool, bool) {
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

fn collect_mark_names_from_expr(expr: &Expr, out: &mut FxHashSet<String>) {
    match expr {
        Expr::Attribute(attr) => {
            if let Expr::Attribute(inner) = &*attr.value
                && inner.attr.as_str() == "mark"
            {
                out.insert(attr.attr.to_string());
            }
        }
        Expr::Call(call) => {
            collect_mark_names_from_expr(&call.func, out);
        }
        Expr::List(lst) => {
            for elt in &lst.elts {
                collect_mark_names_from_expr(elt, out);
            }
        }
        Expr::Tuple(tup) => {
            for elt in &tup.elts {
                collect_mark_names_from_expr(elt, out);
            }
        }
        _ => {}
    }
}

fn extract_module_level_pytestmarks(stmts: &[Stmt]) -> FxHashSet<String> {
    let mut marks = FxHashSet::default();
    for st in stmts {
        if let Stmt::Assign(assign) = st {
            let is_pytestmark = assign
                .targets
                .iter()
                .any(|t| matches!(t, Expr::Name(n) if n.id.as_str() == "pytestmark"));
            if is_pytestmark {
                collect_mark_names_from_expr(&assign.value, &mut marks);
            }
        }
    }
    marks
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct PruneAuditSummary {
    pub elapsed_ms: f64,
    pub total_test_files: usize,
    pub surviving_test_files: Vec<String>,
    pub pruned_by_kleene: usize,
    pub zero_assert_files: Vec<String>,
    pub stateful_order_locked_files: Vec<String>,
    pub requires_process_isolation: bool,
    pub has_empty_snapshot_call: bool,
    pub uses_inline_snapshot: bool,
    pub has_async_tests: bool,
    pub uses_hypothesis: bool,
    pub classified_test_count: usize,
    pub async_io_test_count: usize,
    pub sync_io_test_count: usize,
    pub non_hermetic_async_io_test_count: usize,
    pub hermetic_async_files: Vec<String>,
}

pub fn audit_and_prune_test_files(
    root: &Path,
    targets: &[String],
    keyword: Option<&str>,
    markexpr: Option<&str>,
) -> PruneAuditSummary {
    audit_and_prune_test_files_with_ignores(root, targets, &[], keyword, markexpr)
}

pub fn audit_and_prune_test_files_with_ignores(
    root: &Path,
    targets: &[String],
    ignores: &[String],
    keyword: Option<&str>,
    markexpr: Option<&str>,
) -> PruneAuditSummary {
    audit_and_prune_test_files_with_opts(root, targets, ignores, &[], keyword, markexpr)
}

pub fn audit_and_prune_test_files_with_opts(
    root: &Path,
    targets: &[String],
    ignores: &[String],
    ignore_globs: &[String],
    keyword: Option<&str>,
    markexpr: Option<&str>,
) -> PruneAuditSummary {
    audit_and_prune_test_files_full(
        root,
        targets,
        ignores,
        ignore_globs,
        keyword,
        markexpr,
        None,
    )
}

pub fn audit_and_prune_test_files_full(
    root: &Path,
    targets: &[String],
    ignores: &[String],
    ignore_globs: &[String],
    keyword: Option<&str>,
    markexpr: Option<&str>,
    python_files: Option<&[String]>,
) -> PruneAuditSummary {
    let default_mark = read_pyproject_default_markexpr(root);
    audit_and_prune_test_files_scoped(
        root,
        targets,
        ignores,
        ignore_globs,
        keyword,
        markexpr,
        default_mark.as_deref(),
        python_files,
        None,
        None,
        false,
        true,
        true,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn audit_and_prune_test_files_scoped(
    root: &Path,
    targets: &[String],
    ignores: &[String],
    ignore_globs: &[String],
    keyword: Option<&str>,
    markexpr: Option<&str>,
    default_markexpr: Option<&str>,
    python_files: Option<&[String]>,
    testpaths: Option<&[String]>,
    norecursedirs_override: Option<&[String]>,
    doctest_modules: bool,
    allow_static_pruning: bool,
    targets_are_explicit: bool,
) -> PruneAuditSummary {
    let t0 = Instant::now();
    let norecurse = match norecursedirs_override {
        Some(pats) => crate::collector::build_norecursedirs_globset(pats),
        None => read_norecursedirs(root),
    };
    let effective_mark = markexpr
        .map(ToOwned::to_owned)
        .or_else(|| default_markexpr.map(ToOwned::to_owned));
    let kw_expr = keyword.and_then(parse_filter_expr);
    let mk_expr = effective_mark.as_deref().and_then(parse_filter_expr);

    let search_roots: Vec<PathBuf> = if targets.is_empty() {
        if let Some(tps) = testpaths.filter(|v| !v.is_empty()) {
            tps.iter()
                .map(|tp| {
                    let p = Path::new(tp);
                    if p.is_absolute() {
                        p.to_path_buf()
                    } else {
                        root.join(p)
                    }
                })
                .collect()
        } else {
            vec![root.to_path_buf()]
        }
    } else {
        targets
            .iter()
            .map(|t| {
                // Strip ::node_id suffix if user passed `tests/foo.py::test_bar`
                let file_part = t.split("::").next().unwrap_or(t);
                let p = Path::new(file_part);
                if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    root.join(p)
                }
            })
            .collect()
    };

    let has_explicit_node_ids = targets.iter().any(|t| t.contains("::"));
    let norm_ignores: Vec<String> = ignores
        .iter()
        .map(|ig| ig.trim_end_matches('/').replace('\\', "/"))
        .filter(|ig| !ig.is_empty())
        .collect();
    // Match pytest's `fnmatch.fnmatch(str(collection_path), pattern)` semantics rather than
    // globset's recursive `**/` behavior.
    let abs_ignore_globs: Vec<String> = ignore_globs
        .iter()
        .filter_map(|g| {
            let trimmed = g.trim();
            if trimmed.is_empty() {
                return None;
            }
            let abs_pat = if Path::new(trimmed).is_absolute() {
                PathBuf::from(trimmed)
            } else {
                std::path::absolute(root.join(trimmed)).unwrap_or_else(|_| root.join(trimmed))
            };
            Some(abs_pat.to_string_lossy().replace('\\', "/"))
        })
        .collect();
    let mut explicit_files = FxHashSet::default();
    let mut all_py = Vec::new();
    let mut ancestor_dirs: Vec<PathBuf> = Vec::new();
    for sroot in search_roots {
        ancestor_dirs.push(sroot.clone());
        if sroot.is_file() {
            if targets_are_explicit {
                explicit_files.insert(sroot.clone());
            }
            all_py.push(sroot);
            continue;
        }
        let root_c = root.to_path_buf();
        let norec_c = norecurse.clone();
        let norm_ignores_c = norm_ignores.clone();
        let ig_globs_c = abs_ignore_globs.clone();
        let walker = WalkBuilder::new(&sroot)
            .hidden(false)
            .git_ignore(true)
            .filter_entry(move |entry| {
                if entry.depth() == 0 {
                    return true;
                }
                let p = entry.path();
                let p_posix = p.to_string_lossy().replace('\\', "/");
                let rel = p
                    .strip_prefix(&root_c)
                    .unwrap_or(p)
                    .to_string_lossy()
                    .replace('\\', "/");
                let name = entry.file_name().to_string_lossy();
                // Skip test fixture data trees like dcg's 18,253 files under tests/data/
                if name == "data" && rel.starts_with("tests/") {
                    return false;
                }
                if entry.file_type().is_some_and(|ft| ft.is_dir())
                    && (matches!(
                        name.as_ref(),
                        ".git"
                            | ".venv"
                            | "venv"
                            | "target"
                            | "node_modules"
                            | ".ryjin_cache"
                            | ".pytest_cache"
                    ) || name.starts_with(".venv"))
                {
                    return false;
                }
                if !has_explicit_node_ids
                    && (norm_ignores_c
                        .iter()
                        .any(|ig| rel == *ig || rel.starts_with(&format!("{ig}/")))
                        || ig_globs_c
                            .iter()
                            .any(|pat| crate::lastfailed::fnmatch_str(pat, &p_posix)))
                {
                    return false;
                }
                !(norec_c.is_match(name.as_ref()) || norec_c.is_match(&rel))
            })
            .build();
        for entry in walker.flatten() {
            let p = entry.path();
            if p.is_file() && p.extension().and_then(|e| e.to_str()) == Some("py") {
                all_py.push(p.to_path_buf());
            }
        }
    }
    // Always audit ancestor `conftest.py` files for narrowed search roots and explicit targets.
    for sroot in ancestor_dirs {
        let mut dir = if sroot.is_dir() {
            Some(sroot.as_path())
        } else {
            sroot.parent()
        };
        while let Some(d) = dir {
            let cf = d.join("conftest.py");
            if cf.is_file() {
                all_py.push(cf);
            }
            if d == root {
                break;
            }
            dir = d.parent();
        }
    }
    all_py.sort();
    all_py.dedup();

    struct FileAudit {
        rel: String,
        is_test: bool,
        is_conftest: bool,
        has_collection_hook: bool,
        keep_test: bool,
        zero_assert: bool,
        stateful_order_locked: bool,
        proc_global_hazard: bool,
        has_empty_snapshot_call: bool,
        uses_inline_snapshot: bool,
        has_async_tests: bool,
        uses_hypothesis: bool,
    }

    let py_pats: Vec<String> = match python_files {
        Some(pats) => pats.to_vec(),
        None => crate::lastfailed::read_active_python_files(root)
            .unwrap_or_else(|| vec!["test_*.py".into(), "*_test.py".into()]),
    };
    let audits: Vec<FileAudit> = all_py
        .par_iter()
        .filter_map(|path| {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(path)
                .to_string_lossy()
                .replace('\\', "/");
            let p_posix = path.to_string_lossy().replace('\\', "/");
            let fname = path.file_name()?.to_str()?;
            let is_explicit_file = explicit_files.contains(path);
            if !has_explicit_node_ids
                && !is_explicit_file
                && (norm_ignores
                    .iter()
                    .any(|ig| rel == *ig || rel.starts_with(&format!("{ig}/")))
                    || abs_ignore_globs
                        .iter()
                        .any(|pat| crate::lastfailed::fnmatch_str(pat, &p_posix)))
            {
                return None;
            }
            let is_conftest = fname == "conftest.py";
            // Explicitly targeted files are always collected by pytest regardless of python_files,
            // so always audit them for process-global hazards.
            let is_test = !is_conftest
                && (is_explicit_file
                    || crate::lastfailed::matches_pytest_python_files_path(
                        path, &rel, fname, &py_pats,
                    )
                    || (doctest_modules && fname != "setup.py" && fname != "__main__.py"));
            let src = read_source(path).ok()?;
            let parsed = parse_module(&src).ok();
            let has_collection_hook = is_conftest
                && (src.contains("pytest_collection_modifyitems")
                    || src.contains("pytest_generate_tests")
                    || src.contains("pytest_collect_file"));

            let zero_assert = parsed
                .as_ref()
                .is_some_and(|m| !stmt_contains_assert(m.suite()));

            let mut keep_test = is_test;

            // Never prune explicit `::node_id` selections or when plugins/doctests can alter items.
            if allow_static_pruning && !has_explicit_node_ids && !doctest_modules {
                // Static `-m` file-level pruning via module `pytestmark`.
                if keep_test
                    && let Some(ref mke) = mk_expr
                    && let Some(ref m) = parsed
                {
                    let mod_marks = extract_module_level_pytestmarks(m.suite());
                    if !mod_marks.is_empty() {
                        let kv = mke.eval3(&|atom| {
                            if mod_marks.contains(atom) {
                                KBool::True
                            } else {
                                KBool::Unknown
                            }
                        });
                        if kv == KBool::False {
                            keep_test = false;
                        }
                    }
                }

                // Static `-k` pruning stays `Unknown` whenever parametrized or dynamic IDs could match.
                if keep_test && let Some(ref kwe) = kw_expr {
                    let rel_lower = rel.to_ascii_lowercase();
                    let src_lower = src.to_ascii_lowercase();
                    let has_dynamic_gen = src.contains("pytest_generate_tests")
                        || src.contains("add_marker")
                        || src.contains("pytest_collection_modifyitems");
                    let has_parametrize = src.contains("parametrize");
                    let kv = kwe.eval3(&|atom| {
                        let a_low = atom.to_ascii_lowercase();
                        if rel_lower.contains(&a_low) {
                            KBool::True
                        } else if has_dynamic_gen || src_lower.contains(&a_low) {
                            KBool::Unknown
                        } else if let Some((prefix, _)) = a_low.split_once('[') {
                            if (!prefix.is_empty()
                                && (rel_lower.contains(prefix) || src_lower.contains(prefix)))
                                || has_parametrize
                            {
                                KBool::Unknown
                            } else {
                                KBool::False
                            }
                        } else if has_parametrize {
                            KBool::Unknown
                        } else {
                            KBool::False
                        }
                    });
                    if kv == KBool::False {
                        keep_test = false;
                    }
                }
            }

            // Compute hazard and feature flags for all test and conftest files so files
            // retained via `conftest_alters_collection` still receive accurate classification.
            let should_classify = is_test || is_conftest;
            let (proc_global_hazard, stateful_order_locked) = if should_classify {
                classify_hazard_flags(&src, parsed.as_ref())
            } else {
                (false, false)
            };

            let has_empty_snapshot_call = should_classify
                && parsed.as_ref().is_some_and(|m| {
                    crate::snapshot::stmt_has_empty_inline_snapshot_call(m.suite())
                });
            let uses_inline_snapshot = should_classify
                && (src.contains("inline_snapshot") || src.contains("inline-snapshot"));
            let has_async_tests =
                should_classify && (src.contains("async def ") || src.contains("anyio"));
            let uses_hypothesis = should_classify && src.contains("hypothesis");

            Some(FileAudit {
                rel,
                is_test,
                is_conftest,
                has_collection_hook,
                keep_test,
                zero_assert,
                stateful_order_locked,
                proc_global_hazard,
                has_empty_snapshot_call,
                uses_inline_snapshot,
                has_async_tests,
                uses_hypothesis,
            })
        })
        .collect();

    let conftest_alters_collection = audits
        .iter()
        .any(|a| a.is_conftest && a.has_collection_hook);
    let mut total_test_files = 0usize;
    let mut surviving_test_files = Vec::new();
    let mut zero_assert_files = Vec::new();
    let mut stateful_order_locked_files = Vec::new();
    let mut requires_process_isolation = false;
    let mut has_empty_snapshot_call = false;
    let mut uses_inline_snapshot = false;
    let mut has_async_tests = false;
    let mut uses_hypothesis = false;
    let mut existing_file_flags: FxHashMap<String, crate::io_lanes::ExistingFileFlags> =
        FxHashMap::default();

    for a in audits {
        let active = a.is_conftest || (a.is_test && (a.keep_test || conftest_alters_collection));
        if active {
            if a.zero_assert && !has_explicit_node_ids {
                zero_assert_files.push(a.rel.clone());
            }
            if a.stateful_order_locked {
                stateful_order_locked_files.push(a.rel.clone());
            }
            if a.has_empty_snapshot_call {
                has_empty_snapshot_call = true;
            }
            if a.uses_inline_snapshot {
                uses_inline_snapshot = true;
            }
            if a.has_async_tests {
                has_async_tests = true;
            }
            if a.uses_hypothesis {
                uses_hypothesis = true;
            }
            if a.proc_global_hazard {
                requires_process_isolation = true;
            }
        }
        if a.is_test {
            total_test_files += 1;
            if a.keep_test || conftest_alters_collection || has_explicit_node_ids {
                existing_file_flags.insert(
                    a.rel.clone(),
                    crate::io_lanes::ExistingFileFlags {
                        proc_global_hazard: a.proc_global_hazard,
                        stateful_order_locked: a.stateful_order_locked,
                        uses_inline_snapshot: a.uses_inline_snapshot,
                    },
                );
            }
            if a.keep_test || conftest_alters_collection {
                surviving_test_files.push(a.rel);
            }
        }
    }

    let io_lanes = crate::io_lanes::classify_surviving_test_files(
        root,
        &surviving_test_files,
        &existing_file_flags,
    );

    if has_explicit_node_ids {
        return PruneAuditSummary {
            elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
            total_test_files: targets.len(),
            surviving_test_files: targets.to_vec(),
            pruned_by_kleene: 0,
            zero_assert_files: Vec::new(),
            stateful_order_locked_files,
            requires_process_isolation,
            has_empty_snapshot_call,
            uses_inline_snapshot,
            has_async_tests,
            uses_hypothesis,
            classified_test_count: io_lanes.classified_test_count,
            async_io_test_count: io_lanes.async_io_test_count,
            sync_io_test_count: io_lanes.sync_io_test_count,
            non_hermetic_async_io_test_count: io_lanes.non_hermetic_async_io_test_count,
            hermetic_async_files: io_lanes.hermetic_async_files,
        };
    }

    let pruned_by_kleene = total_test_files.saturating_sub(surviving_test_files.len());
    PruneAuditSummary {
        elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
        total_test_files,
        surviving_test_files,
        pruned_by_kleene,
        zero_assert_files,
        stateful_order_locked_files,
        requires_process_isolation,
        has_empty_snapshot_call,
        uses_inline_snapshot,
        has_async_tests,
        uses_hypothesis,
        classified_test_count: io_lanes.classified_test_count,
        async_io_test_count: io_lanes.async_io_test_count,
        sync_io_test_count: io_lanes.sync_io_test_count,
        non_hermetic_async_io_test_count: io_lanes.non_hermetic_async_io_test_count,
        hermetic_async_files: io_lanes.hermetic_async_files,
    }
}

// Chunked work-queue sizing.

pub fn gss_chunk_size(rem: usize, workers: usize) -> usize {
    let denom = 3 * workers.max(1);
    let raw = rem.saturating_add(denom - 1) / denom;
    raw.clamp(1, 32)
}

pub fn gss_partition_lengths(total_items: usize, workers: usize) -> Vec<usize> {
    let mut rem = total_items;
    let mut out = Vec::new();
    while rem > 0 {
        let k = gss_chunk_size(rem, workers).min(rem);
        out.push(k);
        rem -= k;
    }
    out
}

pub use crate::early_cutoff::{
    EarlyCutoffOutcome, check_semantic_early_cutoff, check_semantic_early_cutoff_scoped,
    record_green_hashes, record_green_hashes_scoped, semantic_hash_source,
    semantic_hash_source_with_options,
};

#[cfg(test)]
#[path = "pure_opt_tests.rs"]
mod tests;
