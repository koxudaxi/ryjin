//! `[tool.uv.workspace]` monorepo discovery and isolated per-member execution with
//! unified coverage, durations, CI report, and `--llm` aggregation.

use crate::affected;
use crate::cli::RunConfig;
use crate::daemon;
use crate::lastfailed;
use crate::pure_opt::{self, EarlyCutoffOutcome};
use crate::pytest_config;
use crate::runner::{self, SuiteRunInput, SuiteRunOutcome};
use crate::uv_workspace_rebase::{
    collect_excluded_dirs, expand_reverse_dependents_impl, member_excluded_by_ignore_globs,
    normalize_target_against_root, parse_member_metadata, prefix_rel_path,
    rebase_deselect_for_member, rebase_ignores_for_member, rebase_probes_for_member,
};
use anyhow::Result;
use globset::{Glob, GlobSet, GlobSetBuilder};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

const WORKSPACE_SKIP_DIRS: &[&str] = &[
    ".git",
    ".venv",
    "venv",
    "node_modules",
    "target",
    "dist",
    "build",
    "__pycache__",
    ".ryjin_cache",
    ".pytest_cache",
];

#[derive(Debug, Clone)]
pub struct WorkspaceMember {
    pub name: Option<String>,
    pub rel_path: String,
    pub root: PathBuf,
    pub deps: Vec<String>,
    pub extra_ignores: Vec<String>,
}

pub struct WorkspaceExecParams<'a> {
    pub root: &'a Path,
    pub cfg: &'a RunConfig,
    pub raw_args: &'a [String],
    pub effective_backend: &'a str,
    pub effective_inline_snapshot: Option<&'a str>,
    pub eff_maxfail: Option<usize>,
    pub eff_lf: bool,
    pub eff_ff: bool,
    pub eff_lfnf: &'a str,
    pub emit_test_cases: bool,
    pub changed_files: &'a [PathBuf],
    pub affected_active: bool,
    pub force_full_suite: bool,
    pub allow_green_hash_record: bool,
    pub t_wall: Instant,
}

#[derive(Debug, Clone)]
pub struct WorkspacePlanItem {
    pub member: WorkspaceMember,
    pub targets: Vec<String>,
    pub targets_are_explicit: bool,
    pub explicit_member_dir: bool,
    pub pending_green: Vec<(String, String)>,
    pub scope_key: String,
    pub graph_ms: f64,
    pub can_record_member_green: bool,
}

pub type PendingGreenEntry = (PathBuf, String, Vec<(String, String)>);

pub enum WorkspaceOutcome {
    EarlyExit {
        early_cutoff: bool,
        checked_files: usize,
        affected_files: usize,
        wall_ms: f64,
        message: String,
    },
    Executed {
        resp: Value,
        graph_ms: f64,
        pending_green: Vec<PendingGreenEntry>,
    },
}

pub fn normalize_pkg_name(raw: &str) -> String {
    heki_env::normalize_distribution(raw)
}

fn compile_exclude_glob_set(patterns: &[String]) -> Result<GlobSet> {
    let mut b = GlobSetBuilder::new();
    for p in patterns {
        let norm = p.trim().trim_end_matches('/').replace('\\', "/");
        if norm.is_empty() {
            continue;
        }
        b.add(Glob::new(&norm)?);
    }
    Ok(b.build()?)
}

pub fn discover_uv_workspace(root: &Path) -> Result<Option<Vec<WorkspaceMember>>> {
    discover_uv_workspace_for_run(root, &[], &[], None)
}

struct DiscoveredWorkspace {
    members: Vec<WorkspaceMember>,
    exc_set: GlobSet,
    py_file_pats: Vec<String>,
}

pub fn discover_uv_workspace_for_run(
    root: &Path,
    explicit_paths: &[String],
    override_ini: &[String],
    python: Option<&Path>,
) -> Result<Option<Vec<WorkspaceMember>>> {
    Ok(
        discover_uv_workspace_internal(root, explicit_paths, None, override_ini, python)?
            .map(|dw| dw.members),
    )
}

fn effective_member_config(
    ws_root: &Path,
    member_root: &Path,
    resolved_ws_cfg: Option<&Path>,
    allow_pytest9: bool,
) -> Option<PathBuf> {
    if let Some(p) = resolved_ws_cfg {
        return Some(p.to_path_buf());
    }
    if member_root == ws_root {
        return None;
    }
    if lastfailed::read_active_cfg_path_and_table_mode(member_root, allow_pytest9)
        .0
        .is_some()
    {
        return None;
    }
    lastfailed::read_active_cfg_path_and_table_mode(ws_root, allow_pytest9).0
}

