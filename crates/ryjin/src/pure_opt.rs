//! Pure semantic and static AST optimizations:
//! 3-valued static `-k`/`-m` filtering, zero-`assert` checks, chunked queue sizing,
//! and semantic AST early cutoff.

use crate::collector::read_norecursedirs;
use anyhow::Result;
use heki_ast::raw_ast::{ExceptHandler, Expr, Stmt};
use heki_ast::{parse_module, read_source};
use ignore::WalkBuilder;
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use std::fmt::Write as _;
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
        || parsed.is_some_and(|m| suite_has_global_stmt(m.suite()));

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

#[derive(Debug, Clone, Serialize)]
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
            if a.keep_test || conftest_alters_collection {
                surviving_test_files.push(a.rel);
            }
        }
    }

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

// Semantic AST hashing for early cutoff on non-runtime edits.

#[derive(Debug, Default)]
struct TypeCheckingSafety {
    bare_safe: bool,
    module_aliases: FxHashSet<String>,
}

fn collect_target_names(expr: &Expr, out: &mut FxHashSet<String>) {
    match expr {
        Expr::Name(n) => {
            out.insert(n.id.to_string());
        }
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

fn scan_stmt_mutations(
    stmts: &[Stmt],
    tc_imported: &mut bool,
    tc_mutated: &mut bool,
    typing_aliases: &mut FxHashSet<String>,
    mutated_aliases: &mut FxHashSet<String>,
    at_top_level: bool,
) {
    for stmt in stmts {
        match stmt {
            Stmt::ImportFrom(im) => {
                let is_typing_mod = im.level == 0
                    && matches!(im.module.as_deref(), Some("typing" | "typing_extensions"));
                for alias in &im.names {
                    let bound = alias.asname.as_ref().unwrap_or(&alias.name).as_str();
                    if is_typing_mod
                        && alias.name.as_str() == "TYPE_CHECKING"
                        && alias.asname.is_none()
                        && at_top_level
                    {
                        *tc_imported = true;
                    } else if bound == "TYPE_CHECKING" {
                        *tc_mutated = true;
                    } else if bound == "typing" || bound == "typing_extensions" {
                        mutated_aliases.insert(bound.to_string());
                    }
                    if typing_aliases.contains(bound) {
                        mutated_aliases.insert(bound.to_string());
                    }
                }
            }
            Stmt::Import(im) => {
                for alias in &im.names {
                    let bound = alias
                        .asname
                        .as_ref()
                        .map(|a| a.as_str())
                        .unwrap_or_else(|| alias.name.split('.').next().unwrap_or(""));
                    if at_top_level && matches!(alias.name.as_str(), "typing" | "typing_extensions")
                    {
                        typing_aliases.insert(bound.to_string());
                    } else if bound == "TYPE_CHECKING" {
                        *tc_mutated = true;
                    } else if typing_aliases.contains(bound) {
                        mutated_aliases.insert(bound.to_string());
                    }
                }
            }
            Stmt::Assign(a) => {
                let mut names = FxHashSet::default();
                for t in &a.targets {
                    if let Expr::Attribute(attr) = t
                        && attr.attr.as_str() == "TYPE_CHECKING"
                    {
                        *tc_mutated = true;
                    }
                    collect_target_names(t, &mut names);
                }
                if names.contains("TYPE_CHECKING") {
                    *tc_mutated = true;
                }
                for n in names {
                    mutated_aliases.insert(n);
                }
            }
            Stmt::AnnAssign(a) => {
                if let Expr::Attribute(attr) = &*a.target
                    && attr.attr.as_str() == "TYPE_CHECKING"
                {
                    *tc_mutated = true;
                }
                let mut names = FxHashSet::default();
                collect_target_names(&a.target, &mut names);
                if names.contains("TYPE_CHECKING") {
                    *tc_mutated = true;
                }
                for n in names {
                    mutated_aliases.insert(n);
                }
            }
            Stmt::AugAssign(a) => {
                let mut names = FxHashSet::default();
                collect_target_names(&a.target, &mut names);
                if names.contains("TYPE_CHECKING") {
                    *tc_mutated = true;
                }
                for n in names {
                    mutated_aliases.insert(n);
                }
            }
            Stmt::Delete(d) => {
                for t in &d.targets {
                    if let Expr::Attribute(attr) = t
                        && attr.attr.as_str() == "TYPE_CHECKING"
                    {
                        *tc_mutated = true;
                    }
                    let mut names = FxHashSet::default();
                    collect_target_names(t, &mut names);
                    if names.contains("TYPE_CHECKING") {
                        *tc_mutated = true;
                    }
                    for n in names {
                        mutated_aliases.insert(n);
                    }
                }
            }
            Stmt::FunctionDef(f) => {
                if f.name.as_str() == "TYPE_CHECKING" {
                    *tc_mutated = true;
                }
                mutated_aliases.insert(f.name.to_string());
                scan_stmt_mutations(
                    &f.body,
                    tc_imported,
                    tc_mutated,
                    typing_aliases,
                    mutated_aliases,
                    false,
                );
            }
            Stmt::ClassDef(c) => {
                if c.name.as_str() == "TYPE_CHECKING" {
                    *tc_mutated = true;
                }
                mutated_aliases.insert(c.name.to_string());
                scan_stmt_mutations(
                    &c.body,
                    tc_imported,
                    tc_mutated,
                    typing_aliases,
                    mutated_aliases,
                    false,
                );
            }
            Stmt::If(i) => {
                scan_stmt_mutations(
                    &i.body,
                    tc_imported,
                    tc_mutated,
                    typing_aliases,
                    mutated_aliases,
                    false,
                );
                for cl in &i.elif_else_clauses {
                    scan_stmt_mutations(
                        &cl.body,
                        tc_imported,
                        tc_mutated,
                        typing_aliases,
                        mutated_aliases,
                        false,
                    );
                }
            }
            Stmt::For(f) => {
                let mut names = FxHashSet::default();
                collect_target_names(&f.target, &mut names);
                if names.contains("TYPE_CHECKING") {
                    *tc_mutated = true;
                }
                for n in names {
                    mutated_aliases.insert(n);
                }
                scan_stmt_mutations(
                    &f.body,
                    tc_imported,
                    tc_mutated,
                    typing_aliases,
                    mutated_aliases,
                    false,
                );
                scan_stmt_mutations(
                    &f.orelse,
                    tc_imported,
                    tc_mutated,
                    typing_aliases,
                    mutated_aliases,
                    false,
                );
            }
            Stmt::While(w) => {
                scan_stmt_mutations(
                    &w.body,
                    tc_imported,
                    tc_mutated,
                    typing_aliases,
                    mutated_aliases,
                    false,
                );
                scan_stmt_mutations(
                    &w.orelse,
                    tc_imported,
                    tc_mutated,
                    typing_aliases,
                    mutated_aliases,
                    false,
                );
            }
            Stmt::With(w) => {
                for item in &w.items {
                    if let Some(vars) = &item.optional_vars {
                        let mut names = FxHashSet::default();
                        collect_target_names(vars, &mut names);
                        if names.contains("TYPE_CHECKING") {
                            *tc_mutated = true;
                        }
                        for n in names {
                            mutated_aliases.insert(n);
                        }
                    }
                }
                scan_stmt_mutations(
                    &w.body,
                    tc_imported,
                    tc_mutated,
                    typing_aliases,
                    mutated_aliases,
                    false,
                );
            }
            Stmt::Try(t) => {
                scan_stmt_mutations(
                    &t.body,
                    tc_imported,
                    tc_mutated,
                    typing_aliases,
                    mutated_aliases,
                    false,
                );
                scan_stmt_mutations(
                    &t.orelse,
                    tc_imported,
                    tc_mutated,
                    typing_aliases,
                    mutated_aliases,
                    false,
                );
                scan_stmt_mutations(
                    &t.finalbody,
                    tc_imported,
                    tc_mutated,
                    typing_aliases,
                    mutated_aliases,
                    false,
                );
                for h in &t.handlers {
                    let ExceptHandler::ExceptHandler(eh) = h;
                    if let Some(name) = &eh.name {
                        if name.as_str() == "TYPE_CHECKING" {
                            *tc_mutated = true;
                        }
                        mutated_aliases.insert(name.to_string());
                    }
                    scan_stmt_mutations(
                        &eh.body,
                        tc_imported,
                        tc_mutated,
                        typing_aliases,
                        mutated_aliases,
                        false,
                    );
                }
            }
            Stmt::Match(m) => {
                for c in &m.cases {
                    scan_stmt_mutations(
                        &c.body,
                        tc_imported,
                        tc_mutated,
                        typing_aliases,
                        mutated_aliases,
                        false,
                    );
                }
            }
            Stmt::Global(g) => {
                for n in &g.names {
                    if n.as_str() == "TYPE_CHECKING" {
                        *tc_mutated = true;
                    }
                    mutated_aliases.insert(n.to_string());
                }
            }
            Stmt::Nonlocal(g) => {
                for n in &g.names {
                    if n.as_str() == "TYPE_CHECKING" {
                        *tc_mutated = true;
                    }
                    mutated_aliases.insert(n.to_string());
                }
            }
            _ => {}
        }
    }
}

fn analyze_type_checking_guard(suite: &[Stmt]) -> TypeCheckingSafety {
    let mut tc_imported = false;
    let mut tc_mutated = false;
    let mut typing_aliases = FxHashSet::default();
    let mut mutated_aliases = FxHashSet::default();
    scan_stmt_mutations(
        suite,
        &mut tc_imported,
        &mut tc_mutated,
        &mut typing_aliases,
        &mut mutated_aliases,
        true,
    );
    let module_aliases = typing_aliases
        .into_iter()
        .filter(|a| !mutated_aliases.contains(a))
        .collect();
    TypeCheckingSafety {
        bare_safe: tc_imported && !tc_mutated,
        module_aliases,
    }
}

fn is_type_checking_expr(expr: &Expr, safety: &TypeCheckingSafety) -> bool {
    match expr {
        Expr::Name(n) => safety.bare_safe && n.id.as_str() == "TYPE_CHECKING",
        Expr::Attribute(a) => {
            a.attr.as_str() == "TYPE_CHECKING"
                && matches!(&*a.value, Expr::Name(n) if safety.module_aliases.contains(n.id.as_str()))
        }
        _ => false,
    }
}

fn project_uses_doctest(root: &Path) -> bool {
    for fname in [
        "pyproject.toml",
        "pytest.ini",
        ".pytest.ini",
        "tox.ini",
        "setup.cfg",
    ] {
        if let Ok(text) = std::fs::read_to_string(root.join(fname))
            && text.contains("doctest")
        {
            return true;
        }
    }
    false
}

/// Zero-heap streaming writer stripping `range: N..M` spans outside quoted string literals.
struct SpanErasingHashWriter<'a> {
    hasher: &'a mut blake3::Hasher,
    in_quotes: bool,
    backslash_run: usize,
    pending: [u8; 32],
    pending_len: usize,
}

impl<'a> SpanErasingHashWriter<'a> {
    fn new(hasher: &'a mut blake3::Hasher) -> Self {
        Self {
            hasher,
            in_quotes: false,
            backslash_run: 0,
            pending: [0u8; 32],
            pending_len: 0,
        }
    }

    fn flush_all(&mut self) {
        if self.pending_len > 0 {
            self.hasher.update(&self.pending[..self.pending_len]);
            self.pending_len = 0;
        }
    }
}

impl std::fmt::Write for SpanErasingHashWriter<'_> {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        for &b in s.as_bytes() {
            if self.in_quotes {
                self.hasher.update(&[b]);
                if b == b'\\' {
                    self.backslash_run += 1;
                } else {
                    if b == b'"' && self.backslash_run.is_multiple_of(2) {
                        self.in_quotes = false;
                    }
                    self.backslash_run = 0;
                }
                continue;
            }

            if b == b'"' {
                self.flush_all();
                self.in_quotes = true;
                self.backslash_run = 0;
                self.hasher.update(&[b]);
                continue;
            }

            // Buffer potential `range: 123..456, ` prefix
            const PREFIX: &[u8] = b"range: ";
            if self.pending_len < PREFIX.len() {
                if b == PREFIX[self.pending_len] {
                    self.pending[self.pending_len] = b;
                    self.pending_len += 1;
                } else {
                    self.flush_all();
                    if b == PREFIX[0] {
                        self.pending[0] = b;
                        self.pending_len = 1;
                    } else {
                        self.hasher.update(&[b]);
                    }
                }
            } else if self.pending_len == PREFIX.len() {
                // Skipping digits and dots of `123..456`
                if b.is_ascii_digit() || b == b'.' {
                    // stay in skip state
                } else if b == b',' {
                    // move to trailing space skip state (`pending_len = PREFIX.len() + 1`)
                    self.pending_len = PREFIX.len() + 1;
                } else {
                    self.pending_len = 0;
                    if b == PREFIX[0] {
                        self.pending[0] = b;
                        self.pending_len = 1;
                    } else {
                        self.hasher.update(&[b]);
                    }
                }
            } else {
                // Skipping whitespace right after `range: N..M,`
                if b == b' ' || b == b'\n' {
                    // skip
                } else {
                    self.pending_len = 0;
                    if b == PREFIX[0] {
                        self.pending[0] = b;
                        self.pending_len = 1;
                    } else {
                        self.hasher.update(&[b]);
                    }
                }
            }
        }
        Ok(())
    }
}

