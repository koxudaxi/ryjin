//! Parallel Rust `rayon` coverage analyzer and reporter (`term`, `term-missing`, `xml`, `lcov`, `json`)
//! plus dynamic subprocess reachability persistence (`.ryjin_cache/dyn_reach_v1.json`).

use crate::affected::discover_all_project_python_files;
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
    let path = cov_lines_cache_path(root);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(bytes) = serde_json::to_vec(&sorted) {
        let _ = std::fs::write(path, bytes);
    }
}

/// Normalize a coverage `source` entry (filesystem path or import module name)
/// to a root-relative POSIX path when it refers to a path inside `root`.
pub fn normalize_cov_source(root: &Path, raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "." {
        return ".".to_string();
    }
    let mut cleaned = trimmed;
    while let Some(rest) = cleaned
        .strip_prefix("./")
        .or_else(|| cleaned.strip_prefix(".\\"))
    {
        cleaned = rest;
    }
    if cleaned.is_empty() {
        return ".".to_string();
    }
    let is_abs = Path::new(trimmed).is_absolute();
    let cand = if is_abs {
        PathBuf::from(trimmed)
    } else {
        root.join(cleaned)
    };
    if is_abs || cand.exists() {
        if let Ok(rel) = cand.strip_prefix(root) {
            let s = rel.to_string_lossy().replace('\\', "/");
            let s = s.trim_end_matches('/');
            return if s.is_empty() {
                ".".to_string()
            } else {
                s.to_string()
            };
        }
        if let (Ok(c_cand), Ok(c_root)) =
            (std::fs::canonicalize(&cand), std::fs::canonicalize(root))
            && let Ok(rel) = c_cand.strip_prefix(&c_root)
        {
            let s = rel.to_string_lossy().replace('\\', "/");
            let s = s.trim_end_matches('/');
            return if s.is_empty() {
                ".".to_string()
            } else {
                s.to_string()
            };
        }
        if let (Ok(a_cand), Ok(a_root)) = (std::path::absolute(&cand), std::path::absolute(root))
            && let Ok(rel) = a_cand.strip_prefix(&a_root)
        {
            let s = rel.to_string_lossy().replace('\\', "/");
            let s = s.trim_end_matches('/');
            return if s.is_empty() {
                ".".to_string()
            } else {
                s.to_string()
            };
        }
    }
    let norm = cleaned.trim_end_matches(['/', '\\']).replace('\\', "/");
    if norm.is_empty() {
        ".".to_string()
    } else {
        norm
    }
}

