//! Two-stage semantic AST fingerprinting and statement-bijection line/arc remapping
//! for `--replay-cache`, built on `heki_semantic::semantic_fingerprint`.

use crate::semantic_hazards::{
    ModuleHazardFlags, NON_DETERMINISTIC_CALLS, analyze_module_hazards,
    resolve_target_runtime_profile,
};
use heki_ast::raw_ast::{ExceptHandler, Expr, Stmt, StmtClassDef, StmtFunctionDef};
use heki_ast::{LineIndex, ParsedModule, Ranged, parse_module, read_source};
use heki_env::{PythonVersion, RuntimeProfile};
use heki_semantic::{GuardKind, SemanticModel, analyze_module, semantic_fingerprint};
use ignore::WalkBuilder;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

pub const SKIP_DIRS: &[&str] = &[
    ".git",
    ".venv",
    "venv",
    "env",
    "node_modules",
    "__pycache__",
    ".ryjin_cache",
    ".pytest_cache",
    "target",
    "build",
    "dist",
    ".tox",
    ".nox",
    ".mypy_cache",
    ".ruff_cache",
    ".eggs",
    "site-packages",
];

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SymbolFp {
    pub body_fp: String,
    pub first_lineno: u32,
    pub end_lineno: u32,
    pub live_stmt_lines: Vec<u32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ModuleFp {
    pub file_hash: String,
    pub top_level_fp: String,
    pub top_level_lines: Vec<u32>,
    pub unsafe_ast_shift: bool,
    pub symbols: BTreeMap<String, SymbolFp>,
    #[serde(default)]
    pub module_init_fp: String,
    #[serde(default)]
    pub uses_unmocked_nondeterminism: bool,
}

pub struct ModuleLineRemap {
    pub line_map: FxHashMap<u32, u32>,
    pub first_map: FxHashMap<u32, u32>,
    pub uniform_spans: Vec<(u32, u32, i64)>,
    pub changed_old_lines: FxHashSet<u32>,
}

impl ModuleLineRemap {
    pub fn map_line(&self, old_line: u32) -> Option<u32> {
        if self.changed_old_lines.contains(&old_line) {
            return None;
        }
        if let Some(&nl) = self.line_map.get(&old_line) {
            return Some(nl);
        }
        for &(start, end, delta) in &self.uniform_spans {
            if old_line >= start && old_line <= end {
                let shifted = old_line as i64 + delta;
                return (shifted > 0).then_some(shifted as u32);
            }
        }
        None
    }

    pub fn map_arc_endpoint(&self, endpoint: i64) -> Option<i64> {
        if endpoint < 0 {
            let old_first = (-endpoint) as u32;
            let &new_first = self.first_map.get(&old_first)?;
            Some(-(new_first as i64))
        } else {
            self.map_line(endpoint as u32).map(|ln| ln as i64)
        }
    }
}

fn start_line(line_idx: &LineIndex, node: &impl Ranged) -> u32 {
    line_idx.line(u32::from(node.range().start()))
}

fn end_line(line_idx: &LineIndex, node: &impl Ranged) -> u32 {
    let s = u32::from(node.range().start());
    let e = u32::from(node.range().end()).saturating_sub(1).max(s);
    line_idx.line(e)
}

fn dead_type_checking_lines(
    parsed: &ParsedModule,
    model: &SemanticModel,
    line_idx: &LineIndex,
) -> FxHashSet<u32> {
    let mut lines = FxHashSet::default();
    for clause in model.dead_clauses(parsed) {
        if clause.kind != GuardKind::TypeChecking {
            continue;
        }
        let s = line_idx.line(clause.span.start);
        let e = line_idx.line(clause.span.end.saturating_sub(1).max(clause.span.start));
        for ln in s..=e {
            lines.insert(ln);
        }
    }
    lines
}

fn is_docstring_stmt(stmt: &Stmt) -> bool {
    matches!(stmt, Stmt::Expr(e) if matches!(e.value.as_ref(), Expr::StringLiteral(_)))
}

fn find_def_keyword_line(line_idx: &LineIndex, src: &str, start_ln: u32, end_ln: u32) -> u32 {
    for ln in start_ln..=end_ln {
        if let Some(txt) = line_idx.line_text(src, ln) {
            let t = txt.trim_start();
            if t.starts_with("def ") || t.starts_with("async def ") {
                return ln;
            }
        }
    }
    start_ln
}

fn collect_live_stmt_lines(
    stmts: &[Stmt],
    is_block_top: bool,
    line_idx: &LineIndex,
    src: &str,
    dead_tc: &FxHashSet<u32>,
    out: &mut Vec<u32>,
) {
    for (idx, stmt) in stmts.iter().enumerate() {
        let ln = start_line(line_idx, stmt);
        if dead_tc.contains(&ln) || (is_block_top && idx == 0 && is_docstring_stmt(stmt)) {
            continue;
        }
        match stmt {
            Stmt::FunctionDef(f) => {
                for dec in &f.decorator_list {
                    let dl = start_line(line_idx, dec);
                    if !dead_tc.contains(&dl) {
                        out.push(dl);
                    }
                }
                let def_end = end_line(line_idx, f);
                out.push(find_def_keyword_line(line_idx, src, ln, def_end));
                collect_live_stmt_lines(&f.body, true, line_idx, src, dead_tc, out);
            }
            Stmt::ClassDef(c) => {
                for dec in &c.decorator_list {
                    let dl = start_line(line_idx, dec);
                    if !dead_tc.contains(&dl) {
                        out.push(dl);
                    }
                }
                out.push(ln);
                collect_live_stmt_lines(&c.body, true, line_idx, src, dead_tc, out);
            }
            Stmt::If(s) => {
                out.push(ln);
                collect_live_stmt_lines(&s.body, false, line_idx, src, dead_tc, out);
                for cl in &s.elif_else_clauses {
                    let cln = start_line(line_idx, cl);
                    if !dead_tc.contains(&cln) {
                        out.push(cln);
                        collect_live_stmt_lines(&cl.body, false, line_idx, src, dead_tc, out);
                    }
                }
            }
            Stmt::For(s) => {
                out.push(ln);
                collect_live_stmt_lines(&s.body, false, line_idx, src, dead_tc, out);
                collect_live_stmt_lines(&s.orelse, false, line_idx, src, dead_tc, out);
            }
            Stmt::While(s) => {
                out.push(ln);
                collect_live_stmt_lines(&s.body, false, line_idx, src, dead_tc, out);
                collect_live_stmt_lines(&s.orelse, false, line_idx, src, dead_tc, out);
            }
            Stmt::With(s) => {
                out.push(ln);
                collect_live_stmt_lines(&s.body, false, line_idx, src, dead_tc, out);
            }
            Stmt::Try(s) => {
                out.push(ln);
                collect_live_stmt_lines(&s.body, false, line_idx, src, dead_tc, out);
                for h in &s.handlers {
                    let ExceptHandler::ExceptHandler(eh) = h;
                    out.push(start_line(line_idx, eh));
                    collect_live_stmt_lines(&eh.body, false, line_idx, src, dead_tc, out);
                }
                collect_live_stmt_lines(&s.orelse, false, line_idx, src, dead_tc, out);
                collect_live_stmt_lines(&s.finalbody, false, line_idx, src, dead_tc, out);
            }
            _ => out.push(ln),
        }
    }
}

fn dedent_source(slice: &str) -> String {
    let min_indent = slice
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.bytes().take_while(|b| *b == b' ' || *b == b'\t').count())
        .min()
        .unwrap_or(0);
    let mut out = String::with_capacity(slice.len());
    for line in slice.lines() {
        if line.len() >= min_indent
            && line
                .bytes()
                .take(min_indent)
                .all(|b| b == b' ' || b == b'\t')
        {
            out.push_str(&line[min_indent..]);
        } else {
            out.push_str(line.trim_start());
        }
        out.push('\n');
    }
    out
}