fn feed_debug_ast<T: std::fmt::Debug>(hasher: &mut blake3::Hasher, node: &T) {
    let mut w = SpanErasingHashWriter::new(hasher);
    let _ = write!(w, "{node:?}");
    w.flush_all();
}

fn hash_stmt_list(
    hasher: &mut blake3::Hasher,
    stmts: &[Stmt],
    in_func: bool,
    strip_docstrings: bool,
    tc_safety: &TypeCheckingSafety,
) {
    hasher.update(b"BLK_OPEN[");
    for (idx, stmt) in stmts.iter().enumerate() {
        if idx == 0
            && strip_docstrings
            && let Stmt::Expr(e) = stmt
            && matches!(&*e.value, Expr::StringLiteral(_))
        {
            continue;
        }
        hash_stmt(hasher, stmt, in_func, strip_docstrings, tc_safety);
        hasher.update(b"];");
    }
    hasher.update(b"]BLK_CLOSE;");
}

fn hash_stmt(
    hasher: &mut blake3::Hasher,
    stmt: &Stmt,
    in_func: bool,
    strip_docstrings: bool,
    tc_safety: &TypeCheckingSafety,
) {
    match stmt {
        Stmt::If(if_stmt) if is_type_checking_expr(&if_stmt.test, tc_safety) => {
            for clause in &if_stmt.elif_else_clauses {
                if let Some(test) = &clause.test {
                    hasher.update(b"ELIF:");
                    feed_debug_ast(hasher, test);
                } else {
                    hasher.update(b"ELSE:");
                }
                hash_stmt_list(hasher, &clause.body, in_func, false, tc_safety);
            }
        }
        Stmt::If(if_stmt) => {
            hasher.update(b"IF:");
            feed_debug_ast(hasher, &if_stmt.test);
            hash_stmt_list(hasher, &if_stmt.body, in_func, false, tc_safety);
            for clause in &if_stmt.elif_else_clauses {
                hasher.update(b"CLAUSE:");
                if let Some(t) = &clause.test {
                    feed_debug_ast(hasher, t);
                }
                hash_stmt_list(hasher, &clause.body, in_func, false, tc_safety);
            }
        }
        Stmt::FunctionDef(f) => {
            hasher.update(b"FN:");
            hasher.update(f.name.as_bytes());
            hasher.update(&[u8::from(f.is_async)]);
            for d in &f.decorator_list {
                feed_debug_ast(hasher, d);
            }
            feed_debug_ast(hasher, &f.parameters);
            feed_debug_ast(hasher, &f.returns);
            feed_debug_ast(hasher, &f.type_params);
            hash_stmt_list(hasher, &f.body, true, strip_docstrings, tc_safety);
        }
        Stmt::ClassDef(c) => {
            hasher.update(b"CLS:");
            hasher.update(c.name.as_bytes());
            for d in &c.decorator_list {
                feed_debug_ast(hasher, d);
            }
            feed_debug_ast(hasher, &c.arguments);
            feed_debug_ast(hasher, &c.type_params);
            // Preserve class body AnnAssigns (`in_func = false`) for Pydantic / dataclass!
            hash_stmt_list(hasher, &c.body, false, strip_docstrings, tc_safety);
        }
        Stmt::AnnAssign(aa) if in_func => {
            if let Some(val) = &aa.value {
                hasher.update(b"LOCAL_ASSIGN:");
                feed_debug_ast(hasher, &aa.target);
                feed_debug_ast(hasher, val);
            }
        }
        Stmt::Assign(a) if in_func && a.targets.len() == 1 => {
            hasher.update(b"LOCAL_ASSIGN:");
            feed_debug_ast(hasher, &a.targets[0]);
            feed_debug_ast(hasher, &a.value);
        }
        other => {
            hasher.update(b"STMT:");
            feed_debug_ast(hasher, other);
        }
    }
}