fn parse_cov_ini_bool(val: &str) -> bool {
    matches!(
        val.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn read_cov_toml_branch(doc: &toml::Value) -> bool {
    doc.get("tool")
        .and_then(|t| t.get("coverage"))
        .and_then(|c| c.get("run"))
        .and_then(|r| r.get("branch"))
        .and_then(toml::Value::as_bool)
        .unwrap_or(false)
}

fn detect_default_cov_branch(root: &Path) -> bool {
    for (name, allowed) in [
        (".coveragerc", &["run", "coverage:run"][..]),
        ("setup.cfg", &["coverage:run"][..]),
        ("tox.ini", &["coverage:run"][..]),
    ] {
        let p = root.join(name);
        let Ok(txt) = std::fs::read_to_string(&p) else {
            continue;
        };
        let mut section = String::new();
        for line in txt.lines() {
            let t = line.trim();
            if t.is_empty() || t.starts_with(['#', ';']) {
                continue;
            }
            if let Some(h) = t.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
                section = h.trim().to_ascii_lowercase();
                continue;
            }
            if allowed.contains(&section.as_str())
                && let Some(pos) = t.find(['=', ':'])
                && t[..pos].trim().eq_ignore_ascii_case("branch")
            {
                return parse_cov_ini_bool(&t[pos + 1..]);
            }
        }
    }
    let pp = root.join("pyproject.toml");
    if let Ok(txt) = std::fs::read_to_string(&pp)
        && let Ok(doc) = toml::from_str::<toml::Value>(&txt)
    {
        return read_cov_toml_branch(&doc);
    }
    false
}

/// Apply coverage configuration defaults and normalize `cov_sources`.
/// Returns `Ok(true)` when branch coverage is enabled by configuration.
pub fn apply_cov_config_defaults(
    root: &Path,
    cov_config: Option<&Path>,
    cov_sources: &mut Vec<String>,
    cov_fail_under: &mut Option<f64>,
) -> anyhow::Result<bool> {
    for s in cov_sources.iter_mut() {
        *s = normalize_cov_source(root, s);
    }
    let Some(cfg_path) = cov_config else {
        return Ok(detect_default_cov_branch(root));
    };
    let raw = cfg_path.to_string_lossy();
    if raw == "/dev/null" || raw.eq_ignore_ascii_case("NUL") {
        return Ok(false);
    }
    let full = if cfg_path.is_absolute() {
        cfg_path.to_path_buf()
    } else {
        root.join(cfg_path)
    };
    let txt = std::fs::read_to_string(&full)
        .map_err(|e| anyhow::anyhow!("failed to read --cov-config `{}`: {e}", full.display()))?;
    if full.extension().and_then(|e| e.to_str()) == Some("toml") {
        let doc = toml::from_str::<toml::Value>(&txt).map_err(|e| {
            anyhow::anyhow!("invalid TOML in --cov-config `{}`: {e}", full.display())
        })?;
        let cov_tbl = doc.get("tool").and_then(|t| t.get("coverage"));
        let branch_enabled = read_cov_toml_branch(&doc);
        if cov_sources.is_empty()
            && let Some(src) = cov_tbl
                .and_then(|c| c.get("run"))
                .and_then(|r| r.get("source"))
        {
            if let Some(arr) = src.as_array() {
                cov_sources.extend(
                    arr.iter()
                        .filter_map(|v| v.as_str())
                        .filter(|s| !s.trim().is_empty())
                        .map(|s| normalize_cov_source(root, s)),
                );
            } else if let Some(s) = src.as_str() {
                cov_sources.extend(
                    s.split([',', '\n'])
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|s| normalize_cov_source(root, s)),
                );
            }
        }
        if cov_fail_under.is_none()
            && let Some(val) = cov_tbl
                .and_then(|c| c.get("report"))
                .and_then(|r| r.get("fail_under"))
        {
            let parsed = val
                .as_float()
                .or_else(|| val.as_integer().map(|i| i as f64))
                .or_else(|| val.as_str().and_then(|s| s.trim().parse::<f64>().ok()));
            match parsed {
                Some(pct) => *cov_fail_under = Some(pct),
                None => anyhow::bail!(
                    "invalid tool.coverage.report.fail_under value in --cov-config `{}`",
                    full.display()
                ),
            }
        }
        return Ok(branch_enabled);
    }
    let mut branch_enabled = false;
    let mut section = String::new();
    let mut in_section = false;
    let mut lines = txt.lines().peekable();
    while let Some(line) = lines.next() {
        let t = line.trim();
        if t.is_empty() || t.starts_with(['#', ';']) {
            continue;
        }
        if line.starts_with([' ', '\t']) {
            anyhow::bail!(
                "invalid INI indentation in --cov-config `{}`: `{t}`",
                full.display()
            );
        }
        if let Some(h) = t.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            section = h.trim().to_ascii_lowercase();
            in_section = true;
            continue;
        }
        if !in_section {
            anyhow::bail!(
                "invalid INI syntax in --cov-config `{}`: missing section header before `{t}`",
                full.display()
            );
        }
        let eq_pos = t.find('=');
        let col_pos = t.find(':');
        let sep_pos = match (eq_pos, col_pos) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let Some(pos) = sep_pos else {
            anyhow::bail!(
                "invalid INI syntax in --cov-config `{}`: expected key/value at `{t}`",
                full.display()
            );
        };
        let key = t[..pos].trim().to_ascii_lowercase();
        let mut val = t[pos + 1..].trim().to_string();
        while let Some(next_line) = lines.peek() {
            let nt = next_line.trim();
            if nt.is_empty() || nt.starts_with(['#', ';']) {
                lines.next();
                continue;
            }
            if next_line.starts_with([' ', '\t']) {
                lines.next();
                if !val.is_empty() {
                    val.push('\n');
                }
                val.push_str(nt);
            } else {
                break;
            }
        }
        if (section == "run" || section == "coverage:run") && key == "branch" {
            branch_enabled = parse_cov_ini_bool(&val);
        } else if (section == "run" || section == "coverage:run")
            && key == "source"
            && cov_sources.is_empty()
        {
            cov_sources.extend(
                val.split([',', ' ', '\t', '\n'])
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| normalize_cov_source(root, s)),
            );
        } else if (section == "report" || section == "coverage:report")
            && key == "fail_under"
            && cov_fail_under.is_none()
        {
            let pct = val.parse::<f64>().map_err(|e| {
                anyhow::anyhow!(
                    "invalid fail_under `{val}` in --cov-config `{}`: {e}",
                    full.display()
                )
            })?;
            *cov_fail_under = Some(pct);
        }
    }
    Ok(branch_enabled)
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
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(bytes) = serde_json::to_vec_pretty(&cache) {
        let _ = std::fs::write(path, bytes);
    }
}

