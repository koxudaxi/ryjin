//! Inline-snapshot configuration/AST inspection and atomic reverse-offset patching for
//! built-in `ryjin.snapshot(...)` expressions via `heki_ast`.

use anyhow::{Context, Result};
use heki_ast::raw_ast::{ExceptHandler, Expr, Stmt};
use heki_ast::{LineIndex, Ranged, line_break, parse_module, read_source, write_atomically};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SnapshotObservation {
    pub file: String,
    pub lineno: u32,
    #[serde(default)]
    pub end_lineno: Option<u32>,
    #[serde(default)]
    pub col_offset: Option<u32>,
    pub formatted: String,
    #[serde(default)]
    pub needs_write: bool,
}

#[derive(Debug, Clone, Default)]
pub struct SnapshotPatchOutcome {
    pub files_updated: Vec<String>,
    pub snapshots_updated: usize,
    pub conflicts: Vec<String>,
}

fn split_addopts(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for ch in raw.chars() {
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
}

pub fn extract_inline_snapshot_from_tokens(tokens: &[String]) -> Option<String> {
    let mut found = None;
    let mut i = 0usize;
    while i < tokens.len() {
        let tok = tokens[i].as_str();
        if tok == "--inline-snapshot" && i + 1 < tokens.len() {
            found = Some(tokens[i + 1].clone());
            i += 2;
            continue;
        }
        if let Some(rest) = tok.strip_prefix("--inline-snapshot=") {
            found = Some(rest.to_string());
        }
        i += 1;
    }
    found
}

fn read_ini_addopts(path: &Path) -> Option<String> {
    let content = std::fs::read_to_string(path).ok()?;
    let mut in_section = false;
    let mut lines = content.lines().peekable();
    while let Some(line) = lines.next() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            let hdr = trimmed.trim_matches(|c| c == '[' || c == ']').trim();
            in_section = matches!(hdr, "pytest" | "tool:pytest");
            continue;
        }
        if !in_section {
            continue;
        }
        if let Some((key, val)) = trimmed.split_once('=')
            && key.trim() == "addopts"
        {
            let mut combined = val.trim().to_string();
            while let Some(next) = lines.peek() {
                if next.starts_with(' ') || next.starts_with('\t') {
                    combined.push(' ');
                    combined.push_str(next.trim());
                    lines.next();
                } else {
                    break;
                }
            }
            return Some(combined);
        }
    }
    None
}

pub fn read_configured_inline_snapshot_mode(
    root: &Path,
    override_ini: &[String],
) -> Option<String> {
    for ov in override_ini.iter().rev() {
        if let Some((key, val)) = ov.split_once('=')
            && key.trim() == "addopts"
            && let Some(mode) = extract_inline_snapshot_from_tokens(&split_addopts(val))
        {
            return Some(mode);
        }
    }

    if let Ok(text) = std::fs::read_to_string(root.join("pyproject.toml"))
        && let Ok(tbl) = toml::from_str::<toml::Table>(&text)
        && let Some(pytest_tbl) = tbl
            .get("tool")
            .and_then(|v| v.get("pytest"))
            .and_then(|v| v.as_table())
    {
        let ini_tbl = pytest_tbl
            .get("ini_options")
            .and_then(|v| v.as_table())
            .unwrap_or(pytest_tbl);
        if let Some(addopts) = ini_tbl.get("addopts") {
            let tokens = if let Some(arr) = addopts.as_array() {
                arr.iter()
                    .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                    .collect::<Vec<_>>()
            } else if let Some(s) = addopts.as_str() {
                split_addopts(s)
            } else {
                Vec::new()
            };
            if let Some(mode) = extract_inline_snapshot_from_tokens(&tokens) {
                return Some(mode);
            }
        }
    }

    for cfg_name in ["pytest.ini", ".pytest.ini", "tox.ini", "setup.cfg"] {
        let p = root.join(cfg_name);
        if let Some(raw) = read_ini_addopts(&p)
            && let Some(mode) = extract_inline_snapshot_from_tokens(&split_addopts(&raw))
        {
            return Some(mode);
        }
    }
    None
}