pub fn semantic_hash_source_with_options(src: &str, doctest_active: bool) -> Result<String> {
    if src.contains("getsource")
        || src.contains("getsourcelines")
        || src.contains("linecache")
        || src.contains("f_lineno")
        || src.contains("co_firstlineno")
    {
        return Ok(blake3::hash(src.as_bytes()).to_hex().to_string());
    }
    let strip_docstrings = !doctest_active && !src.contains("__doc__") && !src.contains("doctest");
    let parsed = parse_module(src).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let tc_safety = analyze_type_checking_guard(parsed.suite());
    let mut hasher = blake3::Hasher::new();
    hash_stmt_list(
        &mut hasher,
        parsed.suite(),
        false,
        strip_docstrings,
        &tc_safety,
    );
    Ok(hasher.finalize().to_hex().to_string())
}

pub fn semantic_hash_source(src: &str) -> Result<String> {
    semantic_hash_source_with_options(src, false)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct GreenSemCache {
    #[serde(default)]
    scopes: FxHashMap<String, FxHashMap<String, String>>,
}

fn green_cache_path(root: &Path) -> PathBuf {
    root.join(".ryjin_cache").join("sem_green_v2.json")
}

fn load_green_cache(root: &Path) -> GreenSemCache {
    std::fs::read(green_cache_path(root))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

pub enum EarlyCutoffOutcome {
    /// Every changed file matches the last passing semantic AST hash.
    CutoffHit {
        elapsed_ms: f64,
        checked_files: usize,
    },
    /// One or more files have genuine semantic changes (or no green baseline yet).
    NeedsExecution {
        elapsed_ms: f64,
        semantically_changed: Vec<PathBuf>,
        computed_hashes: Vec<(String, String)>,
    },
}

pub fn check_semantic_early_cutoff(root: &Path, changed_files: &[PathBuf]) -> EarlyCutoffOutcome {
    let doctest_active = project_uses_doctest(root);
    check_semantic_early_cutoff_scoped(root, changed_files, "default", doctest_active)
}

pub fn check_semantic_early_cutoff_scoped(
    root: &Path,
    changed_files: &[PathBuf],
    scope_key: &str,
    doctest_active: bool,
) -> EarlyCutoffOutcome {
    let t0 = Instant::now();
    let cache = load_green_cache(root);
    let scoped = cache.scopes.get(scope_key);
    let mut semantically_changed = Vec::new();
    let mut computed_hashes = Vec::new();

    for cf in changed_files {
        let abs = if cf.is_absolute() {
            cf.clone()
        } else {
            root.join(cf)
        };
        let rel = abs
            .strip_prefix(root)
            .unwrap_or(&abs)
            .to_string_lossy()
            .replace('\\', "/");

        let Ok(src) = read_source(&abs) else {
            semantically_changed.push(cf.clone());
            continue;
        };
        let Ok(new_hash) = semantic_hash_source_with_options(&src, doctest_active) else {
            semantically_changed.push(cf.clone());
            continue;
        };
        if scoped.and_then(|m| m.get(&rel)) != Some(&new_hash) {
            semantically_changed.push(cf.clone());
        }
        computed_hashes.push((rel, new_hash));
    }

    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    if semantically_changed.is_empty()
        && computed_hashes.len() == changed_files.len()
        && !computed_hashes.is_empty()
    {
        EarlyCutoffOutcome::CutoffHit {
            elapsed_ms,
            checked_files: computed_hashes.len(),
        }
    } else {
        EarlyCutoffOutcome::NeedsExecution {
            elapsed_ms,
            semantically_changed,
            computed_hashes,
        }
    }
}

pub fn record_green_hashes(root: &Path, hashes: &[(String, String)]) {
    record_green_hashes_scoped(root, "default", hashes);
}

pub fn record_green_hashes_scoped(root: &Path, scope_key: &str, hashes: &[(String, String)]) {
    if hashes.is_empty() {
        return;
    }
    let mut cache = load_green_cache(root);
    let entry = cache.scopes.entry(scope_key.to_string()).or_default();
    for (rel, h) in hashes {
        entry.insert(rel.clone(), h.clone());
    }
    let dir = crate::cache_dir::ensure_ryjin_cache_dir(root);
    let path = dir.join("sem_green_v2.json");
    if let Ok(bytes) = serde_json::to_vec(&cache) {
        let _ = std::fs::write(path, bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_kleene_3_valued_negation_and_pushdown() {
        let expr = parse_filter_expr("not stress").unwrap();
        let res = expr.eval3(&|a| {
            if a == "stress" {
                KBool::True
            } else {
                KBool::Unknown
            }
        });
        assert_eq!(res, KBool::False);

        // When `stress` is not statically present on a parametrized test -> Unknown (never falsely pruned!)
        let res_unk = expr.eval3(&|_| KBool::Unknown);
        assert_eq!(res_unk, KBool::Unknown);

        // Compound expression: `(not property) and (not slow)`
        let compound = parse_filter_expr("(not property) and (not slow)").unwrap();
        assert_eq!(
            compound.eval3(&|a| if a == "property" {
                KBool::True
            } else {
                KBool::Unknown
            }),
            KBool::False
        );
    }

    #[test]
    fn test_gss_partition_completeness() {
        for total in [0, 1, 17, 100, 577, 5000] {
            let parts = gss_partition_lengths(total, 4);
            assert_eq!(parts.iter().sum::<usize>(), total);
            assert!(parts.iter().all(|&c| (1..=32).contains(&c)));
        }
    }

    #[test]
    fn test_zero_assert_audit() {
        let no_assert = parse_module("def test_ok():\n    assert_output(x, y)\n").unwrap();
        assert!(!stmt_contains_assert(no_assert.suite()));

        let with_assert =
            parse_module("def test_fail():\n    if flag:\n        assert x == 1\n").unwrap();
        assert!(stmt_contains_assert(with_assert.suite()));
    }

    #[test]
    fn test_semantic_ast_early_cutoff_invariance_and_sensitivity() {
        let base = r#"
"""Module doc."""
from typing import TYPE_CHECKING
from pydantic import BaseModel

if TYPE_CHECKING:
    import dead_typing_only

class Item(BaseModel):
    price: float = 1.0

def calc(x: int) -> float:
    """Func doc."""
    tmp: float = x + 1.0  # comment
    return tmp
"#;
        let h0 = semantic_hash_source(base).unwrap();

        // 5 semantic-invariant edits
        assert_eq!(
            h0,
            semantic_hash_source(&base.replace("# comment", "# edited\n")).unwrap()
        );
        assert_eq!(
            h0,
            semantic_hash_source(&base.replace("Func doc.", "Changed docstring")).unwrap()
        );
        assert_eq!(
            h0,
            semantic_hash_source(&base.replace("x + 1.0", "(x + 1.0)")).unwrap()
        );
        assert_eq!(
            h0,
            semantic_hash_source(&base.replace("dead_typing_only", "other_type_mod")).unwrap()
        );
        assert_eq!(
            h0,
            semantic_hash_source(&base.replace("tmp: float = x + 1.0", "tmp = x + 1.0")).unwrap()
        );

        // 4 runtime/Pydantic/signature sensitive edits (FalseGreen = 0)
        assert_ne!(
            h0,
            semantic_hash_source(&base.replace("1.0", "2.0")).unwrap()
        );
        assert_ne!(h0, semantic_hash_source(&base.replace("+", "-")).unwrap());
        assert_ne!(
            h0,
            semantic_hash_source(&base.replace("price: float", "price: int")).unwrap()
        );
        assert_ne!(
            h0,
            semantic_hash_source(&base.replace("x: int", "x: str")).unwrap()
        );
    }

    #[test]
    fn test_semantic_hash_preserves_comments_for_source_introspection() {
        let with_lines =
            "import inspect\ndef target():\n    return inspect.getsourcelines(target)\n";
        let with_comment = "import inspect\n# shifted line\ndef target():\n    return inspect.getsourcelines(target)\n";
        assert_ne!(
            semantic_hash_source(with_lines).unwrap(),
            semantic_hash_source(with_comment).unwrap()
        );

        let with_lineno = "def current(frame):\n    return frame.f_lineno\n";
        let with_blank = "def current(frame):\n\n    return frame.f_lineno\n";
        assert_ne!(
            semantic_hash_source(with_lineno).unwrap(),
            semantic_hash_source(with_blank).unwrap()
        );
    }

    #[test]
    fn test_hazard_flags_detect_env_and_sys_modules_mutations() {
        let check = |src: &str| {
            let parsed = parse_module(src).unwrap();
            classify_hazard_flags(src, Some(&parsed))
        };

        // Read-only accesses and dict unpacking do not lock or force fork isolation.
        assert_eq!(
            check(
                "import os, sys\ndef test_ro():\n    v = os.environ.get('K')\n    _ = os.environ['K']\n    copy = {**os.environ}\n    assert 'm' in sys.modules and v and copy\n"
            ),
            (false, false)
        );
        // Subprocess-decorated functions stay isolated from the worker process.
        assert_eq!(
            check("import os\n@run_in_subprocess\ndef test_sub():\n    os.environ['K'] = '1'\n"),
            (false, false)
        );
        // Direct os.environ subscript, augmented union, and method/dunder mutations set both flags.
        for src in [
            "import os\ndef test_w():\n    os.environ['K'] = '1'\n",
            "import os\ndef test_d():\n    del os.environ['K']\n",
            "import os\ndef test_or():\n    os.environ |= {'K': '1'}\n",
            "import os\ndef test_si():\n    os.environ.__setitem__('K', '1')\n",
            "import os\ndef test_di():\n    os.environ.__delitem__('K')\n",
            "import os\ndef test_ior():\n    os.environ.__ior__({'K': '1'})\n",
            "from os import environ as env\ndef test_a():\n    env['K'] = '1'\n",
            "import os as o\ndef test_m():\n    o.environ.pop('K', None)\n",
        ] {
            assert_eq!(check(src), (true, true), "failed for:\n{src}");
        }
        // sys.modules mutations lock ordering without forcing fork isolation.
        for src in [
            "import sys\ndef test_w():\n    sys.modules['m'] = object()\n",
            "import sys\ndef test_d():\n    del sys.modules['m']\n",
            "import sys\ndef test_or():\n    sys.modules |= {'m': object()}\n",
            "import sys\ndef test_di():\n    sys.modules.__delitem__('m')\n",
            "import sys\ndef test_p():\n    sys.modules.pop('m', None)\n",
            "from sys import modules as mods\ndef test_a():\n    mods.setdefault('m', object())\n",
        ] {
            assert_eq!(check(src), (false, true), "failed for:\n{src}");
        }
    }
}