fn discover_uv_workspace_internal(
    root: &Path,
    explicit_paths: &[String],
    config_file: Option<&Path>,
    override_ini: &[String],
    python: Option<&Path>,
) -> Result<Option<DiscoveredWorkspace>> {
    let Ok(Some(ws)) = heki_env::uv_workspace::discover(root) else {
        return Ok(None);
    };
    let abs_root = std::path::absolute(root).unwrap_or_else(|_| root.to_path_buf());
    let ws_abs = std::path::absolute(&ws.root).unwrap_or_else(|_| ws.root.clone());
    if ws_abs != abs_root {
        let same = std::fs::canonicalize(&ws_abs)
            .ok()
            .zip(std::fs::canonicalize(&abs_root).ok())
            .is_some_and(|(a, b)| a == b);
        if !same {
            return Ok(None);
        }
    }

    let exclude_pats: Vec<String> = std::fs::read_to_string(root.join("pyproject.toml"))
        .ok()
        .and_then(|txt| toml::from_str::<toml::Value>(&txt).ok())
        .and_then(|doc| {
            doc.get("tool")
                .and_then(|t| t.get("uv"))
                .and_then(|u| u.get("workspace"))
                .and_then(|w| w.get("exclude"))
                .and_then(toml::Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(String::from))
                        .collect()
                })
        })
        .unwrap_or_default();
    let exc_set = compile_exclude_glob_set(&exclude_pats)?;

    let mut members = Vec::new();
    for m in ws.members {
        let m_abs = std::path::absolute(&m.root).unwrap_or_else(|_| m.root.clone());
        let rel = m_abs
            .strip_prefix(&ws_abs)
            .ok()
            .or_else(|| m.root.strip_prefix(root).ok());
        let Some(rel) = rel else {
            continue;
        };
        let rel_posix = rel.to_string_lossy().replace('\\', "/");
        if rel_posix.is_empty() || rel_posix == "." {
            continue;
        }
        let member_dir = root.join(&rel_posix);
        let (name, deps) = parse_member_metadata(&member_dir);
        members.push(WorkspaceMember {
            name: name.or(Some(m.name)),
            rel_path: rel_posix,
            root: member_dir,
            deps,
            extra_ignores: Vec::new(),
        });
    }
    if members.is_empty() {
        return Ok(None);
    }
    members.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    let descendant_rels: Vec<String> = members.iter().map(|m| m.rel_path.clone()).collect();
    let ws_settings =
        pytest_config::resolve_active_settings(root, config_file, override_ini, python, &[]);
    let py_file_pats = ws_settings.python_files;
    let doctest_modules = ws_settings.doctest_modules;
    let explicit_root_target = explicit_paths.iter().any(|raw| {
        let path_part = raw.split_once("::").map_or(raw.as_str(), |(a, _)| a);
        let norm = normalize_target_against_root(root, path_part);
        if norm.is_empty() || norm == "." || Path::new(&norm).is_absolute() {
            return false;
        }
        let in_desc = descendant_rels.iter().any(|m| {
            norm == *m || norm.starts_with(&format!("{m}/")) || m.starts_with(&format!("{norm}/"))
        });
        !in_desc && !exc_set.is_match(&norm) && root.join(&norm).exists()
    });
    if explicit_root_target
        || root_has_own_tests(
            root,
            root,
            64,
            &descendant_rels,
            &exc_set,
            &py_file_pats,
            doctest_modules,
        )
    {
        let (name, deps) = parse_member_metadata(root);
        let mut root_ignores = descendant_rels;
        if !exclude_pats.is_empty() {
            let mut matched_excluded = Vec::new();
            collect_excluded_dirs(root, root, 64, &exc_set, &mut matched_excluded);
            matched_excluded.sort();
            matched_excluded.dedup();
            for ex in matched_excluded {
                if !root_ignores.contains(&ex) {
                    root_ignores.push(ex);
                }
            }
        }
        members.insert(
            0,
            WorkspaceMember {
                name,
                rel_path: ".".to_string(),
                root: root.to_path_buf(),
                deps,
                extra_ignores: root_ignores,
            },
        );
    }
    Ok(Some(DiscoveredWorkspace {
        members,
        exc_set,
        py_file_pats,
    }))
}

fn root_has_own_tests(
    ws_root: &Path,
    dir: &Path,
    max_depth: usize,
    descendant_rels: &[String],
    exc_set: &GlobSet,
    py_file_pats: &[String],
    doctest_modules: bool,
) -> bool {
    if max_depth == 0 {
        return false;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return false;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let ft = entry.file_type();
        if ft.as_ref().is_ok_and(|t| t.is_dir()) {
            if WORKSPACE_SKIP_DIRS.contains(&name.as_str()) {
                continue;
            }
            let Ok(rel) = path.strip_prefix(ws_root) else {
                continue;
            };
            let rel_posix = rel.to_string_lossy().replace('\\', "/");
            if exc_set.is_match(&rel_posix)
                || descendant_rels
                    .iter()
                    .any(|m| rel_posix == *m || rel_posix.starts_with(&format!("{m}/")))
            {
                continue;
            }
            if root_has_own_tests(
                ws_root,
                &path,
                max_depth - 1,
                descendant_rels,
                exc_set,
                py_file_pats,
                doctest_modules,
            ) {
                return true;
            }
        } else if path.is_file() && name.ends_with(".py") {
            let rel_posix = path
                .strip_prefix(ws_root)
                .ok()
                .map(|r| r.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|| name.clone());
            if lastfailed::matches_pytest_python_files_path(&path, &rel_posix, &name, py_file_pats)
                || (doctest_modules
                    && !matches!(name.as_str(), "conftest.py" | "setup.py" | "__main__.py"))
            {
                return true;
            }
        }
    }
    false
}