#[derive(Debug, Default)]
struct SnapshotAliases {
    direct_names: FxHashSet<String>,
    module_names: FxHashSet<String>,
}

impl SnapshotAliases {
    fn from_module(stmts: &[Stmt], target_modules: &[&str]) -> Self {
        let mut out = Self::default();
        out.direct_names.insert("snapshot".to_string());
        out.collect(stmts, target_modules);
        out
    }

    fn collect(&mut self, stmts: &[Stmt], target_modules: &[&str]) {
        for stmt in stmts {
            match stmt {
                Stmt::ImportFrom(im) => {
                    if im.level == 0
                        && let Some(mod_name) = im.module.as_deref()
                        && target_modules.contains(&mod_name)
                    {
                        for alias in &im.names {
                            if alias.name.as_str() == "snapshot" {
                                let bound = alias.asname.as_ref().unwrap_or(&alias.name);
                                self.direct_names.insert(bound.to_string());
                            }
                        }
                    }
                }
                Stmt::Import(im) => {
                    for alias in &im.names {
                        if target_modules.contains(&alias.name.as_str()) {
                            let bound = alias
                                .asname
                                .as_ref()
                                .map(|a| a.to_string())
                                .unwrap_or_else(|| alias.name.to_string());
                            self.module_names.insert(bound);
                        }
                    }
                }
                Stmt::FunctionDef(f) => self.collect(&f.body, target_modules),
                Stmt::ClassDef(c) => self.collect(&c.body, target_modules),
                Stmt::If(i) => {
                    self.collect(&i.body, target_modules);
                    for cl in &i.elif_else_clauses {
                        self.collect(&cl.body, target_modules);
                    }
                }
                Stmt::Try(t) => {
                    self.collect(&t.body, target_modules);
                    self.collect(&t.orelse, target_modules);
                    self.collect(&t.finalbody, target_modules);
                    for h in &t.handlers {
                        let ExceptHandler::ExceptHandler(eh) = h;
                        self.collect(&eh.body, target_modules);
                    }
                }
                Stmt::With(w) => self.collect(&w.body, target_modules),
                Stmt::For(f) => {
                    self.collect(&f.body, target_modules);
                    self.collect(&f.orelse, target_modules);
                }
                Stmt::While(w) => {
                    self.collect(&w.body, target_modules);
                    self.collect(&w.orelse, target_modules);
                }
                _ => {}
            }
        }
    }

    fn matches_callee(&self, func: &Expr) -> bool {
        match func {
            Expr::Name(n) => self.direct_names.contains(n.id.as_str()),
            Expr::Attribute(a) if a.attr.as_str() == "snapshot" => match &*a.value {
                Expr::Name(n) => {
                    self.module_names.contains(n.id.as_str())
                        || matches!(n.id.as_str(), "ryjin" | "inline_snapshot")
                }
                _ => true,
            },
            _ => false,
        }
    }
}

