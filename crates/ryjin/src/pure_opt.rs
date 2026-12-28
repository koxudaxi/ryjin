//! Pure semantic and static AST optimizations:
//! 3-valued static `-k`/`-m` filtering, zero-`assert` checks, chunked queue sizing,
//! and semantic AST early cutoff.

use crate::collector::read_norecursedirs;
use heki_ast::raw_ast::visitor::{self, Visitor};
use heki_ast::raw_ast::{Expr, Stmt};
use heki_ast::{LineIndex, parse_module, read_source};
use heki_semantic::{
    PytestConventions, PytestFilterExpr, PytestModule, ThreeValued, analyze_module,
};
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
    struct AssertFinder {
        found: bool,
    }
    impl<'a> Visitor<'a> for AssertFinder {
        fn visit_stmt(&mut self, stmt: &'a Stmt) {
            if self.found {
                return;
            }
            if matches!(stmt, Stmt::Assert(_)) {
                self.found = true;
                return;
            }
            visitor::walk_stmt(self, stmt);
        }

        fn visit_expr(&mut self, expr: &'a Expr) {
            if self.found {
                return;
            }
            if let Expr::Call(call) = expr {
                let is_assert_call = match &*call.func {
                    Expr::Attribute(attr) => {
                        let method = attr.attr.as_str();
                        match &*attr.value {
                            Expr::Name(n) if n.id.as_str() == "self" => {
                                method.starts_with("assert") || method.starts_with("fail")
                            }
                            Expr::Name(n) if n.id.as_str() == "pytest" => {
                                matches!(method, "raises" | "warns" | "deprecated_call" | "fail")
                            }
                            _ => false,
                        }
                    }
                    Expr::Name(n) => {
                        matches!(n.id.as_str(), "raises" | "warns" | "deprecated_call")
                    }
                    _ => false,
                };
                if is_assert_call {
                    self.found = true;
                    return;
                }
            }
            visitor::walk_expr(self, expr);
        }
    }

    let mut finder = AssertFinder { found: false };
    for s in stmts {
        finder.visit_stmt(s);
        if finder.found {
            return true;
        }
    }
    false
}

fn is_subproc_ident(name: &str) -> bool {
    matches!(
        name,
        "subprocess" | "Popen" | "create_subprocess_exec" | "create_subprocess_shell"
    )
}

pub fn stmt_references_subprocess(stmts: &[Stmt]) -> bool {
    struct SubprocFinder {
        found: bool,
    }
    impl<'a> Visitor<'a> for SubprocFinder {
        fn visit_stmt(&mut self, stmt: &'a Stmt) {
            if self.found {
                return;
            }
            match stmt {
                Stmt::Import(im) => {
                    if im.names.iter().any(|al| {
                        let n = al.name.as_str();
                        n == "subprocess" || n.starts_with("subprocess.")
                    }) {
                        self.found = true;
                        return;
                    }
                }
                Stmt::ImportFrom(im) => {
                    let m = im.module.as_deref().unwrap_or("");
                    if m == "subprocess"
                        || m.starts_with("subprocess.")
                        || im.names.iter().any(|al| is_subproc_ident(al.name.as_str()))
                    {
                        self.found = true;
                        return;
                    }
                }
                _ => {}
            }
            visitor::walk_stmt(self, stmt);
        }

        fn visit_expr(&mut self, expr: &'a Expr) {
            if self.found {
                return;
            }
            match expr {
                Expr::Name(n) if is_subproc_ident(n.id.as_str()) => {
                    self.found = true;
                    return;
                }
                Expr::Attribute(a) if is_subproc_ident(a.attr.as_str()) => {
                    self.found = true;
                    return;
                }
                _ => {}
            }
            visitor::walk_expr(self, expr);
        }
    }

    let mut finder = SubprocFinder { found: false };
    for s in stmts {
        finder.visit_stmt(s);
        if finder.found {
            return true;
        }
    }
    false
}

#[path = "pure_opt_hazards.rs"]
mod hazards;