fn hash_semantic_snippet(src: &str, raw_fallback: bool, profile: RuntimeProfile) -> String {
    if raw_fallback {
        return blake3::hash(src.as_bytes()).to_hex().to_string();
    }
    let Ok(parsed) = parse_module(src) else {
        return blake3::hash(src.as_bytes()).to_hex().to_string();
    };
    let model = analyze_module(&parsed, src, profile);
    semantic_fingerprint(&parsed, src, &model)
        .to_hex()
        .to_string()
}

struct SymbolScanCtx<'a> {
    src: &'a str,
    line_idx: &'a LineIndex,
    dead_tc: &'a FxHashSet<u32>,
    profile: RuntimeProfile,
    raw_fallback: bool,
    symbols: BTreeMap<String, SymbolFp>,
    dup_found: bool,
    stub_ranges: Vec<(usize, usize, String)>,
}

impl SymbolScanCtx<'_> {
    fn record_fn(&mut self, qualname: String, f: &StmtFunctionDef) {
        if self.symbols.contains_key(&qualname) {
            self.dup_found = true;
            return;
        }
        let start_off = usize::from(f.range().start());
        let end_off = usize::from(f.range().end());
        let def_start_ln = start_line(self.line_idx, f);
        let def_end_ln = end_line(self.line_idx, f);
        let first_lineno = find_def_keyword_line(self.line_idx, self.src, def_start_ln, def_end_ln);
        let snippet = dedent_source(&self.src[start_off..end_off.min(self.src.len())]);
        let body_fp = hash_semantic_snippet(&snippet, self.raw_fallback, self.profile);

        let mut live_stmt_lines = Vec::new();
        collect_live_stmt_lines(
            &f.body,
            true,
            self.line_idx,
            self.src,
            self.dead_tc,
            &mut live_stmt_lines,
        );
        live_stmt_lines.sort_unstable();
        live_stmt_lines.dedup();

        self.symbols.insert(
            qualname.clone(),
            SymbolFp {
                body_fp,
                first_lineno,
                end_lineno: def_end_ln,
                live_stmt_lines,
            },
        );
        if let (Some(first_stmt), Some(last_stmt)) = (f.body.first(), f.body.last()) {
            let b_start = usize::from(first_stmt.range().start());
            let b_end = usize::from(last_stmt.range().end());
            if b_start < b_end && b_end <= self.src.len() {
                self.stub_ranges
                    .push((b_start, b_end, format!("pass  # {qualname}")));
            }
        }
    }

    fn collect_class(&mut self, prefix: &str, c: &StmtClassDef, top_level_lines: &mut Vec<u32>) {
        for stmt in &c.body {
            match stmt {
                Stmt::FunctionDef(f) => {
                    for dec in &f.decorator_list {
                        let dl = start_line(self.line_idx, dec);
                        if !self.dead_tc.contains(&dl) {
                            top_level_lines.push(dl);
                        }
                    }
                    let def_start_ln = start_line(self.line_idx, f);
                    let def_end_ln = end_line(self.line_idx, f);
                    top_level_lines.push(find_def_keyword_line(
                        self.line_idx,
                        self.src,
                        def_start_ln,
                        def_end_ln,
                    ));
                    self.record_fn(format!("{prefix}.{}", f.name.as_str()), f);
                }
                Stmt::ClassDef(inner) => {
                    for dec in &inner.decorator_list {
                        let dl = start_line(self.line_idx, dec);
                        if !self.dead_tc.contains(&dl) {
                            top_level_lines.push(dl);
                        }
                    }
                    top_level_lines.push(start_line(self.line_idx, inner));
                    self.collect_class(
                        &format!("{prefix}.{}", inner.name.as_str()),
                        inner,
                        top_level_lines,
                    );
                }
                _ => {}
            }
        }
    }
}