pub fn route_paths_to_members(
    ws_root: &Path,
    members: &[WorkspaceMember],
    paths: &[String],
) -> Vec<(usize, Vec<String>)> {
    let py_pats = lastfailed::read_active_python_files(ws_root)
        .unwrap_or_else(|| vec!["test_*.py".into(), "*_test.py".into()]);
    route_paths_to_members_with_opts(ws_root, members, paths, &GlobSet::empty(), &py_pats)
}

pub fn route_paths_to_members_with_opts(
    ws_root: &Path,
    members: &[WorkspaceMember],
    paths: &[String],
    exc_set: &GlobSet,
    py_pats: &[String],
) -> Vec<(usize, Vec<String>)> {
    route_paths_to_members_detailed(ws_root, members, paths, exc_set, py_pats)
        .into_iter()
        .map(|(i, targets, _)| (i, targets))
        .collect()
}

pub(crate) fn route_paths_to_members_detailed(
    ws_root: &Path,
    members: &[WorkspaceMember],
    paths: &[String],
    exc_set: &GlobSet,
    py_pats: &[String],
) -> Vec<(usize, Vec<String>, bool)> {
    if paths.is_empty() {
        return (0..members.len()).map(|i| (i, Vec::new(), false)).collect();
    }
    let root_idx = members.iter().position(|m| m.rel_path == ".");
    let mut routed: BTreeMap<usize, Option<Vec<String>>> = BTreeMap::new();
    let mut explicit_dirs: BTreeSet<usize> = BTreeSet::new();
    let add_target = |map: &mut BTreeMap<usize, Option<Vec<String>>>,
                      idx: usize,
                      target: String| match map.get_mut(&idx) {
        Some(None) => {}
        Some(Some(v)) => v.push(target),
        None => {
            map.insert(idx, Some(vec![target]));
        }
    };
    for raw in paths {
        let (path_part, node_suffix) = match raw.split_once("::") {
            Some((a, b)) => (a, Some(b)),
            None => (raw.as_str(), None),
        };
        let norm = normalize_target_against_root(ws_root, path_part);
        if norm.is_empty() || norm == "." {
            for idx in 0..members.len() {
                routed.insert(idx, None);
            }
            continue;
        }
        let mut matched_inside_descendant = false;
        let mut matched_ancestor_dir = false;
        for (idx, m) in members.iter().enumerate() {
            if m.rel_path == "." {
                continue;
            }
            if norm == m.rel_path {
                routed.insert(idx, None);
                explicit_dirs.insert(idx);
                matched_inside_descendant = true;
            } else if let Some(rest) = norm.strip_prefix(&format!("{}/", m.rel_path)) {
                let target = match node_suffix {
                    Some(suf) => format!("{rest}::{suf}"),
                    None => rest.to_string(),
                };
                add_target(&mut routed, idx, target);
                matched_inside_descendant = true;
            } else if m.rel_path.starts_with(&format!("{norm}/")) {
                routed.insert(idx, None);
                matched_ancestor_dir = true;
            }
        }
        if !matched_inside_descendant
            && !Path::new(&norm).is_absolute()
            && let Some(ridx) = root_idx
        {
            let include_root = !matched_ancestor_dir || {
                let dir_abs = ws_root.join(&norm);
                let desc_rels: Vec<String> = members
                    .iter()
                    .filter(|m| m.rel_path != ".")
                    .map(|m| m.rel_path.clone())
                    .collect();
                dir_abs.is_dir()
                    && root_has_own_tests(
                        ws_root, &dir_abs, 64, &desc_rels, exc_set, py_pats, false,
                    )
            };
            if include_root {
                let target = match node_suffix {
                    Some(suf) => format!("{norm}::{suf}"),
                    None => norm,
                };
                add_target(&mut routed, ridx, target);
            }
        }
    }
    routed
        .into_iter()
        .map(|(idx, targets)| {
            (
                idx,
                targets.unwrap_or_default(),
                explicit_dirs.contains(&idx),
            )
        })
        .collect()
}

pub fn expand_reverse_dependents(
    members: &[WorkspaceMember],
    seed_indices: &BTreeSet<usize>,
) -> BTreeSet<usize> {
    expand_reverse_dependents_impl(members, seed_indices)
}