fn expr_contains_empty_snapshot_call(expr: &Expr, aliases: &SnapshotAliases) -> bool {
    match expr {
        Expr::Call(c) => {
            if c.arguments.args.is_empty()
                && c.arguments.keywords.is_empty()
                && aliases.matches_callee(&c.func)
            {
                return true;
            }
            expr_contains_empty_snapshot_call(&c.func, aliases)
                || c.arguments
                    .args
                    .iter()
                    .any(|a| expr_contains_empty_snapshot_call(a, aliases))
                || c.arguments
                    .keywords
                    .iter()
                    .any(|kw| expr_contains_empty_snapshot_call(&kw.value, aliases))
        }
        Expr::Compare(c) => c
            .operands
            .iter()
            .any(|x| expr_contains_empty_snapshot_call(x, aliases)),
        Expr::BinOp(b) => {
            expr_contains_empty_snapshot_call(&b.left, aliases)
                || expr_contains_empty_snapshot_call(&b.right, aliases)
        }
        Expr::UnaryOp(u) => expr_contains_empty_snapshot_call(&u.operand, aliases),
        Expr::BoolOp(b) => b
            .values
            .iter()
            .any(|v| expr_contains_empty_snapshot_call(v, aliases)),
        Expr::If(i) => {
            expr_contains_empty_snapshot_call(&i.test, aliases)
                || expr_contains_empty_snapshot_call(&i.body, aliases)
                || expr_contains_empty_snapshot_call(&i.orelse, aliases)
        }
        Expr::Tuple(t) => t
            .elts
            .iter()
            .any(|e| expr_contains_empty_snapshot_call(e, aliases)),
        Expr::List(l) => l
            .elts
            .iter()
            .any(|e| expr_contains_empty_snapshot_call(e, aliases)),
        Expr::Set(s) => s
            .elts
            .iter()
            .any(|e| expr_contains_empty_snapshot_call(e, aliases)),
        Expr::Dict(d) => d.items.iter().any(|it| {
            it.key
                .as_ref()
                .is_some_and(|k| expr_contains_empty_snapshot_call(k, aliases))
                || expr_contains_empty_snapshot_call(&it.value, aliases)
        }),
        Expr::Attribute(a) => expr_contains_empty_snapshot_call(&a.value, aliases),
        Expr::Subscript(s) => {
            expr_contains_empty_snapshot_call(&s.value, aliases)
                || expr_contains_empty_snapshot_call(&s.slice, aliases)
        }
        Expr::Await(a) => expr_contains_empty_snapshot_call(&a.value, aliases),
        Expr::Yield(y) => y
            .value
            .as_ref()
            .is_some_and(|v| expr_contains_empty_snapshot_call(v, aliases)),
        Expr::YieldFrom(y) => expr_contains_empty_snapshot_call(&y.value, aliases),
        Expr::Named(n) => expr_contains_empty_snapshot_call(&n.value, aliases),
        Expr::Starred(s) => expr_contains_empty_snapshot_call(&s.value, aliases),
        Expr::Lambda(l) => expr_contains_empty_snapshot_call(&l.body, aliases),
        Expr::ListComp(c) => {
            expr_contains_empty_snapshot_call(&c.elt, aliases)
                || c.generators
                    .iter()
                    .any(|g| expr_contains_empty_snapshot_call(&g.iter, aliases))
        }
        Expr::DictComp(c) => {
            c.key
                .as_ref()
                .is_some_and(|k| expr_contains_empty_snapshot_call(k, aliases))
                || expr_contains_empty_snapshot_call(&c.value, aliases)
                || c.generators
                    .iter()
                    .any(|g| expr_contains_empty_snapshot_call(&g.iter, aliases))
        }
        Expr::SetComp(c) => expr_contains_empty_snapshot_call(&c.elt, aliases),
        Expr::Generator(c) => expr_contains_empty_snapshot_call(&c.elt, aliases),
        _ => false,
    }
}