pub fn fingerprint_module_source(src: &str) -> ModuleFp {
    fingerprint_module_source_with_profile(src, RuntimeProfile::from(PythonVersion::PY314))
}

pub fn fingerprint_module_source_with_profile(src: &str, profile: RuntimeProfile) -> ModuleFp {
    let file_hash = blake3::hash(src.as_bytes()).to_hex().to_string();
    let Ok(parsed) = parse_module(src) else {
        return ModuleFp {
            file_hash: file_hash.clone(),
            top_level_fp: file_hash.clone(),
            top_level_lines: Vec::new(),
            unsafe_ast_shift: true,
            symbols: BTreeMap::new(),
            module_init_fp: file_hash,
            uses_unmocked_nondeterminism: false,
        };
    };
    let model = analyze_module(&parsed, src, profile);
    let hazards = analyze_module_hazards(&parsed, src, &model);
    let unsafe_ast_shift = hazards
        .flags
        .contains(ModuleHazardFlags::INTROSPECTS_SOURCE_OR_DOC);
    let uses_unmocked_nondeterminism = hazards
        .flags
        .contains(ModuleHazardFlags::USES_NON_DETERMINISTIC_CALLS)
        && has_unmocked_nondeterminism_in_scopes(parsed.suite(), &model);
    let line_idx = LineIndex::from_source(src);
    let dead_tc = dead_type_checking_lines(&parsed, &model, &line_idx);
    let mut scan = SymbolScanCtx {
        src,
        line_idx: &line_idx,
        dead_tc: &dead_tc,
        profile,
        raw_fallback: unsafe_ast_shift,
        symbols: BTreeMap::new(),
        dup_found: false,
        stub_ranges: Vec::new(),
    };
    let mut top_level_lines = Vec::new();

    for (idx, stmt) in parsed.suite().iter().enumerate() {
        let ln = start_line(&line_idx, stmt);
        if dead_tc.contains(&ln) || (idx == 0 && is_docstring_stmt(stmt)) {
            continue;
        }
        match stmt {
            Stmt::FunctionDef(f) => {
                for dec in &f.decorator_list {
                    let dl = start_line(&line_idx, dec);
                    if !dead_tc.contains(&dl) {
                        top_level_lines.push(dl);
                    }
                }
                let def_end = end_line(&line_idx, f);
                top_level_lines.push(find_def_keyword_line(&line_idx, src, ln, def_end));
                scan.record_fn(f.name.as_str().to_string(), f);
            }
            Stmt::ClassDef(c) => {
                for dec in &c.decorator_list {
                    let dl = start_line(&line_idx, dec);
                    if !dead_tc.contains(&dl) {
                        top_level_lines.push(dl);
                    }
                }
                top_level_lines.push(ln);
                scan.collect_class(c.name.as_str(), c, &mut top_level_lines);
            }
            _ => collect_live_stmt_lines(
                std::slice::from_ref(stmt),
                false,
                &line_idx,
                src,
                &dead_tc,
                &mut top_level_lines,
            ),
        }
    }
    top_level_lines.sort_unstable();
    top_level_lines.dedup();

    let mut skeleton = String::with_capacity(src.len());
    scan.stub_ranges.sort_by_key(|(s, _, _)| *s);
    let mut cursor = 0usize;
    for (s, e, rep) in scan.stub_ranges {
        if s >= cursor && e <= src.len() {
            skeleton.push_str(&src[cursor..s]);
            skeleton.push_str(&rep);
            cursor = e;
        }
    }
    skeleton.push_str(&src[cursor..]);

    let top_level_fp = if unsafe_ast_shift || scan.dup_found {
        file_hash.clone()
    } else {
        hash_semantic_snippet(&skeleton, false, profile)
    };
    ModuleFp {
        file_hash,
        top_level_fp,
        top_level_lines,
        unsafe_ast_shift: unsafe_ast_shift || scan.dup_found,
        symbols: scan.symbols,
        module_init_fp: hazards.module_init_fp,
        uses_unmocked_nondeterminism,
    }
}