fn merge_member_response(member_rel: &str, part: &Value, agg: &mut Value) {
    let add_u64 = |a: &mut Value, k: &str, v: u64| {
        a[k] = json!(a[k].as_u64().unwrap_or(0) + v);
    };
    let (p_add, f_add, s_add) = (
        part["passed"].as_u64().unwrap_or(0),
        part["failed"].as_u64().unwrap_or(0),
        part["skipped"].as_u64().unwrap_or(0),
    );
    let part_exec = part["executed"].as_u64().unwrap_or(p_add + f_add + s_add);
    let part_sel = part["selected"].as_u64().unwrap_or(part_exec);
    let part_col = part["collected"].as_u64().unwrap_or(part_sel);
    add_u64(agg, "passed", p_add);
    add_u64(agg, "failed", f_add);
    add_u64(agg, "skipped", s_add);
    add_u64(agg, "executed", part_exec);
    add_u64(agg, "selected", part_sel);
    add_u64(agg, "collected", part_col);
    add_u64(agg, "reruns", part["reruns"].as_u64().unwrap_or(0));
    add_u64(agg, "flaky", part["flaky"].as_u64().unwrap_or(0));
    add_u64(
        agg,
        "hidden_durations",
        part["hidden_durations"].as_u64().unwrap_or(0),
    );
    let workers_used = agg["workers_used"]
        .as_u64()
        .unwrap_or(1)
        .max(part["workers_used"].as_u64().unwrap_or(1));
    let plan_hit = agg["plan_cache_hit"].as_bool().unwrap_or(true)
        && part["plan_cache_hit"].as_bool().unwrap_or(false);
    let timed_out =
        agg["timed_out"].as_bool().unwrap_or(false) || part["timed_out"].as_bool().unwrap_or(false);
    let maxfail_reached = agg["maxfail_reached"].as_bool().unwrap_or(false)
        || part["maxfail_reached"].as_bool().unwrap_or(false);
    let col_err = agg["collection_error"].as_bool().unwrap_or(false)
        || part["collection_error"].as_bool().unwrap_or(false);

    agg["workers_used"] = json!(workers_used);
    agg["plan_cache_hit"] = json!(plan_hit);
    agg["timed_out"] = json!(timed_out);
    agg["maxfail_reached"] = json!(maxfail_reached);
    if col_err {
        agg["collection_error"] = json!(true);
    }
    if part["runtestloop_handled"].as_bool().unwrap_or(false) {
        agg["runtestloop_handled"] = json!(true);
    }

    for key in ["report_header_lines", "terminal_summary_lines"] {
        if let Some(arr) = part[key].as_array()
            && let Some(out) = agg[key].as_array_mut()
        {
            out.extend(arr.iter().cloned());
        }
    }
    if let Some(arr) = part["failures"].as_array() {
        let out = agg["failures"].as_array_mut().unwrap();
        for f in arr {
            let mut nf = f.clone();
            if let Some(nid) = nf["node_id"].as_str() {
                nf["node_id"] = json!(prefix_rel_path(member_rel, nid));
            }
            out.push(nf);
        }
    }
    if let Some(arr) = part["test_cases"].as_array() {
        let out = agg["test_cases"].as_array_mut().unwrap();
        for tc in arr {
            let mut ntc = tc.clone();
            if let Some(nid) = ntc["node_id"].as_str() {
                ntc["node_id"] = json!(prefix_rel_path(member_rel, nid));
            }
            if let Some(file) = ntc["file"].as_str() {
                ntc["file"] = json!(prefix_rel_path(member_rel, file));
            }
            out.push(ntc);
        }
    }
    if let Some(arr) = part["probes"].as_array() {
        let out = agg["probes"].as_array_mut().unwrap();
        for p in arr {
            let mut np = p.clone();
            if let Some(at) = np["at"].as_str() {
                np["at"] = json!(prefix_rel_path(member_rel, at));
            }
            out.push(np);
        }
    }
    if let Some(arr) = part["snapshot_updates"].as_array() {
        let out = agg["snapshot_updates"].as_array_mut().unwrap();
        for s in arr {
            let mut ns = s.clone();
            if let Some(f) = ns["file"].as_str() {
                ns["file"] = json!(prefix_rel_path(member_rel, f));
            }
            out.push(ns);
        }
    }
    if let Some(arr) = part["phase_durations"].as_array() {
        let out = agg["phase_durations"].as_array_mut().unwrap();
        for item in arr {
            let mut ni = item.clone();
            if let Some(parts) = ni.as_array_mut()
                && parts.len() >= 3
                && let Some(nid) = parts[2].as_str()
            {
                parts[2] = json!(prefix_rel_path(member_rel, nid));
            }
            out.push(ni);
        }
    }
    if let Some(obj) = part["cov_file_lines"].as_object() {
        let dst = agg["cov_file_lines"].as_object_mut().unwrap();
        for (rel, lines) in obj {
            let key = prefix_rel_path(member_rel, rel);
            let mut merged: BTreeSet<u64> = dst
                .get(&key)
                .and_then(|v| v.as_array())
                .into_iter()
                .flatten()
                .filter_map(|x| x.as_u64())
                .collect();
            if let Some(arr) = lines.as_array() {
                for v in arr {
                    if let Some(n) = v.as_u64() {
                        merged.insert(n);
                    }
                }
            }
            dst.insert(key, json!(merged.into_iter().collect::<Vec<_>>()));
        }
        let files_hit = dst.len() as u64;
        let lines_hit: u64 = dst
            .values()
            .filter_map(|v| v.as_array().map(|a| a.len() as u64))
            .sum();
        agg["cov_files_hit"] = json!(files_hit);
        agg["cov_lines_hit"] = json!(lines_hit);
    }
    if let Some(obj) = part["file_durations_ms"].as_object() {
        let dst = agg["file_durations_ms"].as_object_mut().unwrap();
        for (rel, v) in obj {
            dst.insert(prefix_rel_path(member_rel, rel), v.clone());
        }
    }
    if let Some(obj) = part["dyn_reach"].as_object() {
        let dst = agg["dyn_reach"].as_object_mut().unwrap();
        for (rel, v) in obj {
            let k = prefix_rel_path(member_rel, rel);
            let mut vals = BTreeSet::new();
            if let Some(arr) = v.as_array() {
                for item in arr {
                    if let Some(s) = item.as_str() {
                        vals.insert(prefix_rel_path(member_rel, s));
                    }
                }
            }
            dst.insert(k, json!(vals.into_iter().collect::<Vec<_>>()));
        }
    }
    if let Some(arr) = part["cleared_lastfailed"].as_array() {
        let out = agg["cleared_lastfailed"].as_array_mut().unwrap();
        for v in arr {
            if let Some(s) = v.as_str() {
                out.push(json!(prefix_rel_path(member_rel, s)));
            }
        }
    }
    if let Some(arr) = part["collected_test_files"].as_array() {
        let out = agg["collected_test_files"].as_array_mut().unwrap();
        for v in arr {
            if let Some(s) = v.as_str() {
                out.push(json!(prefix_rel_path(member_rel, s)));
            }
        }
    }
}