fn stmts_have_empty_snapshot_call(stmts: &[Stmt], aliases: &SnapshotAliases) -> bool {
    for stmt in stmts {
        match stmt {
            Stmt::Assert(a) => {
                if expr_contains_empty_snapshot_call(&a.test, aliases)
                    || a.msg
                        .as_ref()
                        .is_some_and(|m| expr_contains_empty_snapshot_call(m, aliases))
                {
                    return true;
                }
            }
            Stmt::Assign(a) => {
                if expr_contains_empty_snapshot_call(&a.value, aliases) {
                    return true;
                }
            }
            Stmt::AnnAssign(a) => {
                if a.value
                    .as_ref()
                    .is_some_and(|v| expr_contains_empty_snapshot_call(v, aliases))
                {
                    return true;
                }
            }
            Stmt::AugAssign(a) => {
                if expr_contains_empty_snapshot_call(&a.value, aliases) {
                    return true;
                }
            }
            Stmt::Return(r) => {
                if r.value
                    .as_ref()
                    .is_some_and(|v| expr_contains_empty_snapshot_call(v, aliases))
                {
                    return true;
                }
            }
            Stmt::Expr(e) => {
                if expr_contains_empty_snapshot_call(&e.value, aliases) {
                    return true;
                }
            }
            Stmt::FunctionDef(f) => {
                if f.decorator_list
                    .iter()
                    .any(|d| expr_contains_empty_snapshot_call(&d.expression, aliases))
                    || stmts_have_empty_snapshot_call(&f.body, aliases)
                {
                    return true;
                }
            }
            Stmt::ClassDef(c) => {
                if stmts_have_empty_snapshot_call(&c.body, aliases) {
                    return true;
                }
            }
            Stmt::If(i) => {
                if expr_contains_empty_snapshot_call(&i.test, aliases)
                    || stmts_have_empty_snapshot_call(&i.body, aliases)
                    || i.elif_else_clauses.iter().any(|cl| {
                        cl.test
                            .as_ref()
                            .is_some_and(|t| expr_contains_empty_snapshot_call(t, aliases))
                            || stmts_have_empty_snapshot_call(&cl.body, aliases)
                    })
                {
                    return true;
                }
            }
            Stmt::For(f) => {
                if expr_contains_empty_snapshot_call(&f.iter, aliases)
                    || stmts_have_empty_snapshot_call(&f.body, aliases)
                    || stmts_have_empty_snapshot_call(&f.orelse, aliases)
                {
                    return true;
                }
            }
            Stmt::While(w) => {
                if expr_contains_empty_snapshot_call(&w.test, aliases)
                    || stmts_have_empty_snapshot_call(&w.body, aliases)
                    || stmts_have_empty_snapshot_call(&w.orelse, aliases)
                {
                    return true;
                }
            }
            Stmt::With(w) => {
                if w.items
                    .iter()
                    .any(|it| expr_contains_empty_snapshot_call(&it.context_expr, aliases))
                    || stmts_have_empty_snapshot_call(&w.body, aliases)
                {
                    return true;
                }
            }
            Stmt::Try(t) => {
                if stmts_have_empty_snapshot_call(&t.body, aliases)
                    || stmts_have_empty_snapshot_call(&t.orelse, aliases)
                    || stmts_have_empty_snapshot_call(&t.finalbody, aliases)
                    || t.handlers.iter().any(|h| {
                        let ExceptHandler::ExceptHandler(eh) = h;
                        stmts_have_empty_snapshot_call(&eh.body, aliases)
                    })
                {
                    return true;
                }
            }
            Stmt::Match(m)
                if expr_contains_empty_snapshot_call(&m.subject, aliases)
                    || m.cases
                        .iter()
                        .any(|c| stmts_have_empty_snapshot_call(&c.body, aliases)) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

pub fn stmt_has_empty_inline_snapshot_call(stmts: &[Stmt]) -> bool {
    let aliases = SnapshotAliases::from_module(stmts, &["inline_snapshot"]);
    stmts_have_empty_snapshot_call(stmts, &aliases)
}

#[derive(Debug, Clone)]
struct SnapshotCallSite {
    inner_start: usize,
    inner_end: usize,
    call_start_line: u32,
    call_end_line: u32,
    call_col: u32,
    call_range_start: usize,
    call_range_end: usize,
}

fn collect_calls_in_expr(
    expr: &Expr,
    source: &str,
    line_idx: &LineIndex,
    aliases: &SnapshotAliases,
    out: &mut Vec<SnapshotCallSite>,
) {
    match expr {
        Expr::Call(c) => {
            if aliases.matches_callee(&c.func) {
                let args_range = c.arguments.range();
                let open = args_range.start().to_usize();
                let close = args_range.end().to_usize();
                let bytes = source.as_bytes();
                if open < close
                    && close <= bytes.len()
                    && bytes[open] == b'('
                    && bytes[close - 1] == b')'
                {
                    let cr = c.range();
                    let (start_line, start_col) = line_idx.line_col(cr.start().to_u32());
                    let end_line = line_idx.line(cr.end().to_u32().saturating_sub(1));
                    out.push(SnapshotCallSite {
                        inner_start: open + 1,
                        inner_end: close - 1,
                        call_start_line: start_line,
                        call_end_line: end_line,
                        call_col: start_col.saturating_sub(1),
                        call_range_start: cr.start().to_usize(),
                        call_range_end: cr.end().to_usize(),
                    });
                }
            }
            collect_calls_in_expr(&c.func, source, line_idx, aliases, out);
            for a in &c.arguments.args {
                collect_calls_in_expr(a, source, line_idx, aliases, out);
            }
            for kw in &c.arguments.keywords {
                collect_calls_in_expr(&kw.value, source, line_idx, aliases, out);
            }
        }
        Expr::Compare(c) => {
            for x in &c.operands {
                collect_calls_in_expr(x, source, line_idx, aliases, out);
            }
        }
        Expr::BinOp(b) => {
            collect_calls_in_expr(&b.left, source, line_idx, aliases, out);
            collect_calls_in_expr(&b.right, source, line_idx, aliases, out);
        }
        Expr::UnaryOp(u) => collect_calls_in_expr(&u.operand, source, line_idx, aliases, out),
        Expr::BoolOp(b) => {
            for v in &b.values {
                collect_calls_in_expr(v, source, line_idx, aliases, out);
            }
        }
        Expr::If(i) => {
            collect_calls_in_expr(&i.test, source, line_idx, aliases, out);
            collect_calls_in_expr(&i.body, source, line_idx, aliases, out);
            collect_calls_in_expr(&i.orelse, source, line_idx, aliases, out);
        }
        Expr::Tuple(t) => {
            for e in &t.elts {
                collect_calls_in_expr(e, source, line_idx, aliases, out);
            }
        }
        Expr::List(l) => {
            for e in &l.elts {
                collect_calls_in_expr(e, source, line_idx, aliases, out);
            }
        }
        Expr::Set(s) => {
            for e in &s.elts {
                collect_calls_in_expr(e, source, line_idx, aliases, out);
            }
        }
        Expr::Dict(d) => {
            for it in &d.items {
                if let Some(k) = &it.key {
                    collect_calls_in_expr(k, source, line_idx, aliases, out);
                }
                collect_calls_in_expr(&it.value, source, line_idx, aliases, out);
            }
        }
        Expr::Attribute(a) => collect_calls_in_expr(&a.value, source, line_idx, aliases, out),
        Expr::Subscript(s) => {
            collect_calls_in_expr(&s.value, source, line_idx, aliases, out);
            collect_calls_in_expr(&s.slice, source, line_idx, aliases, out);
        }
        Expr::Await(a) => collect_calls_in_expr(&a.value, source, line_idx, aliases, out),
        Expr::Named(n) => collect_calls_in_expr(&n.value, source, line_idx, aliases, out),
        Expr::Starred(s) => collect_calls_in_expr(&s.value, source, line_idx, aliases, out),
        Expr::Lambda(l) => collect_calls_in_expr(&l.body, source, line_idx, aliases, out),
        _ => {}
    }
}

fn collect_calls_in_stmts(
    stmts: &[Stmt],
    source: &str,
    line_idx: &LineIndex,
    aliases: &SnapshotAliases,
    out: &mut Vec<SnapshotCallSite>,
) {
    for stmt in stmts {
        match stmt {
            Stmt::Assert(a) => {
                collect_calls_in_expr(&a.test, source, line_idx, aliases, out);
                if let Some(m) = &a.msg {
                    collect_calls_in_expr(m, source, line_idx, aliases, out);
                }
            }
            Stmt::Assign(a) => collect_calls_in_expr(&a.value, source, line_idx, aliases, out),
            Stmt::AnnAssign(a) => {
                if let Some(v) = &a.value {
                    collect_calls_in_expr(v, source, line_idx, aliases, out);
                }
            }
            Stmt::AugAssign(a) => collect_calls_in_expr(&a.value, source, line_idx, aliases, out),
            Stmt::Return(r) => {
                if let Some(v) = &r.value {
                    collect_calls_in_expr(v, source, line_idx, aliases, out);
                }
            }
            Stmt::Expr(e) => collect_calls_in_expr(&e.value, source, line_idx, aliases, out),
            Stmt::FunctionDef(f) => {
                collect_calls_in_stmts(&f.body, source, line_idx, aliases, out);
            }
            Stmt::ClassDef(c) => {
                collect_calls_in_stmts(&c.body, source, line_idx, aliases, out);
            }
            Stmt::If(i) => {
                collect_calls_in_expr(&i.test, source, line_idx, aliases, out);
                collect_calls_in_stmts(&i.body, source, line_idx, aliases, out);
                for cl in &i.elif_else_clauses {
                    if let Some(t) = &cl.test {
                        collect_calls_in_expr(t, source, line_idx, aliases, out);
                    }
                    collect_calls_in_stmts(&cl.body, source, line_idx, aliases, out);
                }
            }
            Stmt::For(f) => {
                collect_calls_in_expr(&f.iter, source, line_idx, aliases, out);
                collect_calls_in_stmts(&f.body, source, line_idx, aliases, out);
                collect_calls_in_stmts(&f.orelse, source, line_idx, aliases, out);
            }
            Stmt::While(w) => {
                collect_calls_in_expr(&w.test, source, line_idx, aliases, out);
                collect_calls_in_stmts(&w.body, source, line_idx, aliases, out);
                collect_calls_in_stmts(&w.orelse, source, line_idx, aliases, out);
            }
            Stmt::With(w) => {
                for it in &w.items {
                    collect_calls_in_expr(&it.context_expr, source, line_idx, aliases, out);
                }
                collect_calls_in_stmts(&w.body, source, line_idx, aliases, out);
            }
            Stmt::Try(t) => {
                collect_calls_in_stmts(&t.body, source, line_idx, aliases, out);
                collect_calls_in_stmts(&t.orelse, source, line_idx, aliases, out);
                collect_calls_in_stmts(&t.finalbody, source, line_idx, aliases, out);
                for h in &t.handlers {
                    let ExceptHandler::ExceptHandler(eh) = h;
                    collect_calls_in_stmts(&eh.body, source, line_idx, aliases, out);
                }
            }
            Stmt::Match(m) => {
                collect_calls_in_expr(&m.subject, source, line_idx, aliases, out);
                for c in &m.cases {
                    collect_calls_in_stmts(&c.body, source, line_idx, aliases, out);
                }
            }
            _ => {}
        }
    }
}

fn format_replacement_with_eol(literal: &str, eol: &str) -> String {
    if eol == "\n" {
        literal.to_string()
    } else {
        literal.replace('\n', eol)
    }
}

fn match_call_site<'a>(
    sites: &'a [SnapshotCallSite],
    line_idx: &LineIndex,
    obs: &SnapshotObservation,
) -> Option<&'a SnapshotCallSite> {
    let mut exact_line: Vec<&SnapshotCallSite> = sites
        .iter()
        .filter(|s| s.call_start_line == obs.lineno)
        .collect();
    if exact_line.is_empty() {
        exact_line = sites
            .iter()
            .filter(|s| s.call_start_line <= obs.lineno && obs.lineno <= s.call_end_line)
            .collect();
    }
    if exact_line.len() == 1 {
        return Some(exact_line[0]);
    }
    if exact_line.is_empty() {
        return None;
    }
    if let Some(col) = obs.col_offset {
        let by_col: Vec<&SnapshotCallSite> = exact_line
            .iter()
            .copied()
            .filter(|s| s.call_col == col)
            .collect();
        if by_col.len() == 1 {
            return Some(by_col[0]);
        }
        if let Some(line_start) = line_idx.line_start(obs.lineno) {
            let abs_off = (line_start + col) as usize;
            let containing: Vec<&SnapshotCallSite> = exact_line
                .iter()
                .copied()
                .filter(|s| s.call_range_start <= abs_off && abs_off <= s.call_range_end)
                .collect();
            if containing.len() == 1 {
                return Some(containing[0]);
            }
        }
    }
    None
}

fn evict_caches_for_files(root: &Path, updated_rel_files: &[String]) {
    if updated_rel_files.is_empty() {
        return;
    }
    let updated: FxHashSet<&str> = updated_rel_files.iter().map(String::as_str).collect();
    let cache_dir = root.join(".ryjin_cache");

    let green_path = cache_dir.join("sem_green_v1.json");
    if let Ok(bytes) = std::fs::read(&green_path)
        && let Ok(mut val) = serde_json::from_slice::<serde_json::Value>(&bytes)
        && let Some(files) = val.get_mut("files").and_then(|v| v.as_object_mut())
    {
        for rel in updated_rel_files {
            files.remove(rel);
        }
        if let Ok(out) = serde_json::to_vec(&val) {
            let _ = std::fs::write(&green_path, out);
        }
    }

    let dep_path = cache_dir.join("dep_graph_v1.json");
    if let Ok(bytes) = std::fs::read(&dep_path)
        && let Ok(nodes) = serde_json::from_slice::<Vec<serde_json::Value>>(&bytes)
    {
        let filtered: Vec<serde_json::Value> = nodes
            .into_iter()
            .filter(|n| {
                n.get("rel_path")
                    .and_then(|v| v.as_str())
                    .is_none_or(|rp| !updated.contains(rp))
            })
            .collect();
        if let Ok(out) = serde_json::to_vec(&filtered) {
            let _ = std::fs::write(&dep_path, out);
        }
    }
}

pub fn apply_snapshot_updates(
    root: &Path,
    observations: &[SnapshotObservation],
) -> Result<SnapshotPatchOutcome> {
    if observations.is_empty() {
        return Ok(SnapshotPatchOutcome::default());
    }
    let root_canon = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let mut by_file: BTreeMap<PathBuf, Vec<&SnapshotObservation>> = BTreeMap::new();
    for obs in observations {
        let p = PathBuf::from(&obs.file);
        by_file.entry(p).or_default().push(obs);
    }

    let mut outcome = SnapshotPatchOutcome::default();
    for (file_path, file_obs) in by_file {
        let rel = file_path
            .strip_prefix(&root_canon)
            .or_else(|_| file_path.strip_prefix(root))
            .unwrap_or(&file_path)
            .to_string_lossy()
            .replace('\\', "/");

        let source = match read_source(&file_path) {
            Ok(s) => s,
            Err(err) => {
                outcome.conflicts.push(format!(
                    "{rel}: failed to read file for snapshot update: {err}"
                ));
                continue;
            }
        };
        let parsed = match parse_module(&source) {
            Ok(m) => m,
            Err(err) => {
                outcome.conflicts.push(format!(
                    "{rel}: failed to parse file for snapshot update: {err:?}"
                ));
                continue;
            }
        };

        let line_idx = LineIndex::from_source(&source);
        let aliases = SnapshotAliases::from_module(parsed.suite(), &["ryjin"]);
        let mut sites = Vec::new();
        collect_calls_in_stmts(parsed.suite(), &source, &line_idx, &aliases, &mut sites);

        let mut grouped: FxHashMap<(usize, usize), (u32, BTreeSet<&str>, bool)> =
            FxHashMap::default();
        let mut file_has_conflict = false;
        for obs in &file_obs {
            let Some(site) = match_call_site(&sites, &line_idx, obs) else {
                outcome.conflicts.push(format!(
                    "{rel}:{}: could not uniquely match snapshot() call site",
                    obs.lineno
                ));
                file_has_conflict = true;
                continue;
            };
            let entry = grouped
                .entry((site.inner_start, site.inner_end))
                .or_insert_with(|| (site.call_start_line, BTreeSet::new(), false));
            entry.1.insert(obs.formatted.as_str());
            if obs.needs_write {
                entry.2 = true;
            }
        }

        let mut edits: Vec<(usize, usize, String)> = Vec::new();
        for ((start, end), (line_no, values, any_needs_write)) in grouped {
            if values.len() > 1 {
                let mut iter = values.iter();
                let v1 = iter.next().copied().unwrap_or("");
                let v2 = iter.next().copied().unwrap_or("");
                outcome.conflicts.push(format!(
                    "{rel}:{line_no}: snapshot() received multiple distinct values in a single run ({v1} vs {v2}); move snapshot() out of loops or parametrize each expected value"
                ));
                file_has_conflict = true;
                continue;
            }
            if let Some(&target) = values.iter().next()
                && (any_needs_write || source[start..end].trim() != target.trim())
            {
                edits.push((start, end, target.to_string()));
            }
        }

        if file_has_conflict || edits.is_empty() {
            continue;
        }

        edits.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        let mut overlaps = false;
        for pair in edits.windows(2) {
            if pair[1].1 > pair[0].0 {
                overlaps = true;
                break;
            }
        }
        if overlaps {
            outcome.conflicts.push(format!(
                "{rel}: overlapping snapshot() edit ranges; aborted write"
            ));
            continue;
        }

        let eol = line_break(&source);
        let mut patched = source.clone();
        for (start, end, replacement) in &edits {
            let formatted = format_replacement_with_eol(replacement, eol);
            patched.replace_range(*start..*end, &formatted);
        }

        parse_module(&patched).map_err(|errs| {
            anyhow::anyhow!("patched snapshot file {rel} failed syntax validation: {errs:?}")
        })?;
        write_atomically(&file_path, patched.as_bytes())
            .with_context(|| format!("failed to atomically write updated snapshots to {rel}"))?;
        outcome.snapshots_updated += edits.len();
        outcome.files_updated.push(rel);
    }

    evict_caches_for_files(root, &outcome.files_updated);
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_inline_snapshot_detection_tracks_aliases() {
        let with_empty = parse_module(
            "from inline_snapshot import snapshot as snap\ndef test_a():\n    assert 1 == snap()\n",
        )
        .unwrap();
        assert!(stmt_has_empty_inline_snapshot_call(with_empty.suite()));

        let populated = parse_module(
            "from inline_snapshot import snapshot\ndef test_a():\n    assert 1 == snapshot(1)\n",
        )
        .unwrap();
        assert!(!stmt_has_empty_inline_snapshot_call(populated.suite()));
    }

    #[test]
    fn patcher_updates_reverse_offsets_and_rejects_loop_conflicts() {
        let dir = std::env::temp_dir().join(format!("ryjin_snap_unit_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("test_snap.py");
        std::fs::write(
            &file,
            "from ryjin import snapshot\n\ndef test_two():\n    assert 1 == snapshot() and 2 == snapshot()\n",
        )
        .unwrap();

        let obs = vec![
            SnapshotObservation {
                file: file.to_string_lossy().to_string(),
                lineno: 4,
                end_lineno: Some(4),
                col_offset: Some(16),
                formatted: "1".to_string(),
                needs_write: true,
            },
            SnapshotObservation {
                file: file.to_string_lossy().to_string(),
                lineno: 4,
                end_lineno: Some(4),
                col_offset: Some(36),
                formatted: "2".to_string(),
                needs_write: true,
            },
        ];
        let out = apply_snapshot_updates(&dir, &obs).unwrap();
        assert!(out.conflicts.is_empty(), "{:?}", out.conflicts);
        assert_eq!(out.snapshots_updated, 2);
        let updated = std::fs::read_to_string(&file).unwrap();
        assert!(
            updated.contains("1 == snapshot(1) and 2 == snapshot(2)"),
            "{updated}"
        );

        let conflict_obs = vec![
            SnapshotObservation {
                file: file.to_string_lossy().to_string(),
                lineno: 4,
                end_lineno: Some(4),
                col_offset: Some(16),
                formatted: "1".to_string(),
                needs_write: false,
            },
            SnapshotObservation {
                file: file.to_string_lossy().to_string(),
                lineno: 4,
                end_lineno: Some(4),
                col_offset: Some(16),
                formatted: "9".to_string(),
                needs_write: true,
            },
        ];
        let res = apply_snapshot_updates(&dir, &conflict_obs).unwrap();
        assert_eq!(res.conflicts.len(), 1);
        assert_eq!(res.snapshots_updated, 0);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), updated);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