pub fn scan_repo_module_fps(root: &Path) -> (BTreeMap<String, ModuleFp>, BTreeMap<String, String>) {
    let profile = resolve_target_runtime_profile(root, None);
    scan_repo_module_fps_with_profile(root, profile)
}

pub fn scan_repo_module_fps_with_profile(
    root: &Path,
    profile: RuntimeProfile,
) -> (BTreeMap<String, ModuleFp>, BTreeMap<String, String>) {
    let mut fps = BTreeMap::new();
    let mut conftests = BTreeMap::new();
    let mut walker = WalkBuilder::new(root);
    walker
        .standard_filters(false)
        .hidden(false)
        .filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            if entry.file_type().is_some_and(|ft| ft.is_dir()) {
                let name = entry.file_name().to_string_lossy();
                return !SKIP_DIRS.contains(&name.as_ref());
            }
            true
        });
    for entry in walker.build().flatten() {
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("py") {
            continue;
        }
        let Ok(rel_p) = path.strip_prefix(root) else {
            continue;
        };
        let rel = rel_p.to_string_lossy().replace('\\', "/");
        let Ok(src) = read_source(path) else {
            continue;
        };
        let fp = fingerprint_module_source_with_profile(&src, profile);
        if entry.file_name() == "conftest.py" {
            conftests.insert(rel.clone(), fp.file_hash.clone());
        }
        fps.insert(rel, fp);
    }
    (fps, conftests)
}