pub fn stop_workspace_daemons(root: &Path, python: Option<&Path>) -> usize {
    let Ok(Some(members)) = discover_uv_workspace(root) else {
        return 0;
    };
    let mut stopped = 0usize;
    for m in members {
        if m.rel_path == "." {
            continue;
        }
        if daemon::stop_daemon(&m.root, python).unwrap_or(false) {
            stopped += 1;
        }
    }
    stopped
}

pub fn try_execute_workspace(params: &WorkspaceExecParams<'_>) -> Result<Option<WorkspaceOutcome>> {
    let WorkspaceExecParams {
        root,
        cfg,
        raw_args,
        effective_backend,
        effective_inline_snapshot,
        eff_maxfail,
        eff_lf,
        eff_ff,
        eff_lfnf,
        emit_test_cases,
        changed_files,
        affected_active,
        force_full_suite,
        allow_green_hash_record,
        t_wall,
    } = *params;

    if cfg.pyargs {
        return Ok(None);
    }

    let ws_settings = pytest_config::resolve_active_settings(
        root,
        cfg.config_file.as_deref(),
        &cfg.override_ini,
        cfg.python.as_deref(),
        raw_args,
    );
    if let Some(ref err) = ws_settings.invalid_explicit_config {
        return Err(crate::cli::cli_addopts::pytest_usage_err(err));
    }
    let resolved_ws_cfg: Option<PathBuf> = cfg
        .config_file
        .as_ref()
        .map(|cf| {
            if cf.is_absolute() {
                cf.clone()
            } else {
                root.join(cf)
            }
        })
        .or_else(|| {
            let env_ao = std::env::var("PYTEST_ADDOPTS").ok()?;
            crate::cli::cli_addopts::extract_config_file_from_str(&env_ao)
                .and_then(|_| ws_settings.active_config_path.clone())
        });

    let Some(DiscoveredWorkspace {
        members,
        exc_set,
        py_file_pats,
    }) = discover_uv_workspace_internal(
        root,
        &cfg.paths,
        resolved_ws_cfg.as_deref(),
        &cfg.override_ini,
        cfg.python.as_deref(),
    )?
    else {
        return Ok(None);
    };

    let mut plan_items: Vec<WorkspacePlanItem> = Vec::new();
    let mut deferred_seed_green: Vec<PendingGreenEntry> = Vec::new();
    let mut cutoff_checked = 0usize;
    let mut total_graph_ms = 0.0;

    if affected_active && !force_full_suite && !changed_files.is_empty() {
        let root_idx = members.iter().position(|m| m.rel_path == ".");
        let mut owned_changes: BTreeMap<usize, Vec<PathBuf>> = BTreeMap::new();
        let mut root_wide = false;
        for cf in changed_files {
            let rel = if cf.is_absolute() {
                cf.strip_prefix(root)
                    .unwrap_or(cf)
                    .to_string_lossy()
                    .replace('\\', "/")
            } else {
                cf.to_string_lossy().replace('\\', "/")
            };
            if let Some((idx, m)) = members
                .iter()
                .enumerate()
                .find(|(_, m)| m.rel_path != "." && rel.starts_with(&format!("{}/", m.rel_path)))
            {
                let inner = rel
                    .strip_prefix(&format!("{}/", m.rel_path))
                    .unwrap_or(&rel);
                owned_changes
                    .entry(idx)
                    .or_default()
                    .push(PathBuf::from(inner));
            } else if let Some(ridx) = root_idx {
                owned_changes
                    .entry(ridx)
                    .or_default()
                    .push(PathBuf::from(rel));
            } else {
                root_wide = true;
            }
        }
        if root_wide {
            for m in members {
                plan_items.push(WorkspacePlanItem {
                    member: m,
                    targets: Vec::new(),
                    targets_are_explicit: false,
                    explicit_member_dir: false,
                    pending_green: Vec::new(),
                    scope_key: String::new(),
                    graph_ms: 0.0,
                    can_record_member_green: false,
                });
            }
        } else {
            let mut active_seeds = BTreeSet::new();
            let mut force_all_members = false;
            let mut seed_targets: BTreeMap<usize, Vec<String>> = BTreeMap::new();
            let mut seed_hashes: BTreeMap<usize, Vec<(String, String)>> = BTreeMap::new();
            let mut seed_scopes: BTreeMap<usize, String> = BTreeMap::new();
            let mut seed_record: BTreeMap<usize, bool> = BTreeMap::new();
            for (idx, inner_files) in owned_changes {
                let m = &members[idx];
                let forced_rootdir = (m.rel_path != ".").then_some(m.root.as_path());
                let eff_member_cfg = effective_member_config(
                    root,
                    &m.root,
                    resolved_ws_cfg.as_deref(),
                    ws_settings.allow_pytest9,
                );
                let m_settings = pytest_config::resolve_active_settings_with_rootdir(
                    &m.root,
                    forced_rootdir,
                    eff_member_cfg.as_deref(),
                    &cfg.override_ini,
                    cfg.python.as_deref(),
                    raw_args,
                );
                let cutoff = if cfg.expect_red {
                    EarlyCutoffOutcome::NeedsExecution {
                        semantically_changed: inner_files.clone(),
                        computed_hashes: Vec::new(),
                        elapsed_ms: 0.0,
                    }
                } else {
                    pure_opt::check_semantic_early_cutoff_scoped(
                        &m.root,
                        &inner_files,
                        &m_settings.scope_key,
                        m_settings.doctest_active,
                    )
                };
                match cutoff {
                    EarlyCutoffOutcome::CutoffHit { checked_files, .. } => {
                        cutoff_checked += checked_files;
                    }
                    EarlyCutoffOutcome::NeedsExecution {
                        semantically_changed,
                        computed_hashes,
                        ..
                    } => {
                        let mut aff = affected::compute_affected_tests_scoped(
                            &m.root,
                            &semantically_changed,
                            Some(&m_settings.python_files),
                            m_settings.testpaths.as_deref(),
                            m_settings.doctest_modules,
                            Some(&m_settings.norecursedirs_patterns),
                        )?;
                        aff.affected_test_files.retain(|tf| {
                            !lastfailed::is_rel_ignored(
                                root,
                                &m.root,
                                tf,
                                &cfg.ignores,
                                &cfg.ignore_globs,
                            ) && !lastfailed::is_rel_ignored(
                                &m.root,
                                &m.root,
                                tf,
                                &m_settings.configured_ignores,
                                &m_settings.configured_ignore_globs,
                            )
                        });
                        if !m.extra_ignores.is_empty() {
                            aff.affected_test_files.retain(|tf| {
                                !m.extra_ignores
                                    .iter()
                                    .any(|ig| tf == ig || tf.starts_with(&format!("{ig}/")))
                            });
                        }
                        if m.rel_path == "." && aff.fallback_full_suite {
                            force_all_members = true;
                        }
                        total_graph_ms += aff.elapsed_ms;
                        active_seeds.insert(idx);
                        seed_targets.insert(idx, aff.affected_test_files);
                        seed_hashes.insert(idx, computed_hashes);
                        seed_scopes.insert(idx, m_settings.scope_key);
                        seed_record.insert(idx, !aff.fallback_full_suite);
                    }
                }
            }
            if active_seeds.is_empty() {
                let wall_ms = t_wall.elapsed().as_secs_f64() * 1000.0;
                return Ok(Some(WorkspaceOutcome::EarlyExit {
                    early_cutoff: cutoff_checked > 0,
                    checked_files: cutoff_checked,
                    affected_files: 0,
                    wall_ms,
                    message: if cutoff_checked > 0 {
                        format!(
                            "ryjin: Semantic-AST Early Cutoff (0 runtime changes across {cutoff_checked} edited file(s); verified in {wall_ms:.2} ms)"
                        )
                    } else {
                        "ryjin: 0 tests affected across workspace".to_string()
                    },
                }));
            }
            let mut selected = expand_reverse_dependents(&members, &active_seeds);
            if force_all_members {
                selected.extend(0..members.len());
            }
            for idx in selected {
                let m = members[idx].clone();
                let is_seed = active_seeds.contains(&idx);
                let targets = if is_seed {
                    seed_targets.remove(&idx).unwrap_or_default()
                } else {
                    Vec::new()
                };
                if is_seed && targets.is_empty() {
                    if allow_green_hash_record
                        && seed_record.get(&idx).copied().unwrap_or(false)
                        && let Some(hs) = seed_hashes.remove(&idx)
                        && !hs.is_empty()
                        && let Some(sk) = seed_scopes.remove(&idx)
                    {
                        deferred_seed_green.push((m.root.clone(), sk, hs));
                    }
                    continue;
                }
                plan_items.push(WorkspacePlanItem {
                    member: m,
                    targets,
                    targets_are_explicit: false,
                    explicit_member_dir: false,
                    pending_green: seed_hashes.remove(&idx).unwrap_or_default(),
                    scope_key: seed_scopes.remove(&idx).unwrap_or_default(),
                    graph_ms: total_graph_ms,
                    can_record_member_green: allow_green_hash_record
                        && is_seed
                        && seed_record.get(&idx).copied().unwrap_or(false),
                });
            }
        }
    } else {
        for (idx, targets, explicit_member_dir) in
            route_paths_to_members_detailed(root, &members, &cfg.paths, &exc_set, &py_file_pats)
        {
            let has_explicit = !targets.is_empty();
            plan_items.push(WorkspacePlanItem {
                member: members[idx].clone(),
                targets,
                targets_are_explicit: has_explicit,
                explicit_member_dir,
                pending_green: Vec::new(),
                scope_key: String::new(),
                graph_ms: 0.0,
                can_record_member_green: false,
            });
        }
    }

    if plan_items.is_empty() {
        for (m_root, sk, hashes) in &deferred_seed_green {
            pure_opt::record_green_hashes_scoped(m_root, sk, hashes);
        }
        let wall_ms = t_wall.elapsed().as_secs_f64() * 1000.0;
        return Ok(Some(WorkspaceOutcome::EarlyExit {
            early_cutoff: false,
            checked_files: 0,
            affected_files: 0,
            wall_ms,
            message: "ryjin: 0 workspace member tests selected".to_string(),
        }));
    }

    let mut agg = json!({
        "ok": true,
        "backend_used": "auto",
        "workers_used": 1,
        "passed": 0,
        "failed": 0,
        "skipped": 0,
        "failures": [],
        "probes": [],
        "snapshot_updates": [],
        "cov_files_hit": 0,
        "cov_lines_hit": 0,
        "cov_file_lines": {},
        "dyn_reach": {},
        "file_durations_ms": {},
        "reruns": 0,
        "flaky": 0,
        "test_cases": [],
        "plan_cache_hit": true,
        "timed_out": false,
        "maxfail_reached": false,
        "cleared_lastfailed": [],
        "collected_test_files": [],
        "phase_durations": [],
        "hidden_durations": 0,
        "report_header_lines": [],
        "terminal_summary_lines": [],
        "workspace_members": [],
    });

    let mut backends_seen = BTreeSet::new();
    let mut members_ran = Vec::new();
    let mut pending_green = deferred_seed_green;
    let mut accum_failed = 0usize;

    for item in plan_items {
        if let Some(limit) = eff_maxfail
            && limit > 0
            && accum_failed >= limit
        {
            agg["maxfail_reached"] = json!(true);
            break;
        }
        let m = &item.member;
        if member_excluded_by_ignore_globs(
            root,
            m,
            &cfg.ignore_globs,
            item.targets_are_explicit,
            item.explicit_member_dir,
        ) {
            continue;
        }
        let explicit_for_ignores: &[String] = if item.targets_are_explicit {
            &item.targets
        } else {
            &[]
        };
        let Some(rebased_ignores) = rebase_ignores_for_member(
            root,
            m,
            &cfg.ignores,
            explicit_for_ignores,
            item.explicit_member_dir,
        ) else {
            continue;
        };
        let Some(rebased_deselect) = rebase_deselect_for_member(root, m, &cfg.deselect) else {
            continue;
        };
        let mut member_cfg = cfg.clone();
        member_cfg.ignores = rebased_ignores;
        member_cfg.ignore_globs = cfg
            .ignore_globs
            .iter()
            .map(|g| {
                let p = Path::new(g);
                if p.is_absolute() {
                    g.clone()
                } else {
                    std::path::absolute(root.join(p))
                        .unwrap_or_else(|_| root.join(p))
                        .to_string_lossy()
                        .into_owned()
                }
            })
            .collect();
        let eff_member_cfg = effective_member_config(
            root,
            &m.root,
            resolved_ws_cfg.as_deref(),
            ws_settings.allow_pytest9,
        );
        member_cfg.config_file = eff_member_cfg.clone();
        if let Some(ref bt) = cfg.basetemp {
            let base = if bt.is_absolute() {
                bt.clone()
            } else {
                root.join(bt)
            };
            let slug = if m.rel_path == "." {
                "_root".to_string()
            } else {
                m.rel_path.replace('/', "__")
            };
            let member_bt = base.join(slug);
            std::fs::create_dir_all(&member_bt)?;
            member_cfg.basetemp = Some(member_bt);
        }
        member_cfg.deselect = rebased_deselect;
        member_cfg.probes = rebase_probes_for_member(root, &cfg.probes);
        let force_rootdir = (m.rel_path != ".").then_some(m.root.as_path());
        let m_settings = pytest_config::resolve_active_settings_with_rootdir(
            &m.root,
            force_rootdir,
            member_cfg.config_file.as_deref(),
            &member_cfg.override_ini,
            member_cfg.python.as_deref(),
            raw_args,
        );
        let member_inline_snap = member_cfg
            .inline_snapshot
            .clone()
            .or_else(|| {
                crate::snapshot::extract_inline_snapshot_from_tokens(&m_settings.addopts_tokens)
            })
            .or_else(|| effective_inline_snapshot.map(str::to_string));
        let lf_opts = m_settings.lastfailed_cfg.clone();
        let allow_pytest_cache =
            !lastfailed::is_cacheprovider_disabled(&lf_opts, &member_cfg.plugins);
        if member_cfg.cache_clear || lf_opts.cache_clear {
            lastfailed::clear_caches_with_opts(&m.root, &lf_opts.cache_dir, allow_pytest_cache);
        }
        let prev_lf =
            lastfailed::load_lastfailed_with_opts(&m.root, &lf_opts.cache_dir, allow_pytest_cache);
        let member_eff_lfnf =
            member_cfg
                .last_failed_no_failures
                .as_deref()
                .unwrap_or(if lf_opts.lfnf_explicit {
                    lf_opts.last_failed_no_failures.as_str()
                } else {
                    eff_lfnf
                });
        let rem_maxfail = eff_maxfail.map(|l| {
            if l == 0 {
                0
            } else {
                l.saturating_sub(accum_failed)
            }
        });
        let err_ctx = format!("Worker error in workspace member `{}`", m.rel_path);
        let explicit_dir_targets = [String::from(".")];
        let (eff_targets, eff_explicit) = if item.explicit_member_dir && item.targets.is_empty() {
            (&explicit_dir_targets[..], true)
        } else {
            (&item.targets[..], item.targets_are_explicit)
        };
        let outcome = runner::execute_single_suite(&SuiteRunInput {
            root: &m.root,
            lf_root: &m.root,
            cfg: &member_cfg,
            targets: eff_targets,
            targets_are_explicit: eff_explicit,
            extra_ignores: &m.extra_ignores,
            cov_sources: &[],
            cov_paths: &[],
            effective_backend,
            effective_inline_snapshot: member_inline_snap.as_deref(),
            eff_maxfail: rem_maxfail,
            eff_lf,
            eff_ff,
            eff_lfnf: member_eff_lfnf,
            emit_test_cases,
            track_dyn_reach: !changed_files.is_empty(),
            replay_record: false,
            replay_split_live_nodes: None,
            cache_dir: &lf_opts.cache_dir,
            allow_pytest_cache,
            python_files: Some(&m_settings.python_files),
            testpaths: m_settings.testpaths.as_deref(),
            norecursedirs_patterns: Some(&m_settings.norecursedirs_patterns),
            configured_ignores: &m_settings.configured_ignores,
            configured_ignore_globs: &m_settings.configured_ignore_globs,
            doctest_modules: m_settings.doctest_modules,
            allow_static_pruning: !m_settings.has_active_external_plugins,
            default_markexpr: m_settings.default_markexpr.as_deref(),
            force_rootdir,
            prev_lastfailed: &prev_lf,
            error_context: &err_ctx,
        })?;
        let SuiteRunOutcome::Executed { resp: part, .. } = outcome else {
            if let SuiteRunOutcome::PostConfigureUsageError(msg) = outcome {
                return Err(crate::cli::cli_addopts::pytest_usage_err(&msg));
            }
            continue;
        };
        let m_dyn = runner::extract_dyn_reach(&part);
        crate::coverage::merge_and_save_dyn_reach(&m.root, &m_dyn);
        if let Some(b) = part["backend_used"].as_str() {
            backends_seen.insert(b.to_string());
        }
        let m_failed = part["failed"].as_u64().unwrap_or(0) as usize;
        let m_skipped_loop = part["runtestloop_handled"].as_bool().unwrap_or(false)
            && part["executed"].as_u64().unwrap_or(0) == 0;
        accum_failed += m_failed;
        if item.can_record_member_green
            && m_failed == 0
            && !m_skipped_loop
            && !item.pending_green.is_empty()
        {
            pending_green.push((m.root.clone(), item.scope_key, item.pending_green));
        }
        merge_member_response(&m.rel_path, &part, &mut agg);
        members_ran.push(m.rel_path.clone());
    }

    let backend_label = if backends_seen.is_empty() {
        "auto".to_string()
    } else if backends_seen.len() == 1 {
        backends_seen.into_iter().next().unwrap()
    } else {
        backends_seen.into_iter().collect::<Vec<_>>().join("+")
    };
    agg["backend_used"] = json!(backend_label);
    agg["workspace_members"] = json!(members_ran);

    Ok(Some(WorkspaceOutcome::Executed {
        resp: agg,
        graph_ms: total_graph_ms,
        pending_green,
    }))
}

#[cfg(test)]
#[path = "uv_workspace_tests.rs"]
mod tests;