fn is_pragma_no_cover_line(line_text: &str) -> bool {
    let lower = line_text.to_ascii_lowercase();
    lower.contains("pragma: no cover") || lower.contains("pragma: nocover")
}

fn collect_executable_statements(
    stmts: &[Stmt],
    line_idx: &LineIndex,
    source: &str,
    skip_docstring: bool,
    covered_hit_lines: &FxHashSet<u32>,
    out_stmts: &mut Vec<u32>,
    out_hits: &mut FxHashSet<u32>,
) {
    for (idx, stmt) in stmts.iter().enumerate() {
        if idx == 0
            && skip_docstring
            && let Stmt::Expr(e) = stmt
            && matches!(&*e.value, Expr::StringLiteral(_))
        {
            continue;
        }
        let start_line = line_idx.line(stmt.range().start().to_u32());
        let end_line = line_idx.line(stmt.range().end().to_u32());
        let start_text = line_idx.line_text(source, start_line).unwrap_or("");
        if is_pragma_no_cover_line(start_text) {
            continue;
        }

        // Skip pure `if TYPE_CHECKING:` blocks.
        if let Stmt::If(if_stmt) = stmt {
            let is_tc = matches!(&*if_stmt.test, Expr::Name(n) if n.id.as_str() == "TYPE_CHECKING")
                || matches!(&*if_stmt.test, Expr::Attribute(a) if a.attr.as_str() == "TYPE_CHECKING");
            if is_tc {
                for clause in &if_stmt.elif_else_clauses {
                    collect_executable_statements(
                        &clause.body,
                        line_idx,
                        source,
                        false,
                        covered_hit_lines,
                        out_stmts,
                        out_hits,
                    );
                }
                continue;
            }
        }

        match stmt {
            Stmt::FunctionDef(f) => {
                out_stmts.push(start_line);
                if covered_hit_lines.contains(&start_line) {
                    out_hits.insert(start_line);
                }
                collect_executable_statements(
                    &f.body,
                    line_idx,
                    source,
                    true,
                    covered_hit_lines,
                    out_stmts,
                    out_hits,
                );
            }
            Stmt::ClassDef(c) => {
                out_stmts.push(start_line);
                if covered_hit_lines.contains(&start_line) {
                    out_hits.insert(start_line);
                }
                collect_executable_statements(
                    &c.body,
                    line_idx,
                    source,
                    true,
                    covered_hit_lines,
                    out_stmts,
                    out_hits,
                );
            }
            Stmt::If(i) => {
                out_stmts.push(start_line);
                if covered_hit_lines.contains(&start_line) {
                    out_hits.insert(start_line);
                }
                collect_executable_statements(
                    &i.body,
                    line_idx,
                    source,
                    false,
                    covered_hit_lines,
                    out_stmts,
                    out_hits,
                );
                for clause in &i.elif_else_clauses {
                    collect_executable_statements(
                        &clause.body,
                        line_idx,
                        source,
                        false,
                        covered_hit_lines,
                        out_stmts,
                        out_hits,
                    );
                }
            }
            Stmt::For(f) => {
                out_stmts.push(start_line);
                if covered_hit_lines.contains(&start_line) {
                    out_hits.insert(start_line);
                }
                collect_executable_statements(
                    &f.body,
                    line_idx,
                    source,
                    false,
                    covered_hit_lines,
                    out_stmts,
                    out_hits,
                );
                collect_executable_statements(
                    &f.orelse,
                    line_idx,
                    source,
                    false,
                    covered_hit_lines,
                    out_stmts,
                    out_hits,
                );
            }
            Stmt::While(w) => {
                out_stmts.push(start_line);
                if covered_hit_lines.contains(&start_line) {
                    out_hits.insert(start_line);
                }
                collect_executable_statements(
                    &w.body,
                    line_idx,
                    source,
                    false,
                    covered_hit_lines,
                    out_stmts,
                    out_hits,
                );
                collect_executable_statements(
                    &w.orelse,
                    line_idx,
                    source,
                    false,
                    covered_hit_lines,
                    out_stmts,
                    out_hits,
                );
            }
            Stmt::With(w) => {
                out_stmts.push(start_line);
                if covered_hit_lines.contains(&start_line) {
                    out_hits.insert(start_line);
                }
                collect_executable_statements(
                    &w.body,
                    line_idx,
                    source,
                    false,
                    covered_hit_lines,
                    out_stmts,
                    out_hits,
                );
            }
            Stmt::Try(t) => {
                out_stmts.push(start_line);
                if covered_hit_lines.contains(&start_line) {
                    out_hits.insert(start_line);
                }
                collect_executable_statements(
                    &t.body,
                    line_idx,
                    source,
                    false,
                    covered_hit_lines,
                    out_stmts,
                    out_hits,
                );
                for h in &t.handlers {
                    let ExceptHandler::ExceptHandler(eh) = h;
                    collect_executable_statements(
                        &eh.body,
                        line_idx,
                        source,
                        false,
                        covered_hit_lines,
                        out_stmts,
                        out_hits,
                    );
                }
                collect_executable_statements(
                    &t.orelse,
                    line_idx,
                    source,
                    false,
                    covered_hit_lines,
                    out_stmts,
                    out_hits,
                );
                collect_executable_statements(
                    &t.finalbody,
                    line_idx,
                    source,
                    false,
                    covered_hit_lines,
                    out_stmts,
                    out_hits,
                );
            }
            Stmt::Match(m) => {
                out_stmts.push(start_line);
                if covered_hit_lines.contains(&start_line) {
                    out_hits.insert(start_line);
                }
                for case in &m.cases {
                    collect_executable_statements(
                        &case.body,
                        line_idx,
                        source,
                        false,
                        covered_hit_lines,
                        out_stmts,
                        out_hits,
                    );
                }
            }
            Stmt::Pass(_) => {
                out_stmts.push(start_line);
                if covered_hit_lines.contains(&start_line) {
                    out_hits.insert(start_line);
                }
            }
            _ => {
                out_stmts.push(start_line);
                if (start_line..=end_line).any(|ln| covered_hit_lines.contains(&ln)) {
                    out_hits.insert(start_line);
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
    let all_py = resolve_cov_source_paths(root, cov_sources)
        .unwrap_or_else(|| discover_all_project_python_files(root));
    let mut files: Vec<FileCoverage> = all_py
        .par_iter()
        .filter_map(|path| {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(path)
                .to_string_lossy()
                .replace('\\', "/");
            if !is_source_file_in_scope(&rel, cov_sources, collected_test_files) {
                return None;
            }
            let src = read_source(path).ok()?;
            let parsed = parse_module(&src).ok()?;
            let line_idx = LineIndex::from_source(&src);
            let hit_set: FxHashSet<u32> = raw_file_lines
                .get(&rel)
                .map(|v| v.iter().copied().collect())
                .unwrap_or_default();

            let mut exec_stmts = Vec::new();
            let mut hit_stmts = FxHashSet::default();
            collect_executable_statements(
                parsed.suite(),
                &line_idx,
                &src,
                true,
                &hit_set,
                &mut exec_stmts,
                &mut hit_stmts,
            );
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

            Some(FileCoverage {
                rel_path: rel,
                executable_lines: exec_stmts,
                hit_lines,
                missing_lines,
                percent,
            })
        })
        .collect();

    files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    let total_statements: usize = files.iter().map(|f| f.executable_lines.len()).sum();
    let covered_statements: usize = files.iter().map(|f| f.hit_lines.len()).sum();
    let percent = if total_statements == 0 {
        100.0
    } else {
        (covered_statements as f64 / total_statements as f64) * 100.0
    };

    CoverageSummary {
        total_statements,
        covered_statements,
        percent,
        files,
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

pub fn render_term_report(summary: &CoverageSummary, include_missing: bool) -> String {
    let mut out = String::new();
    let name_w = summary
        .files
        .iter()
        .map(|f| f.rel_path.len())
        .max()
        .unwrap_or(8)
        .max(8);
    if include_missing {
        let _ = writeln!(
            out,
            "{:<width$}  Stmts   Miss  Cover   Missing",
            "Name",
            width = name_w
        );
    } else {
        let _ = writeln!(
            out,
            "{:<width$}  Stmts   Miss  Cover",
            "Name",
            width = name_w
        );
    }
    for f in &summary.files {
        let stmts = f.executable_lines.len();
        let miss = f.missing_lines.len();
        if include_missing {
            let _ = writeln!(
                out,
                "{:<width$}  {:>5}  {:>5}  {:>5.1}%  {}",
                f.rel_path,
                stmts,
                miss,
                f.percent,
                format_line_ranges(&f.missing_lines),
                width = name_w
            );
        } else {
            let _ = writeln!(
                out,
                "{:<width$}  {:>5}  {:>5}  {:>5.1}%",
                f.rel_path,
                stmts,
                miss,
                f.percent,
                width = name_w
            );
        }
    }
    let total_miss = summary
        .total_statements
        .saturating_sub(summary.covered_statements);
    let _ = writeln!(
        out,
        "{:<width$}  {:>5}  {:>5}  {:>5.1}%",
        "TOTAL",
        summary.total_statements,
        total_miss,
        summary.percent,
        width = name_w
    );
    out
}

pub fn render_cobertura_xml(summary: &CoverageSummary) -> String {
    let line_rate = if summary.total_statements == 0 {
        1.0
    } else {
        summary.covered_statements as f64 / summary.total_statements as f64
    };
    let mut out = String::new();
    let _ = writeln!(out, r#"<?xml version="1.0" ?>"#);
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
    let _ = writeln!(out, "      <classes>");
    for f in &summary.files {
        let rate = if f.executable_lines.is_empty() {
            1.0
        } else {
            f.hit_lines.len() as f64 / f.executable_lines.len() as f64
        };
        let hit_set: FxHashSet<u32> = f.hit_lines.iter().copied().collect();
        let _ = writeln!(
            out,
            r#"        <class name="{}" filename="{}" line-rate="{:.4}">"#,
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

pub fn render_json_report(summary: &CoverageSummary) -> Result<String> {
    let mut files_map = BTreeMap::new();
    for f in &summary.files {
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
    Ok(serde_json::to_string_pretty(&serde_json::json!({
        "meta": { "format": 1, "version": "0.1.0" },
        "totals": {
            "num_statements": summary.total_statements,
            "covered_lines": summary.covered_statements,
            "missing_lines": summary.total_statements.saturating_sub(summary.covered_statements),
            "percent_covered": (summary.percent * 100.0).round() / 100.0,
        },
        "files": files_map,
    }))?)
}

/// Emit requested `--cov-report` outputs (writing files for `xml`, `lcov`, `json` and returning
/// any terminal report string to display).
pub fn emit_coverage_reports(
    root: &Path,
    summary: &CoverageSummary,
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
        match kind {
            "term" => {
                if !suppress_term {
                    term_out.push_str(&render_term_report(summary, false));
                }
            }
            "term-missing" => {
                if !suppress_term {
                    term_out.push_str(&render_term_report(summary, true));
                }
            }
            "xml" => {
                let rel = target.unwrap_or("coverage.xml");
                let dest = if Path::new(rel).is_absolute() {
                    Path::new(rel).to_path_buf()
                } else {
                    root.join(rel)
                };
                if let Some(p) = dest.parent() {
                    std::fs::create_dir_all(p)?;
                }
                std::fs::write(&dest, render_cobertura_xml(summary))?;
            }
            "lcov" => {
                let rel = target.unwrap_or("coverage.lcov");
                let dest = if Path::new(rel).is_absolute() {
                    Path::new(rel).to_path_buf()
                } else {
                    root.join(rel)
                };
                if let Some(p) = dest.parent() {
                    std::fs::create_dir_all(p)?;
                }
                std::fs::write(&dest, render_lcov(summary))?;
            }
            "json" => {
                let rel = target.unwrap_or("coverage.json");
                let dest = if Path::new(rel).is_absolute() {
                    Path::new(rel).to_path_buf()
                } else {
                    root.join(rel)
                };
                if let Some(p) = dest.parent() {
                    std::fs::create_dir_all(p)?;
                }
                std::fs::write(&dest, render_json_report(summary)?)?;
            }
            _ => {}
        }
    }
    Ok(term_out)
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