pub fn hash_config_files(root: &Path, explicit_cfg: Option<&Path>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for name in [
        "pyproject.toml",
        "pytest.ini",
        ".pytest.ini",
        "pytest.toml",
        ".pytest.toml",
        "tox.ini",
        "setup.cfg",
        ".coveragerc",
    ] {
        let p = root.join(name);
        if let Ok(bytes) = std::fs::read(&p) {
            out.insert(name.to_string(), blake3::hash(&bytes).to_hex().to_string());
        }
    }
    if let Some(cf) = explicit_cfg {
        let p = if cf.is_absolute() {
            cf.to_path_buf()
        } else {
            root.join(cf)
        };
        if let Ok(bytes) = std::fs::read(&p) {
            out.insert(
                p.to_string_lossy().replace('\\', "/"),
                blake3::hash(&bytes).to_hex().to_string(),
            );
        }
    }
    out
}

fn has_unmocked_nondeterminism_in_scopes(stmts: &[Stmt], sem: &SemanticModel) -> bool {
    use heki_ast::raw_ast::visitor::{self, Visitor};

    let mut base_aliases = FxHashMap::default();
    for imp in &sem.imports {
        if imp.level > 0 || imp.scope.0 != 0 || imp.in_type_checking {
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
        if imp.has_alias || imp.is_from {
            base_aliases.insert(imp.bound_name.clone(), full);
        }
    }

    struct ScopeCheck<'a> {
        aliases: &'a FxHashMap<String, String>,
        nondet_calls: Vec<String>,
        patched_targets: FxHashSet<String>,
        time_mocked: bool,
    }
    impl ScopeCheck<'_> {
        fn resolve(&self, expr: &Expr) -> Option<String> {
            match expr {
                Expr::Name(n) => Some(
                    self.aliases
                        .get(n.id.as_str())
                        .cloned()
                        .unwrap_or_else(|| n.id.to_string()),
                ),
                Expr::Attribute(a) => Some(format!("{}.{}", self.resolve(&a.value)?, a.attr)),
                _ => None,
            }
        }
    }
    impl<'a> Visitor<'a> for ScopeCheck<'_> {
        fn visit_stmt(&mut self, stmt: &'a Stmt) {
            if matches!(stmt, Stmt::FunctionDef(_) | Stmt::ClassDef(_)) {
                return;
            }
            visitor::walk_stmt(self, stmt);
        }
        fn visit_expr(&mut self, expr: &'a Expr) {
            if let Expr::Call(call) = expr
                && let Some(dotted) = self.resolve(&call.func)
            {
                if NON_DETERMINISTIC_CALLS.contains(&dotted.as_str()) {
                    self.nondet_calls.push(dotted.clone());
                }
                if dotted.starts_with("time_machine.")
                    || dotted == "time_machine"
                    || dotted.starts_with("freezegun.")
                    || dotted == "freeze_time"
                {
                    self.time_mocked = true;
                }
                if matches!(dotted.as_str(), "monkeypatch.setattr" | "mock.patch") {
                    if let Some(Expr::StringLiteral(s)) = call.arguments.args.first()
                        && call.arguments.args.len() >= 2
                    {
                        self.patched_targets.insert(s.value.to_str().to_string());
                    } else if call.arguments.args.len() >= 2
                        && let Some(obj) = self.resolve(&call.arguments.args[0])
                        && let Expr::StringLiteral(attr) = &call.arguments.args[1]
                    {
                        self.patched_targets
                            .insert(format!("{obj}.{}", attr.value.to_str()));
                    }
                }
            }
            visitor::walk_expr(self, expr);
        }
    }

    fn scope_has_unmocked(
        body: &[Stmt],
        decorators: &[heki_ast::raw_ast::Decorator],
        aliases: &FxHashMap<String, String>,
    ) -> bool {
        let mut sc = ScopeCheck {
            aliases,
            nondet_calls: Vec::new(),
            patched_targets: FxHashSet::default(),
            time_mocked: false,
        };
        for d in decorators {
            if let Some(name) = sc.resolve(&d.expression)
                && (name.contains("time_machine")
                    || name.contains("freezegun")
                    || name.ends_with("freeze_time"))
            {
                sc.time_mocked = true;
            }
            if let Expr::Call(c) = &d.expression
                && let Some(name) = sc.resolve(&c.func)
                && (name.contains("time_machine")
                    || name.contains("freezegun")
                    || name.ends_with("freeze_time"))
            {
                sc.time_mocked = true;
            }
        }
        for s in body {
            sc.visit_stmt(s);
        }
        sc.nondet_calls.iter().any(|c| {
            let is_time_call = c.starts_with("time.") || c.starts_with("datetime.");
            !(sc.patched_targets.contains(c) || (sc.time_mocked && is_time_call))
        })
    }

    fn walk_scopes(
        stmts: &[Stmt],
        class_decs: &[heki_ast::raw_ast::Decorator],
        aliases: &FxHashMap<String, String>,
    ) -> bool {
        for stmt in stmts {
            match stmt {
                Stmt::FunctionDef(f) => {
                    let mut decs = class_decs.to_vec();
                    decs.extend(f.decorator_list.iter().cloned());
                    if scope_has_unmocked(&f.body, &decs, aliases)
                        || walk_scopes(&f.body, &[], aliases)
                    {
                        return true;
                    }
                }
                Stmt::ClassDef(c) => {
                    let mut decs = class_decs.to_vec();
                    decs.extend(c.decorator_list.iter().cloned());
                    if walk_scopes(&c.body, &decs, aliases) {
                        return true;
                    }
                }
                _ => {}
            }
        }
        false
    }

    scope_has_unmocked(stmts, &[], &base_aliases) || walk_scopes(stmts, &[], &base_aliases)
}