#[cfg(test)]
use hazards::classify_hazard_flags;
use hazards::classify_hazard_flags_with_profile;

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
    pub blocking_io_files: Vec<String>,
    pub blocking_io_nodes: Vec<String>,
    pub subproc_files: Vec<String>,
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
    let kw_expr = keyword.and_then(PytestFilterExpr::parse);
    let mk_expr = effective_mark.as_deref().and_then(PytestFilterExpr::parse);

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
        pytest_mod: Option<PytestModule>,
        zero_assert: bool,
        stateful_order_locked: bool,
        proc_global_hazard: bool,
        has_empty_snapshot_call: bool,
        uses_inline_snapshot: bool,
        has_async_tests: bool,
        uses_hypothesis: bool,
        uses_subprocess: bool,
    }

    let py_pats: Vec<String> = match python_files {
        Some(pats) => pats.to_vec(),
        None => crate::lastfailed::read_active_python_files(root)
            .unwrap_or_else(|| vec!["test_*.py".into(), "*_test.py".into()]),
    };
    let pytest_settings = heki_env::pytest_settings::resolve_pytest_settings(root, None);
    let conventions = PytestConventions {
        python_classes: pytest_settings
            .python_classes()
            .unwrap_or_else(|| vec!["Test".to_string()]),
        python_functions: pytest_settings
            .python_functions()
            .unwrap_or_else(|| vec!["test".to_string()]),
    };
    let runtime_profile = crate::semantic_hazards::resolve_target_runtime_profile(root, None);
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
            let should_classify = is_test || is_conftest;
            let pytest_mod = if should_classify {
                parsed.as_ref().map(|m| {
                    let line_idx = LineIndex::from_source(&src);
                    let sem = analyze_module(m, &src, runtime_profile);
                    sem.pytest_module_with(m, &line_idx, &conventions)
                })
            } else {
                None
            };
            let has_collection_hook = is_conftest
                && pytest_mod.as_ref().map_or_else(
                    || {
                        src.contains("pytest_collection_modifyitems")
                            || src.contains("pytest_generate_tests")
                            || src.contains("pytest_collect_file")
                    },
                    |pm| {
                        pm.has_dynamic_collection
                            || pm.hooks.iter().any(|h| {
                                matches!(
                                    h.as_str(),
                                    "pytest_collection_modifyitems"
                                        | "pytest_generate_tests"
                                        | "pytest_collect_file"
                                )
                            })
                    },
                );

            let zero_assert = parsed.as_ref().is_some_and(|m| {
                !pytest_mod.as_ref().is_some_and(|pm| pm.has_assertion)
                    && !stmt_contains_assert(m.suite())
            });

            // Compute hazard and feature flags for all test and conftest files so files
            // retained via `conftest_alters_collection` still receive accurate classification.
            let (proc_global_hazard, stateful_order_locked) = if should_classify {
                classify_hazard_flags_with_profile(&src, parsed.as_ref(), runtime_profile)
            } else {
                (false, false)
            };

            let has_empty_snapshot_call = should_classify
                && parsed.as_ref().is_some_and(|m| {
                    crate::snapshot::stmt_has_empty_inline_snapshot_call(m.suite())
                });
            let uses_inline_snapshot = should_classify
                && (src.contains("inline_snapshot") || src.contains("inline-snapshot"));
            let has_async_tests = should_classify
                && (pytest_mod
                    .as_ref()
                    .is_some_and(|pm| pm.tests.iter().any(|t| t.is_async))
                    || src.contains("async def ")
                    || src.contains("anyio"));
            let uses_hypothesis = should_classify && src.contains("hypothesis");
            let uses_subprocess = is_test
                && (src.contains("subprocess") || src.contains("Popen"))
                && parsed
                    .as_ref()
                    .is_some_and(|m| stmt_references_subprocess(m.suite()));

            Some(FileAudit {
                rel,
                is_test,
                is_conftest,
                has_collection_hook,
                pytest_mod,
                zero_assert,
                stateful_order_locked,
                proc_global_hazard,
                has_empty_snapshot_call,
                uses_inline_snapshot,
                has_async_tests,
                uses_hypothesis,
                uses_subprocess,
            })
        })
        .collect();

    let conftest_alters_collection = audits
        .iter()
        .any(|a| a.is_conftest && a.has_collection_hook);
    let can_prune = allow_static_pruning
        && !has_explicit_node_ids
        && !doctest_modules
        && !conftest_alters_collection;
    let mut total_test_files = 0usize;
    let mut surviving_test_files = Vec::new();
    let mut subproc_files = Vec::new();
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
        let mut keep_test = a.is_test;
        if keep_test
            && can_prune
            && let Some(ref pm) = a.pytest_mod
        {
            if let Some(ref mke) = mk_expr
                && pm.eval_mark_expr(mke, true) == ThreeValued::False
            {
                keep_test = false;
            }
            if keep_test
                && let Some(ref kwe) = kw_expr
                && pm.eval_keyword_expr(&a.rel, kwe) == ThreeValued::False
            {
                keep_test = false;
            }
        }
        let active = a.is_conftest || (a.is_test && keep_test);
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
            if keep_test || has_explicit_node_ids {
                existing_file_flags.insert(
                    a.rel.clone(),
                    crate::io_lanes::ExistingFileFlags {
                        proc_global_hazard: a.proc_global_hazard,
                        stateful_order_locked: a.stateful_order_locked,
                        uses_inline_snapshot: a.uses_inline_snapshot,
                    },
                );
            }
            if keep_test {
                if a.uses_subprocess {
                    subproc_files.push(a.rel.clone());
                }
                surviving_test_files.push(a.rel);
            }
        }
    }
    subproc_files.sort();
    subproc_files.dedup();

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
            blocking_io_files: io_lanes.blocking_io_files,
            blocking_io_nodes: io_lanes.blocking_io_nodes,
            subproc_files,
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
        blocking_io_files: io_lanes.blocking_io_files,
        blocking_io_nodes: io_lanes.blocking_io_nodes,
        subproc_files,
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
    semantic_hash_source_with_options, semantic_hash_source_with_profile,
};

#[cfg(test)]
#[path = "pure_opt_tests.rs"]
mod tests;
