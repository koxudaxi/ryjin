//! Parallel Rust `rayon` coverage analyzer and reporter (`term`, `term-missing`, `xml`, `lcov`, `json`)
//! plus dynamic subprocess reachability persistence (`.ryjin_cache/dyn_reach_v1.json`).

use crate::affected::discover_all_project_python_files;
use crate::cov_exclude::{
    ExcludeMatcher, evaluate_file_branches_with_dead_lines, range_is_excluded,
};
use anyhow::Result;
use heki_ast::raw_ast::{ExceptHandler, Expr, Stmt};
use heki_ast::{LineIndex, Ranged, parse_module, read_source};
use ignore::WalkBuilder;
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

pub use crate::cov_exclude::FileBranchCoverage;

#[derive(Debug, Clone, Serialize)]
pub struct FileCoverage {
    pub rel_path: String,
    pub executable_lines: Vec<u32>,
    pub hit_lines: Vec<u32>,
    pub missing_lines: Vec<u32>,
    pub percent: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct CoverageSummary {
    pub total_statements: usize,
    pub covered_statements: usize,
    pub percent: f64,
    pub files: Vec<FileCoverage>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BranchCoverageSummary {
    pub summary: CoverageSummary,
    pub branch_enabled: bool,
    pub total_branches: usize,
    pub covered_branches: usize,
    pub branch_percent: f64,
    pub combined_percent: f64,
    pub file_branches: BTreeMap<String, FileBranchCoverage>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct DynReachCache {
    /// Maps a reached module rel_path -> sorted list of test file rel_paths that invoked it.
    edges: BTreeMap<String, Vec<String>>,
}

pub fn cov_lines_cache_path(root: &Path) -> PathBuf {
    root.join(".ryjin_cache").join("cov_lines_v1.json")
}

pub fn load_and_merge_cov_cache(root: &Path, current: &mut FxHashMap<String, Vec<u32>>) {
    let Ok(bytes) = std::fs::read(cov_lines_cache_path(root)) else {
        return;
    };
    let Ok(prev) = serde_json::from_slice::<BTreeMap<String, Vec<u32>>>(&bytes) else {
        return;
    };
    for (file, lines) in prev {
        let entry = current.entry(file).or_default();
        let mut set: FxHashSet<u32> = entry.iter().copied().collect();
        set.extend(lines);
        let mut merged: Vec<u32> = set.into_iter().collect();
        merged.sort_unstable();
        *entry = merged;
    }
}

pub fn save_cov_cache(root: &Path, current: &FxHashMap<String, Vec<u32>>) {
    let mut sorted = BTreeMap::new();
    for (k, v) in current {
        let mut lines = v.clone();
        lines.sort_unstable();
        lines.dedup();
        sorted.insert(k.clone(), lines);
    }
    let dir = crate::cache_dir::ensure_ryjin_cache_dir(root);
    let path = dir.join("cov_lines_v1.json");
    if let Ok(bytes) = serde_json::to_vec(&sorted) {
        let _ = std::fs::write(path, bytes);
    }
}

pub use crate::cov_config::{ResolvedCovConfig, normalize_cov_source, resolve_cov_config};

/// Apply coverage configuration defaults and normalize `cov_sources`.
/// Returns `Ok(true)` when branch coverage is enabled by configuration.
pub fn apply_cov_config_defaults(
    root: &Path,
    cov_config: Option<&Path>,
    cov_sources: &mut Vec<String>,
    cov_fail_under: &mut Option<f64>,
) -> anyhow::Result<bool> {
    let resolved = resolve_cov_config(root, cov_config, cov_sources, *cov_fail_under)?;
    *cov_sources = resolved.sources;
    *cov_fail_under = resolved.fail_under;
    Ok(resolved.branch_enabled)
}

/// Parse `coverage.py` JSON output (`files.<path>.executed_lines`) into root-relative line hits.
pub fn parse_coverage_py_json_lines(
    root: &Path,
    json_path: &Path,
) -> Result<FxHashMap<String, Vec<u32>>> {
    let raw_bytes = std::fs::read(json_path)?;
    let doc: serde_json::Value = serde_json::from_slice(&raw_bytes)?;
    let files = doc["files"]
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("coverage JSON missing `files` object"))?;
    let mut out = FxHashMap::default();
    for (raw_path, meta) in files {
        let rel = normalize_cov_source(root, raw_path);
        let Some(arr) = meta["executed_lines"].as_array() else {
            continue;
        };
        let mut lines: Vec<u32> = arr
            .iter()
            .filter_map(|v| v.as_u64().map(|n| n as u32))
            .collect();
        lines.sort_unstable();
        lines.dedup();
        out.insert(rel, lines);
    }
    Ok(out)
}

pub fn dyn_reach_cache_path(root: &Path) -> std::path::PathBuf {
    root.join(".ryjin_cache").join("dyn_reach_v1.json")
}

pub fn load_dyn_reach(root: &Path) -> FxHashMap<String, Vec<String>> {
    std::fs::read(dyn_reach_cache_path(root))
        .ok()
        .and_then(|b| serde_json::from_slice::<DynReachCache>(&b).ok())
        .map(|c| c.edges.into_iter().collect())
        .unwrap_or_default()
}

pub fn merge_and_save_dyn_reach(root: &Path, new_edges: &FxHashMap<String, Vec<String>>) {
    if new_edges.is_empty() {
        return;
    }
    let path = dyn_reach_cache_path(root);
    let mut cache: DynReachCache = std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    for (reached, tests) in new_edges {
        let entry = cache.edges.entry(reached.clone()).or_default();
        let mut set: FxHashSet<String> = entry.iter().cloned().collect();
        for t in tests {
            set.insert(t.clone());
        }
        let mut merged: Vec<String> = set.into_iter().collect();
        merged.sort();
        *entry = merged;
    }
    let _ = crate::cache_dir::ensure_ryjin_cache_dir(root);
    if let Ok(bytes) = serde_json::to_vec_pretty(&cache) {
        let _ = std::fs::write(path, bytes);
    }
}

fn any_line_hit(covered: &FxHashSet<u32>, start: u32, end: u32) -> bool {
    (start..=end).any(|ln| covered.contains(&ln))
}

fn dead_type_checking_lines(
    parsed: &heki_ast::ParsedModule,
    source: &str,
    line_idx: &LineIndex,
) -> FxHashSet<u32> {
    let profile = heki_env::RuntimeProfile::from(heki_env::PythonVersion::PY315);
    let model = heki_semantic::analyze_module(parsed, source, profile);
    let mut lines = FxHashSet::default();
    for clause in model.dead_clauses(parsed) {
        if clause.kind != heki_semantic::GuardKind::TypeChecking {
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

struct StmtCollectCtx<'a> {
    parsed: &'a heki_ast::ParsedModule,
    line_idx: &'a LineIndex,
    source: &'a str,
    matcher: &'a ExcludeMatcher,
    dead_tc_lines: &'a FxHashSet<u32>,
    covered_hit_lines: &'a FxHashSet<u32>,
    out_stmts: Vec<u32>,
    out_hits: FxHashSet<u32>,
}

impl StmtCollectCtx<'_> {
    fn excluded(&self, start: u32, end: u32) -> bool {
        (start..=end).all(|ln| self.dead_tc_lines.contains(&ln))
            || range_is_excluded(self.line_idx, self.source, start, end, self.matcher)
    }

    fn record(&mut self, stmt_line: u32, hit_start: u32, hit_end: u32) {
        self.out_stmts.push(stmt_line);
        if any_line_hit(self.covered_hit_lines, hit_start, hit_end) {
            self.out_hits.insert(stmt_line);
        }
    }

    fn collect(&mut self, stmts: &[Stmt], skip_docstring: bool) {
        for (idx, stmt) in stmts.iter().enumerate() {
            if idx == 0
                && skip_docstring
                && let Stmt::Expr(e) = stmt
                && matches!(&*e.value, Expr::StringLiteral(_))
            {
                continue;
            }
            let start_line = self.line_idx.line(stmt.range().start().to_u32());
            let end_line = self.line_idx.line(stmt.range().end().to_u32());

            match stmt {
                Stmt::FunctionDef(f) => {
                    let (h_start, h_end) = self
                        .parsed
                        .clause_header_lines(stmt, self.line_idx)
                        .unwrap_or((start_line, start_line));
                    if !self.excluded(h_start, h_end) {
                        self.record(start_line, h_start, h_end);
                        self.collect(&f.body, true);
                    }
                }
                Stmt::ClassDef(c) => {
                    let (h_start, h_end) = self
                        .parsed
                        .clause_header_lines(stmt, self.line_idx)
                        .unwrap_or((start_line, start_line));
                    if !self.excluded(h_start, h_end) {
                        self.record(start_line, h_start, h_end);
                        self.collect(&c.body, true);
                    }
                }
                Stmt::If(i) => {
                    let (h_start, h_end) = self
                        .parsed
                        .clause_header_lines(stmt, self.line_idx)
                        .unwrap_or((start_line, start_line));
                    let is_tc = matches!(&*i.test, Expr::Name(n) if n.id.as_str() == "TYPE_CHECKING")
                        || matches!(&*i.test, Expr::Attribute(a) if a.attr.as_str() == "TYPE_CHECKING")
                        || self.dead_tc_lines.contains(&h_start);
                    if self.excluded(h_start, h_end) {
                        if is_tc {
                            for clause in &i.elif_else_clauses {
                                self.collect(&clause.body, false);
                            }
                        }
                        continue;
                    }
                    self.record(start_line, h_start, h_end);
                    self.collect(&i.body, false);
                    for clause in &i.elif_else_clauses {
                        let (cl_start, cl_hdr_end) = self
                            .parsed
                            .clause_header_lines(clause, self.line_idx)
                            .unwrap_or_else(|| {
                                let cs = self.line_idx.line(clause.range().start().to_u32());
                                (cs, cs)
                            });
                        if self.excluded(cl_start, cl_hdr_end) {
                            continue;
                        }
                        // Only `elif` introduces an executable header statement; bare `else:` does not.
                        if clause.test.is_some() {
                            self.record(cl_start, cl_start, cl_hdr_end);
                        }
                        self.collect(&clause.body, false);
                    }
                }
                Stmt::For(f) => {
                    let (h_start, h_end) = self
                        .parsed
                        .clause_header_lines(stmt, self.line_idx)
                        .unwrap_or((start_line, start_line));
                    if !self.excluded(h_start, h_end) {
                        self.record(start_line, h_start, h_end);
                        self.collect(&f.body, false);
                        self.collect(&f.orelse, false);
                    }
                }
                Stmt::While(w) => {
                    let (h_start, h_end) = self
                        .parsed
                        .clause_header_lines(stmt, self.line_idx)
                        .unwrap_or((start_line, start_line));
                    if !self.excluded(h_start, h_end) {
                        self.record(start_line, h_start, h_end);
                        self.collect(&w.body, false);
                        self.collect(&w.orelse, false);
                    }
                }
                Stmt::With(w) => {
                    let (h_start, h_end) = self
                        .parsed
                        .clause_header_lines(stmt, self.line_idx)
                        .unwrap_or((start_line, start_line));
                    if !self.excluded(h_start, h_end) {
                        self.record(start_line, h_start, h_end);
                        self.collect(&w.body, false);
                    }
                }
                Stmt::Try(t) => {
                    let (h_start, h_end) = self
                        .parsed
                        .clause_header_lines(stmt, self.line_idx)
                        .unwrap_or((start_line, start_line));
                    if self.excluded(h_start, h_end) {
                        continue;
                    }
                    self.record(start_line, h_start, h_end);
                    self.collect(&t.body, false);
                    for h in &t.handlers {
                        let (eh_start, eh_hdr_end) = self
                            .parsed
                            .clause_header_lines(h, self.line_idx)
                            .unwrap_or_else(|| {
                                let hs = self.line_idx.line(h.range().start().to_u32());
                                (hs, hs)
                            });
                        let ExceptHandler::ExceptHandler(eh) = h;
                        if !self.excluded(eh_start, eh_hdr_end) {
                            self.record(eh_start, eh_start, eh_hdr_end);
                            self.collect(&eh.body, false);
                        }
                    }
                    self.collect(&t.orelse, false);
                    self.collect(&t.finalbody, false);
                }
                Stmt::Match(m) => {
                    let (h_start, h_end) = self
                        .parsed
                        .clause_header_lines(stmt, self.line_idx)
                        .unwrap_or((start_line, start_line));
                    if self.excluded(h_start, h_end) {
                        continue;
                    }
                    self.record(start_line, h_start, h_end);
                    for case in &m.cases {
                        let (cs, ch) = self
                            .parsed
                            .clause_header_lines(case, self.line_idx)
                            .unwrap_or_else(|| {
                                let s = self.line_idx.line(case.range().start().to_u32());
                                (s, s)
                            });
                        if !self.excluded(cs, ch) {
                            self.collect(&case.body, false);
                        }
                    }
                }
                _ => {
                    if !self.excluded(start_line, end_line) {
                        self.record(start_line, start_line, end_line);
                    }
                }
            }
        }
    }
}

fn is_source_file_in_scope(
    rel: &str,
    cov_sources: &[String],
    collected_test_files: &FxHashSet<String>,
) -> bool {
    if collected_test_files.contains(rel) {
        return false;
    }
    let fname = Path::new(rel)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    if fname == "conftest.py"
        || (fname.starts_with("test_") && fname.ends_with(".py"))
        || fname.ends_with("_test.py")
        || rel.starts_with("tests/")
        || rel.starts_with("testing/")
    {
        return false;
    }
    if cov_sources.is_empty() {
        return true;
    }
    cov_sources.iter().any(|src| {
        let norm = src.trim_end_matches('/').replace('\\', "/");
        if norm == "." || norm.is_empty() {
            return true;
        }
        let mod_path = norm.replace('.', "/");
        rel == norm
            || rel.starts_with(&format!("{norm}/"))
            || rel == format!("src/{mod_path}.py")
            || rel.starts_with(&format!("src/{mod_path}/"))
            || rel == format!("{mod_path}.py")
            || rel.starts_with(&format!("{mod_path}/"))
    })
}

fn resolve_cov_source_paths(root: &Path, cov_sources: &[String]) -> Option<Vec<PathBuf>> {
    if cov_sources.is_empty() {
        return None;
    }
    let mut roots = Vec::new();
    for src in cov_sources {
        let norm = src.trim_end_matches('/').replace('\\', "/");
        if norm.is_empty() || norm == "." {
            return None;
        }
        let mod_path = norm.replace('.', "/");
        let candidates = [
            root.join(&norm),
            root.join(format!("{mod_path}.py")),
            root.join(&mod_path),
            root.join("src").join(format!("{mod_path}.py")),
            root.join("src").join(&mod_path),
        ];
        let mut matched = false;
        for cand in candidates {
            if cand.exists() {
                roots.push(cand);
                matched = true;
            }
        }
        if !matched {
            return None;
        }
    }
    let mut files = Vec::new();
    for p in roots {
        if p.is_file() {
            if p.extension().and_then(|e| e.to_str()) == Some("py") {
                files.push(p);
            }
            continue;
        }
        let walker = WalkBuilder::new(&p)
            .hidden(false)
            .git_ignore(true)
            .filter_entry(|entry| {
                if entry.depth() == 0 {
                    return true;
                }
                let name = entry.file_name().to_string_lossy();
                if entry.file_type().is_some_and(|ft| ft.is_dir()) {
                    return !matches!(name.as_ref(), "__pycache__" | ".venv" | ".git")
                        && !name.starts_with('.');
                }
                true
            })
            .build();
        for entry in walker.flatten() {
            let ep = entry.path();
            if ep.is_file() && ep.extension().and_then(|e| e.to_str()) == Some("py") {
                files.push(ep.to_path_buf());
            }
        }
    }
    files.sort();
    files.dedup();
    Some(files)
}

pub fn build_coverage_summary(
    root: &Path,
    raw_file_lines: &FxHashMap<String, Vec<u32>>,
    cov_sources: &[String],
) -> CoverageSummary {
    build_coverage_summary_with_tests(root, raw_file_lines, cov_sources, &FxHashSet::default())
}

pub fn build_coverage_summary_with_tests(
    root: &Path,
    raw_file_lines: &FxHashMap<String, Vec<u32>>,
    cov_sources: &[String],
    collected_test_files: &FxHashSet<String>,
) -> CoverageSummary {
    build_coverage_summary_scoped(
        root,
        raw_file_lines,
        cov_sources,
        &[],
        &[],
        &[],
        collected_test_files,
    )
}

pub fn extract_branch_arcs_from_response(
    resp: &serde_json::Value,
) -> FxHashMap<String, Vec<(u32, i32)>> {
    let mut out = FxHashMap::default();
    if let Some(obj) = resp["branch_arcs"].as_object() {
        for (rel, val) in obj {
            let Some(arr) = val.as_array() else { continue };
            let mut arcs = Vec::with_capacity(arr.len());
            for item in arr {
                if let Some(pair) = item.as_array()
                    && pair.len() >= 2
                    && let (Some(from), Some(to)) = (pair[0].as_u64(), pair[1].as_i64())
                {
                    arcs.push((from as u32, to as i32));
                }
            }
            arcs.sort_unstable();
            arcs.dedup();
            out.insert(rel.clone(), arcs);
        }
    }
    out
}

pub fn build_coverage_summary_scoped(
    root: &Path,
    raw_file_lines: &FxHashMap<String, Vec<u32>>,
    cov_sources: &[String],
    cov_omit: &[String],
    cov_run_include: &[String],
    cov_report_include: &[String],
    collected_test_files: &FxHashSet<String>,
) -> CoverageSummary {
    let cfg = ResolvedCovConfig {
        sources: cov_sources.to_vec(),
        omit: cov_omit.to_vec(),
        run_include: cov_run_include.to_vec(),
        report_include: cov_report_include.to_vec(),
        exclude_patterns: crate::cov_exclude::default_exclude_patterns(),
        fail_under: None,
        branch_enabled: false,
    };
    analyze_coverage_with_branches(
        root,
        raw_file_lines,
        &FxHashMap::default(),
        &cfg,
        collected_test_files,
    )
    .summary
}

pub fn analyze_coverage_with_branches(
    root: &Path,
    raw_file_lines: &FxHashMap<String, Vec<u32>>,
    raw_branch_arcs: &FxHashMap<String, Vec<(u32, i32)>>,
    cfg: &ResolvedCovConfig,
    collected_test_files: &FxHashSet<String>,
) -> BranchCoverageSummary {
    let matcher = ExcludeMatcher::new(&cfg.exclude_patterns);
    let run_inc = cfg.effective_run_include();
    let all_py = resolve_cov_source_paths(root, &cfg.sources)
        .unwrap_or_else(|| discover_all_project_python_files(root));
    let mut analyzed: Vec<(FileCoverage, Option<FileBranchCoverage>)> = all_py
        .par_iter()
        .filter_map(|path| {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(path)
                .to_string_lossy()
                .replace('\\', "/");
            if !is_source_file_in_scope(&rel, &cfg.sources, collected_test_files)
                || !crate::cov_config::matches_cov_file_filters(
                    root,
                    &rel,
                    &cfg.omit,
                    run_inc,
                    &cfg.report_include,
                )
            {
                return None;
            }
            let src = read_source(path).ok()?;
            let parsed = parse_module(&src).ok()?;
            let line_idx = LineIndex::from_source(&src);
            let hit_set: FxHashSet<u32> = raw_file_lines
                .get(&rel)
                .map(|v| v.iter().copied().collect())
                .unwrap_or_default();

            let dead_tc_lines = dead_type_checking_lines(&parsed, &src, &line_idx);
            let mut ctx = StmtCollectCtx {
                parsed: &parsed,
                line_idx: &line_idx,
                source: &src,
                matcher: &matcher,
                dead_tc_lines: &dead_tc_lines,
                covered_hit_lines: &hit_set,
                out_stmts: Vec::new(),
                out_hits: FxHashSet::default(),
            };
            ctx.collect(parsed.suite(), true);
            let mut exec_stmts = ctx.out_stmts;
            let hit_stmts = ctx.out_hits;
            exec_stmts.sort_unstable();
            exec_stmts.dedup();

            let mut hit_lines: Vec<u32> = exec_stmts
                .iter()
                .copied()
                .filter(|ln| hit_stmts.contains(ln))
                .collect();
            hit_lines.sort_unstable();
            let missing_lines: Vec<u32> = exec_stmts
                .iter()
                .copied()
                .filter(|ln| !hit_stmts.contains(ln))
                .collect();
            let percent = if exec_stmts.is_empty() {
                100.0
            } else {
                (hit_lines.len() as f64 / exec_stmts.len() as f64) * 100.0
            };

            let branch_cov = cfg.branch_enabled.then(|| {
                let arcs = raw_branch_arcs.get(&rel).map(Vec::as_slice).unwrap_or(&[]);
                evaluate_file_branches_with_dead_lines(
                    rel.clone(),
                    parsed.suite(),
                    &line_idx,
                    &src,
                    &matcher,
                    &dead_tc_lines,
                    arcs,
                )
            });

            Some((
                FileCoverage {
                    rel_path: rel,
                    executable_lines: exec_stmts,
                    hit_lines,
                    missing_lines,
                    percent,
                },
                branch_cov,
            ))
        })
        .collect();

    analyzed.sort_by(|a, b| a.0.rel_path.cmp(&b.0.rel_path));
    let mut files = Vec::with_capacity(analyzed.len());
    let mut file_branches = BTreeMap::new();
    let mut total_branches = 0usize;
    let mut covered_branches = 0usize;
    for (fc, bc) in analyzed {
        if let Some(b) = bc {
            total_branches += b.total_branches;
            covered_branches += b.covered_branches;
            file_branches.insert(fc.rel_path.clone(), b);
        }
        files.push(fc);
    }
    let total_statements: usize = files.iter().map(|f| f.executable_lines.len()).sum();
    let covered_statements: usize = files.iter().map(|f| f.hit_lines.len()).sum();
    let percent = if total_statements == 0 {
        100.0
    } else {
        (covered_statements as f64 / total_statements as f64) * 100.0
    };
    let branch_percent = if total_branches == 0 {
        100.0
    } else {
        (covered_branches as f64 / total_branches as f64) * 100.0
    };
    let combined_denom = total_statements + total_branches;
    let combined_percent = if !cfg.branch_enabled {
        percent
    } else if combined_denom == 0 {
        100.0
    } else {
        ((covered_statements + covered_branches) as f64 / combined_denom as f64) * 100.0
    };

    BranchCoverageSummary {
        summary: CoverageSummary {
            total_statements,
            covered_statements,
            percent,
            files,
        },
        branch_enabled: cfg.branch_enabled,
        total_branches,
        covered_branches,
        branch_percent,
        combined_percent,
        file_branches,
    }
}

pub fn format_line_ranges(lines: &[u32]) -> String {
    if lines.is_empty() {
        return String::new();
    }
    let mut parts = Vec::new();
    let mut start = lines[0];
    let mut prev = lines[0];
    for &ln in &lines[1..] {
        if ln == prev + 1 {
            prev = ln;
        } else {
            if start == prev {
                parts.push(start.to_string());
            } else {
                parts.push(format!("{start}-{prev}"));
            }
            start = ln;
            prev = ln;
        }
    }
    if start == prev {
        parts.push(start.to_string());
    } else {
        parts.push(format!("{start}-{prev}"));
    }
    parts.join(", ")
}

fn render_term_inner(
    summary: &CoverageSummary,
    branch: Option<&BranchCoverageSummary>,
    include_missing: bool,
) -> String {
    let mut out = String::new();
    let name_w = summary
        .files
        .iter()
        .map(|f| f.rel_path.len())
        .max()
        .unwrap_or(8)
        .max(8);
    let br_hdr = if branch.is_some() {
        "  Branch  BrPart"
    } else {
        ""
    };
    let miss_hdr = if include_missing { "   Missing" } else { "" };
    let _ = writeln!(
        out,
        "{:<width$}  Stmts   Miss{br_hdr}  Cover{miss_hdr}",
        "Name",
        width = name_w
    );
    let mut total_partial = 0usize;
    for f in &summary.files {
        let stmts = f.executable_lines.len();
        let miss = f.missing_lines.len();
        let (br_cols, pct) = if let Some(b) = branch {
            let (nb, bp, cb) = b
                .file_branches
                .get(&f.rel_path)
                .map(|x| (x.total_branches, x.partial_branches, x.covered_branches))
                .unwrap_or((0, 0, 0));
            total_partial += bp;
            let denom = stmts + nb;
            let p = if denom == 0 {
                100.0
            } else {
                ((f.hit_lines.len() + cb) as f64 / denom as f64) * 100.0
            };
            (format!("  {nb:>6}  {bp:>6}"), p)
        } else {
            (String::new(), f.percent)
        };
        if include_missing {
            let _ = writeln!(
                out,
                "{:<width$}  {:>5}  {:>5}{br_cols}  {:>5.1}%  {}",
                f.rel_path,
                stmts,
                miss,
                pct,
                format_line_ranges(&f.missing_lines),
                width = name_w
            );
        } else {
            let _ = writeln!(
                out,
                "{:<width$}  {:>5}  {:>5}{br_cols}  {:>5.1}%",
                f.rel_path,
                stmts,
                miss,
                pct,
                width = name_w
            );
        }
    }
    let total_miss = summary
        .total_statements
        .saturating_sub(summary.covered_statements);
    let (tot_br, tot_pct) = match branch {
        Some(b) => (
            format!("  {:>6}  {:>6}", b.total_branches, total_partial),
            b.combined_percent,
        ),
        None => (String::new(), summary.percent),
    };
    let _ = writeln!(
        out,
        "{:<width$}  {:>5}  {:>5}{tot_br}  {:>5.1}%",
        "TOTAL",
        summary.total_statements,
        total_miss,
        tot_pct,
        width = name_w
    );
    out
}

pub fn render_term_report(summary: &CoverageSummary, include_missing: bool) -> String {
    render_term_inner(summary, None, include_missing)
}

pub fn render_term_report_with_branches(
    rep: &BranchCoverageSummary,
    include_missing: bool,
) -> String {
    render_term_inner(
        &rep.summary,
        rep.branch_enabled.then_some(rep),
        include_missing,
    )
}

fn render_cobertura_inner(
    summary: &CoverageSummary,
    branch: Option<&BranchCoverageSummary>,
) -> String {
    let line_rate = if summary.total_statements == 0 {
        1.0
    } else {
        summary.covered_statements as f64 / summary.total_statements as f64
    };
    let br_attr = |cov: usize, tot: usize| {
        let rate = if tot == 0 {
            1.0
        } else {
            cov as f64 / tot as f64
        };
        (
            rate,
            format!(r#" branches-valid="{tot}" branches-covered="{cov}" branch-rate="{rate:.4}""#),
        )
    };
    let mut out = String::new();
    let _ = writeln!(out, r#"<?xml version="1.0" ?>"#);
    if let Some(b) = branch {
        let (br_rate, attrs) = br_attr(b.covered_branches, b.total_branches);
        let _ = writeln!(
            out,
            r#"<coverage version="0.3.0" lines-valid="{}" lines-covered="{}" line-rate="{:.4}"{attrs}>"#,
            summary.total_statements, summary.covered_statements, line_rate
        );
        let _ = writeln!(out, "  <packages>");
        let _ = writeln!(
            out,
            r#"    <package name="." line-rate="{:.4}" branch-rate="{:.4}">"#,
            line_rate, br_rate
        );
    } else {
        let _ = writeln!(
            out,
            r#"<coverage version="0.1.0" lines-valid="{}" lines-covered="{}" line-rate="{:.4}">"#,
            summary.total_statements, summary.covered_statements, line_rate
        );
        let _ = writeln!(out, "  <packages>");
        let _ = writeln!(
            out,
            r#"    <package name="." line-rate="{:.4}">"#,
            line_rate
        );
    }
    let _ = writeln!(out, "      <classes>");
    for f in &summary.files {
        let rate = if f.executable_lines.is_empty() {
            1.0
        } else {
            f.hit_lines.len() as f64 / f.executable_lines.len() as f64
        };
        let cls_br = branch.map_or_else(String::new, |b| {
            let f_br_rate = match b.file_branches.get(&f.rel_path) {
                Some(fb) if fb.total_branches > 0 => {
                    fb.covered_branches as f64 / fb.total_branches as f64
                }
                _ => 1.0,
            };
            format!(r#" branch-rate="{f_br_rate:.4}""#)
        });
        let hit_set: FxHashSet<u32> = f.hit_lines.iter().copied().collect();
        let _ = writeln!(
            out,
            r#"        <class name="{}" filename="{}" line-rate="{:.4}"{cls_br}>"#,
            xml_escape(&f.rel_path),
            xml_escape(&f.rel_path),
            rate
        );
        let _ = writeln!(out, "          <lines>");
        for &ln in &f.executable_lines {
            let hits = u32::from(hit_set.contains(&ln));
            let _ = writeln!(out, r#"            <line number="{ln}" hits="{hits}"/>"#);
        }
        let _ = writeln!(out, "          </lines>");
        let _ = writeln!(out, "        </class>");
    }
    let _ = writeln!(out, "      </classes>");
    let _ = writeln!(out, "    </package>");
    let _ = writeln!(out, "  </packages>");
    let _ = writeln!(out, "</coverage>");
    out
}

pub fn render_cobertura_xml(summary: &CoverageSummary) -> String {
    render_cobertura_inner(summary, None)
}

pub fn render_cobertura_xml_with_branches(rep: &BranchCoverageSummary) -> String {
    render_cobertura_inner(&rep.summary, rep.branch_enabled.then_some(rep))
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

pub fn render_lcov(summary: &CoverageSummary) -> String {
    let mut out = String::new();
    for f in &summary.files {
        let hit_set: FxHashSet<u32> = f.hit_lines.iter().copied().collect();
        let _ = writeln!(out, "TN:");
        let _ = writeln!(out, "SF:{}", f.rel_path);
        for &ln in &f.executable_lines {
            let hits = u32::from(hit_set.contains(&ln));
            let _ = writeln!(out, "DA:{ln},{hits}");
        }
        let _ = writeln!(out, "LF:{}", f.executable_lines.len());
        let _ = writeln!(out, "LH:{}", f.hit_lines.len());
        let _ = writeln!(out, "end_of_record");
    }
    out
}

fn render_json_inner(
    summary: &CoverageSummary,
    branch: Option<&BranchCoverageSummary>,
) -> Result<String> {
    let mut files_map = BTreeMap::new();
    for f in &summary.files {
        if let Some(b) = branch {
            let (nb, cb, mb_list) = b
                .file_branches
                .get(&f.rel_path)
                .map(|x| {
                    (
                        x.total_branches,
                        x.covered_branches,
                        x.missing_branches.clone(),
                    )
                })
                .unwrap_or((0, 0, Vec::new()));
            let denom = f.executable_lines.len() + nb;
            let pct = if denom == 0 {
                100.0
            } else {
                ((f.hit_lines.len() + cb) as f64 / denom as f64) * 100.0
            };
            files_map.insert(
                f.rel_path.clone(),
                serde_json::json!({
                    "executed_lines": f.hit_lines,
                    "missing_lines": f.missing_lines,
                    "missing_branches": mb_list,
                    "summary": {
                        "num_statements": f.executable_lines.len(),
                        "covered_lines": f.hit_lines.len(),
                        "missing_lines": f.missing_lines.len(),
                        "num_branches": nb,
                        "covered_branches": cb,
                        "missing_branches": nb.saturating_sub(cb),
                        "percent_covered": (pct * 100.0).round() / 100.0,
                    }
                }),
            );
        } else {
            files_map.insert(
                f.rel_path.clone(),
                serde_json::json!({
                    "executed_lines": f.hit_lines,
                    "missing_lines": f.missing_lines,
                    "summary": {
                        "num_statements": f.executable_lines.len(),
                        "covered_lines": f.hit_lines.len(),
                        "missing_lines": f.missing_lines.len(),
                        "percent_covered": (f.percent * 100.0).round() / 100.0,
                    }
                }),
            );
        }
    }
    let payload = if let Some(b) = branch {
        serde_json::json!({
            "meta": { "format": 1, "version": "0.3.0", "branch_coverage": true },
            "totals": {
                "num_statements": summary.total_statements,
                "covered_lines": summary.covered_statements,
                "missing_lines": summary.total_statements.saturating_sub(summary.covered_statements),
                "num_branches": b.total_branches,
                "covered_branches": b.covered_branches,
                "missing_branches": b.total_branches.saturating_sub(b.covered_branches),
                "percent_covered": (b.combined_percent * 100.0).round() / 100.0,
            },
            "files": files_map,
        })
    } else {
        serde_json::json!({
            "meta": { "format": 1, "version": "0.1.0" },
            "totals": {
                "num_statements": summary.total_statements,
                "covered_lines": summary.covered_statements,
                "missing_lines": summary.total_statements.saturating_sub(summary.covered_statements),
                "percent_covered": (summary.percent * 100.0).round() / 100.0,
            },
            "files": files_map,
        })
    };
    Ok(serde_json::to_string_pretty(&payload)?)
}

pub fn render_json_report(summary: &CoverageSummary) -> Result<String> {
    render_json_inner(summary, None)
}

pub fn render_json_report_with_branches(rep: &BranchCoverageSummary) -> Result<String> {
    render_json_inner(&rep.summary, rep.branch_enabled.then_some(rep))
}

fn emit_reports_inner(
    root: &Path,
    summary: &CoverageSummary,
    branch: Option<&BranchCoverageSummary>,
    specs: &[String],
    suppress_term: bool,
) -> Result<String> {
    let mut term_out = String::new();
    let effective_specs: Vec<String> = if specs.is_empty() {
        vec!["term".to_string()]
    } else {
        specs.to_vec()
    };
    for spec in effective_specs {
        let (kind, target) = match spec.split_once(':') {
            Some((k, p)) => (k.trim(), Some(p.trim())),
            None => (spec.trim(), None),
        };
        let resolve_dest = |default_name: &str| {
            let rel = target.unwrap_or(default_name);
            if Path::new(rel).is_absolute() {
                Path::new(rel).to_path_buf()
            } else {
                root.join(rel)
            }
        };
        match kind {
            "term" if !suppress_term => {
                term_out.push_str(&render_term_inner(summary, branch, false));
            }
            "term-missing" if !suppress_term => {
                term_out.push_str(&render_term_inner(summary, branch, true));
            }
            "xml" => {
                let dest = resolve_dest("coverage.xml");
                if let Some(p) = dest.parent() {
                    std::fs::create_dir_all(p)?;
                }
                std::fs::write(&dest, render_cobertura_inner(summary, branch))?;
            }
            "lcov" => {
                let dest = resolve_dest("coverage.lcov");
                if let Some(p) = dest.parent() {
                    std::fs::create_dir_all(p)?;
                }
                std::fs::write(&dest, render_lcov(summary))?;
            }
            "json" => {
                let dest = resolve_dest("coverage.json");
                if let Some(p) = dest.parent() {
                    std::fs::create_dir_all(p)?;
                }
                std::fs::write(&dest, render_json_inner(summary, branch)?)?;
            }
            _ => {}
        }
    }
    Ok(term_out)
}

/// Emit requested `--cov-report` outputs (writing files for `xml`, `lcov`, `json` and returning
/// any terminal report string to display).
pub fn emit_coverage_reports(
    root: &Path,
    summary: &CoverageSummary,
    specs: &[String],
    suppress_term: bool,
) -> Result<String> {
    emit_reports_inner(root, summary, None, specs, suppress_term)
}

pub fn emit_coverage_reports_with_branches(
    root: &Path,
    rep: &BranchCoverageSummary,
    specs: &[String],
    suppress_term: bool,
) -> Result<String> {
    emit_reports_inner(
        root,
        &rep.summary,
        rep.branch_enabled.then_some(rep),
        specs,
        suppress_term,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_line_ranges_collapses_contiguous_runs() {
        assert_eq!(format_line_ranges(&[]), "");
        assert_eq!(format_line_ranges(&[3]), "3");
        assert_eq!(format_line_ranges(&[1, 2, 3, 5, 7, 8]), "1-3, 5, 7-8");
    }

    #[test]
    fn coverage_report_renderers_produce_valid_outputs() {
        let summary = CoverageSummary {
            total_statements: 4,
            covered_statements: 3,
            percent: 75.0,
            files: vec![FileCoverage {
                rel_path: "pkg/mod.py".to_string(),
                executable_lines: vec![1, 2, 3, 4],
                hit_lines: vec![1, 2, 4],
                missing_lines: vec![3],
                percent: 75.0,
            }],
        };
        assert!(render_term_report(&summary, true).contains("75.0%"));
        assert!(render_term_report(&summary, true).contains("3"));
        assert!(render_cobertura_xml(&summary).contains(r#"line number="3" hits="0""#));
        assert!(render_lcov(&summary).contains("DA:3,0"));
        assert!(render_json_report(&summary).unwrap().contains("75.0"));
    }

    #[test]
    fn build_coverage_summary_scopes_to_cov_sources() {
        let dir = std::env::temp_dir().join(format!("ryjin_covsrc_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("pkg")).unwrap();
        std::fs::create_dir_all(dir.join("pkg").join("tests")).unwrap();
        std::fs::create_dir_all(dir.join("other")).unwrap();
        std::fs::write(dir.join("pkg").join("mod_a.py"), "x = 1\ny = 2\n").unwrap();
        std::fs::write(
            dir.join("pkg").join("tests").join("test_a.py"),
            "def test_ok():\n    assert True\n",
        )
        .unwrap();
        std::fs::write(dir.join("other").join("unrelated.py"), "z = 3\n").unwrap();

        let mut hits = FxHashMap::default();
        hits.insert("pkg/mod_a.py".to_string(), vec![1]);
        let summary = build_coverage_summary(&dir, &hits, &["pkg".to_string()]);
        assert_eq!(summary.files.len(), 1);
        assert_eq!(summary.files[0].rel_path, "pkg/mod_a.py");
        assert_eq!(summary.total_statements, 2);
        assert_eq!(summary.covered_statements, 1);
        assert!((summary.percent - 50.0).abs() < 1e-6);
        assert!(resolve_cov_source_paths(&dir, &[".".to_string()]).is_none());
        assert!(resolve_cov_source_paths(&dir, &["missing_pkg".to_string()]).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