pub fn build_line_remap(old: &ModuleFp, new: &ModuleFp) -> Option<ModuleLineRemap> {
    if old.file_hash == new.file_hash || old.unsafe_ast_shift || new.unsafe_ast_shift {
        return None;
    }
    if old.top_level_lines.len() != new.top_level_lines.len() {
        return None;
    }
    let mut line_map = FxHashMap::default();
    let mut first_map = FxHashMap::default();
    let mut uniform_spans = Vec::new();
    let mut changed_old_lines = FxHashSet::default();
    for (&ol, &nl) in old.top_level_lines.iter().zip(new.top_level_lines.iter()) {
        line_map.insert(ol, nl);
    }
    for (qn, osym) in &old.symbols {
        let Some(nsym) = new.symbols.get(qn) else {
            changed_old_lines.extend(osym.live_stmt_lines.iter().copied());
            continue;
        };
        first_map.insert(osym.first_lineno, nsym.first_lineno);
        if osym.body_fp == nsym.body_fp && osym.live_stmt_lines.len() == nsym.live_stmt_lines.len()
        {
            let mut uniform_delta: Option<i64> = None;
            let mut is_uniform = !osym.live_stmt_lines.is_empty();
            for (&ol, &nl) in osym.live_stmt_lines.iter().zip(nsym.live_stmt_lines.iter()) {
                line_map.insert(ol, nl);
                let d = nl as i64 - ol as i64;
                if let Some(prev) = uniform_delta {
                    if prev != d {
                        is_uniform = false;
                    }
                } else {
                    uniform_delta = Some(d);
                }
            }
            if is_uniform
                && let Some(delta) = uniform_delta
                && (nsym.first_lineno as i64 - osym.first_lineno as i64) == delta
                && (nsym.end_lineno as i64 - osym.end_lineno as i64) == delta
            {
                uniform_spans.push((osym.first_lineno, osym.end_lineno, delta));
            }
        } else {
            changed_old_lines.extend(osym.live_stmt_lines.iter().copied());
        }
    }
    Some(ModuleLineRemap {
        line_map,
        first_map,
        uniform_spans,
        changed_old_lines,
    })
}
