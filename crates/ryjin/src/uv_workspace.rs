//! `[tool.uv.workspace]` monorepo discovery and isolated per-member execution with
//! unified coverage, durations, CI report, and `--llm` aggregation.

use crate::affected;
use crate::cli::RunConfig;
use crate::daemon;
use crate::lastfailed;
use crate::prefetch;
use crate::progress::ProgressRenderer;
use crate::pure_opt::{self, EarlyCutoffOutcome};
use anyhow::{Result, bail};
use globset::{Glob, GlobSet, GlobSetBuilder};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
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
}

#[derive(Debug, Clone)]
pub struct WorkspacePlanItem {
    pub member: WorkspaceMember,
    pub targets: Vec<String>,
    pub pending_green: Vec<(String, String)>,
    pub graph_ms: f64,
    pub can_record_member_green: bool,
}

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
        pending_green: Vec<(PathBuf, Vec<(String, String)>)>,
    },
}

pub fn normalize_pkg_name(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_sep = false;
    for ch in raw.trim().chars() {
        if matches!(ch, '-' | '_' | '.') {
            if !prev_sep && !out.is_empty() {
                out.push('-');
                prev_sep = true;
            }
        } else {
            out.push(ch.to_ascii_lowercase());
            prev_sep = false;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

fn extract_dep_name(spec: &str) -> Option<String> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return None;
    }
    let end = trimmed
        .find(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '-' | '_' | '.'))
        .unwrap_or(trimmed.len());
    let name = &trimmed[..end];
    (!name.is_empty()).then(|| normalize_pkg_name(name))
}

fn parse_member_metadata(member_root: &Path) -> (Option<String>, Vec<String>) {
    let Ok(txt) = std::fs::read_to_string(member_root.join("pyproject.toml")) else {
        return (None, Vec::new());
    };
    let Ok(val) = toml::from_str::<toml::Value>(&txt) else {
        return (None, Vec::new());
    };
    let name = val
        .get("project")
        .and_then(|p| p.get("name"))
        .and_then(|n| n.as_str())
        .map(normalize_pkg_name);
    let mut deps = BTreeSet::new();
    if let Some(arr) = val
        .get("project")
        .and_then(|p| p.get("dependencies"))
        .and_then(|d| d.as_array())
    {
        for item in arr {
            if let Some(s) = item.as_str()
                && let Some(dep) = extract_dep_name(s)
            {
                deps.insert(dep);
            }
        }
    }
    if let Some(opt_tbl) = val
        .get("project")
        .and_then(|p| p.get("optional-dependencies"))
        .and_then(|d| d.as_table())
    {
        for list_val in opt_tbl.values() {
            if let Some(arr) = list_val.as_array() {
                for item in arr {
                    if let Some(s) = item.as_str()
                        && let Some(dep) = extract_dep_name(s)
                    {
                        deps.insert(dep);
                    }
                }
            }
        }
    }
    if let Some(groups_tbl) = val.get("dependency-groups").and_then(|d| d.as_table()) {
        for list_val in groups_tbl.values() {
            if let Some(arr) = list_val.as_array() {
                for item in arr {
                    if let Some(s) = item.as_str()
                        && let Some(dep) = extract_dep_name(s)
                    {
                        deps.insert(dep);
                    }
                }
            }
        }
    }
    (name, deps.into_iter().collect())
}

fn compile_glob_set(patterns: &[String]) -> Result<GlobSet> {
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

fn collect_candidate_dirs(root: &Path, dir: &Path, max_depth: usize, out: &mut Vec<PathBuf>) {
    if max_depth == 0 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if WORKSPACE_SKIP_DIRS.contains(&name.as_str()) {
            continue;
        }
        if path != root && path.join("pyproject.toml").is_file() {
            out.push(path.clone());
        }
        collect_candidate_dirs(root, &path, max_depth - 1, out);
    }
}

pub fn discover_uv_workspace(root: &Path) -> Result<Option<Vec<WorkspaceMember>>> {
    let pyproject_path = root.join("pyproject.toml");
    if !pyproject_path.is_file() {
        return Ok(None);
    }
    let Ok(txt) = std::fs::read_to_string(&pyproject_path) else {
        return Ok(None);
    };
    let Ok(doc) = toml::from_str::<toml::Value>(&txt) else {
        return Ok(None);
    };
    let Some(ws_tbl) = doc
        .get("tool")
        .and_then(|t| t.get("uv"))
        .and_then(|u| u.get("workspace"))
        .and_then(|w| w.as_table())
    else {
        return Ok(None);
    };

    let member_pats: Vec<String> = ws_tbl
        .get("members")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    if member_pats.is_empty() {
        return Ok(None);
    }
    let exclude_pats: Vec<String> = ws_tbl
        .get("exclude")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();

    let inc_set = compile_glob_set(&member_pats)?;
    let exc_set = compile_glob_set(&exclude_pats)?;
    let mut dirs = Vec::new();
    collect_candidate_dirs(root, root, 6, &mut dirs);
    dirs.sort();
    dirs.dedup();

    let mut members = Vec::new();
    for d in dirs {
        let Ok(rel) = d.strip_prefix(root) else {
            continue;
        };
        let rel_posix = rel.to_string_lossy().replace('\\', "/");
        if rel_posix.is_empty() || !inc_set.is_match(&rel_posix) || exc_set.is_match(&rel_posix) {
            continue;
        }
        let (name, deps) = parse_member_metadata(&d);
        members.push(WorkspaceMember {
            name,
            rel_path: rel_posix,
            root: d,
            deps,
        });
    }
    if members.is_empty() {
        return Ok(None);
    }
    members.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    Ok(Some(members))
}

pub fn route_paths_to_members(
    members: &[WorkspaceMember],
    paths: &[String],
) -> Vec<(usize, Vec<String>)> {
    if paths.is_empty() {
        return (0..members.len()).map(|i| (i, Vec::new())).collect();
    }
    let mut routed: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    for raw in paths {
        let (path_part, node_suffix) = match raw.split_once("::") {
            Some((a, b)) => (a, Some(b)),
            None => (raw.as_str(), None),
        };
        let norm = path_part
            .trim_start_matches("./")
            .trim_end_matches('/')
            .replace('\\', "/");
        if norm.is_empty() || norm == "." {
            for idx in 0..members.len() {
                routed.entry(idx).or_default();
            }
            continue;
        }
        for (idx, m) in members.iter().enumerate() {
            if norm == m.rel_path {
                routed.entry(idx).or_default();
            } else if let Some(rest) = norm.strip_prefix(&format!("{}/", m.rel_path)) {
                let target = match node_suffix {
                    Some(suf) => format!("{rest}::{suf}"),
                    None => rest.to_string(),
                };
                routed.entry(idx).or_default().push(target);
            } else if m.rel_path.starts_with(&format!("{norm}/")) {
                routed.entry(idx).or_default();
            }
        }
    }
    routed.into_iter().collect()
}

pub fn expand_reverse_dependents(
    members: &[WorkspaceMember],
    seed_indices: &BTreeSet<usize>,
) -> BTreeSet<usize> {
    let mut name_to_idx: BTreeMap<&str, usize> = BTreeMap::new();
    for (i, m) in members.iter().enumerate() {
        if let Some(ref n) = m.name {
            name_to_idx.insert(n.as_str(), i);
        }
    }
    let mut rdeps: Vec<Vec<usize>> = vec![Vec::new(); members.len()];
    for (i, m) in members.iter().enumerate() {
        for dep in &m.deps {
            if let Some(&dep_idx) = name_to_idx.get(dep.as_str())
                && dep_idx != i
            {
                rdeps[dep_idx].push(i);
            }
        }
    }
    let mut visited = seed_indices.clone();
    let mut q: VecDeque<usize> = seed_indices.iter().copied().collect();
    while let Some(cur) = q.pop_front() {
        for &nxt in &rdeps[cur] {
            if visited.insert(nxt) {
                q.push_back(nxt);
            }
        }
    }
    visited
}

fn prefix_rel_path(member_rel: &str, raw: &str) -> String {
    if raw.is_empty() || raw.starts_with('<') || Path::new(raw).is_absolute() {
        return raw.to_string();
    }
    format!("{member_rel}/{}", raw.replace('\\', "/"))
}

fn merge_member_response(member_rel: &str, part: &Value, agg: &mut Value) {
    let passed = agg["passed"].as_u64().unwrap_or(0) + part["passed"].as_u64().unwrap_or(0);
    let failed = agg["failed"].as_u64().unwrap_or(0) + part["failed"].as_u64().unwrap_or(0);
    let skipped = agg["skipped"].as_u64().unwrap_or(0) + part["skipped"].as_u64().unwrap_or(0);
    let reruns = agg["reruns"].as_u64().unwrap_or(0) + part["reruns"].as_u64().unwrap_or(0);
    let flaky = agg["flaky"].as_u64().unwrap_or(0) + part["flaky"].as_u64().unwrap_or(0);
    let hidden_durs = agg["hidden_durations"].as_u64().unwrap_or(0)
        + part["hidden_durations"].as_u64().unwrap_or(0);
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

    agg["passed"] = json!(passed);
    agg["failed"] = json!(failed);
    agg["skipped"] = json!(skipped);
    agg["reruns"] = json!(reruns);
    agg["flaky"] = json!(flaky);
    agg["hidden_durations"] = json!(hidden_durs);
    agg["workers_used"] = json!(workers_used);
    agg["plan_cache_hit"] = json!(plan_hit);
    agg["timed_out"] = json!(timed_out);
    agg["maxfail_reached"] = json!(maxfail_reached);
    if col_err {
        agg["collection_error"] = json!(true);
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
}

pub fn stop_workspace_daemons(root: &Path, python: Option<&Path>) -> usize {
    let Ok(Some(members)) = discover_uv_workspace(root) else {
        return 0;
    };
    let mut stopped = 0usize;
    for m in members {
        if daemon::stop_daemon(&m.root, python).unwrap_or(false) {
            stopped += 1;
        }
    }
    stopped
}

#[allow(clippy::too_many_arguments)]
pub fn try_execute_workspace(
    root: &Path,
    cfg: &RunConfig,
    effective_backend: &str,
    effective_inline_snapshot: Option<&str>,
    eff_maxfail: Option<usize>,
    eff_lf: bool,
    eff_ff: bool,
    eff_lfnf: &str,
    emit_test_cases: bool,
    changed_files: &[PathBuf],
    affected_active: bool,
    force_full_suite: bool,
    t_wall: Instant,
) -> Result<Option<WorkspaceOutcome>> {
    let Some(members) = discover_uv_workspace(root)? else {
        return Ok(None);
    };

    let mut plan_items: Vec<WorkspacePlanItem> = Vec::new();
    let mut cutoff_checked = 0usize;
    let mut total_graph_ms = 0.0;

    if affected_active && !force_full_suite && !changed_files.is_empty() {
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
                .find(|(_, m)| rel.starts_with(&format!("{}/", m.rel_path)))
            {
                let inner = rel
                    .strip_prefix(&format!("{}/", m.rel_path))
                    .unwrap_or(&rel);
                owned_changes
                    .entry(idx)
                    .or_default()
                    .push(PathBuf::from(inner));
            } else {
                root_wide = true;
            }
        }
        if root_wide {
            for m in members {
                plan_items.push(WorkspacePlanItem {
                    member: m,
                    targets: Vec::new(),
                    pending_green: Vec::new(),
                    graph_ms: 0.0,
                    can_record_member_green: false,
                });
            }
        } else {
            let mut active_seeds = BTreeSet::new();
            let mut seed_targets: BTreeMap<usize, Vec<String>> = BTreeMap::new();
            let mut seed_hashes: BTreeMap<usize, Vec<(String, String)>> = BTreeMap::new();
            let mut seed_record: BTreeMap<usize, bool> = BTreeMap::new();
            for (idx, inner_files) in owned_changes {
                let m = &members[idx];
                let cutoff = if cfg.expect_red {
                    EarlyCutoffOutcome::NeedsExecution {
                        semantically_changed: inner_files.clone(),
                        computed_hashes: Vec::new(),
                        elapsed_ms: 0.0,
                    }
                } else {
                    pure_opt::check_semantic_early_cutoff(&m.root, &inner_files)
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
                        let aff = affected::compute_affected_tests(&m.root, &semantically_changed)?;
                        total_graph_ms += aff.elapsed_ms;
                        active_seeds.insert(idx);
                        seed_targets.insert(idx, aff.affected_test_files);
                        seed_hashes.insert(idx, computed_hashes);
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
            let selected = expand_reverse_dependents(&members, &active_seeds);
            for idx in selected {
                let m = members[idx].clone();
                let is_seed = active_seeds.contains(&idx);
                let targets = if is_seed {
                    seed_targets.remove(&idx).unwrap_or_default()
                } else {
                    Vec::new()
                };
                if is_seed && targets.is_empty() {
                    if seed_record.get(&idx).copied().unwrap_or(false)
                        && let Some(hs) = seed_hashes.get(&idx)
                    {
                        pure_opt::record_green_hashes(&m.root, hs);
                    }
                    continue;
                }
                plan_items.push(WorkspacePlanItem {
                    member: m,
                    targets,
                    pending_green: seed_hashes.remove(&idx).unwrap_or_default(),
                    graph_ms: total_graph_ms,
                    can_record_member_green: is_seed
                        && seed_record.get(&idx).copied().unwrap_or(false)
                        && !cfg.expect_red
                        && eff_maxfail.is_none(),
                });
            }
        }
    } else {
        for (idx, targets) in route_paths_to_members(&members, &cfg.paths) {
            plan_items.push(WorkspacePlanItem {
                member: members[idx].clone(),
                targets,
                pending_green: Vec::new(),
                graph_ms: 0.0,
                can_record_member_green: false,
            });
        }
    }

    if plan_items.is_empty() {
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
        "phase_durations": [],
        "hidden_durations": 0,
        "workspace_members": [],
    });

    let mut backends_seen = BTreeSet::new();
    let mut members_ran = Vec::new();
    let mut pending_green = Vec::new();
    let mut accum_failed = 0usize;
    let progress_enabled = cfg.progress.is_enabled(cfg.llm);

    for item in plan_items {
        if let Some(limit) = eff_maxfail
            && limit > 0
            && accum_failed >= limit
        {
            agg["maxfail_reached"] = json!(true);
            break;
        }
        let m = &item.member;
        let lf_opts = lastfailed::read_config(&m.root, &cfg.override_ini);
        if cfg.cache_clear || lf_opts.cache_clear {
            lastfailed::clear_caches(&m.root, &lf_opts.cache_dir);
        }
        let prev_lf = lastfailed::load_lastfailed(&m.root, &lf_opts.cache_dir);
        let mut m_targets = item.targets.clone();
        let mut lf_active = false;
        let mut lf_nodeids = Vec::new();
        if eff_lf {
            match lastfailed::plan_last_failed(&m.root, &m_targets, &prev_lf, eff_lfnf) {
                lastfailed::LastFailedPlan::DeselectAll => continue,
                lastfailed::LastFailedPlan::Selected {
                    target_files,
                    nodeids,
                } => {
                    m_targets = target_files;
                    lf_nodeids = nodeids;
                    lf_active = true;
                }
                lastfailed::LastFailedPlan::RunAll => {}
            }
        } else if eff_ff {
            lf_nodeids = prev_lf.iter().cloned().collect();
        }

        let audit = pure_opt::audit_and_prune_test_files_with_ignores(
            &m.root,
            &m_targets,
            &cfg.ignores,
            cfg.keyword.as_deref(),
            cfg.markexpr.as_deref(),
        );
        if audit.total_test_files > 0 && audit.surviving_test_files.is_empty() {
            continue;
        }
        let eff_targets = if audit.pruned_by_kleene > 0 && !audit.surviving_test_files.is_empty() {
            audit.surviving_test_files
        } else {
            m_targets
        };
        let dispatched_backend = if effective_backend == "auto" && audit.requires_process_isolation
        {
            "fork-heki"
        } else {
            effective_backend
        };
        let rem_maxfail = eff_maxfail.map(|l| {
            if l == 0 {
                0
            } else {
                l.saturating_sub(accum_failed)
            }
        });
        let shard_val = cfg.shard.map(|(mi, n)| json!([mi, n]));
        let seed_val = cfg.randomly_seed.as_ref().map(|s| match s {
            crate::cli::RandomlySeed::Seed(v) => json!(v),
            crate::cli::RandomlySeed::Last => json!("last"),
            crate::cli::RandomlySeed::Default => json!("default"),
        });

        let mut req = json!({
            "cmd": "run",
            "targets": eff_targets,
            "keyword": cfg.keyword,
            "markexpr": cfg.markexpr,
            "workers": cfg.workers,
            "backend": dispatched_backend,
            "cov": cfg.cov,
            "cov_sources": cfg.cov_sources,
            "stream_progress": progress_enabled,
            "track_dyn_reach": cfg.cov || !changed_files.is_empty(),
            "ignores": cfg.ignores,
            "override_ini": cfg.override_ini,
            "warnings": cfg.warnings,
            "zero_assert_files": audit.zero_assert_files,
            "stateful_order_locked_files": audit.stateful_order_locked_files,
            "inline_snapshot_mode": effective_inline_snapshot,
            "has_empty_snapshot_call": audit.has_empty_snapshot_call,
            "uses_inline_snapshot": audit.uses_inline_snapshot,
            "has_async_tests": audit.has_async_tests,
            "snapshot_update": cfg.snapshot_update,
            "snapshot_warn_unused": cfg.snapshot_warn_unused,
            "snapshot_details": cfg.snapshot_details,
            "emit_test_cases": emit_test_cases,
            "reruns": cfg.reruns,
            "reruns_delay": cfg.reruns_delay,
            "only_rerun": cfg.only_rerun,
            "timeout_sec": cfg.timeout_sec,
            "shard": shard_val,
            "randomly_seed": seed_val,
        });
        req["llm"] = json!(cfg.llm);
        req["llm_full_tb"] = json!(cfg.llm_full_tb);
        req["locals"] = json!(cfg.locals);
        req["probes"] = json!(cfg.probes);
        req["probe_vars"] = json!(cfg.probe_vars);
        req["max_hits"] = json!(cfg.max_hits);
        req["benchmark_disable"] = json!(cfg.benchmark_disable);
        req["benchmark_skip"] = json!(cfg.benchmark_skip);
        req["benchmark_only"] = json!(cfg.benchmark_only);
        req["maxfail"] = json!(rem_maxfail);
        req["expect_red"] = json!(cfg.expect_red);
        req["lf_active"] = json!(lf_active);
        req["ff_active"] = json!(eff_ff && !lf_active);
        req["lf_nodeids"] = json!(lf_nodeids);
        req["prev_lastfailed"] = json!(prev_lf.iter().cloned().collect::<Vec<_>>());
        req["capture_durations"] = json!(cfg.durations.is_some());
        req["durations_n"] = json!(cfg.durations);
        req["durations_min"] = json!(cfg.durations_min);

        let py_override = cfg.python.as_deref();
        let starting_daemon = !cfg.cold && !daemon::endpoint_for(&m.root, py_override).exists();
        let _prefetch = (cfg.cold || starting_daemon)
            .then(|| prefetch::spawn_cold_page_cache_prefetch(&m.root, py_override, &eff_targets));
        let mut progress = ProgressRenderer::new(cfg.progress, cfg.llm, cfg.quiet);
        progress.begin_startup(starting_daemon);
        let resp_res = if cfg.cold {
            daemon::run_cold_once_streaming(
                &m.root,
                py_override,
                &req,
                cfg.timeout_sec,
                &mut |ev| progress.handle_event(ev),
            )
        } else {
            daemon::ensure_daemon(&m.root, py_override).and_then(|(ep, _, _)| {
                daemon::send_rpc_endpoint_streaming(&ep, &req, cfg.timeout_sec, &mut |ev| {
                    progress.handle_event(ev)
                })
            })
        };
        progress.finish();
        drop(_prefetch);
        let part = resp_res?;
        if !part["ok"].as_bool().unwrap_or(false) {
            bail!("Worker error in workspace member `{}`: {part}", m.rel_path);
        }
        if !part["timed_out"].as_bool().unwrap_or(false) {
            lastfailed::save_lastfailed_from_response(
                &m.root,
                &lf_opts.cache_dir,
                &prev_lf,
                &part,
            )?;
        }
        if let Some(b) = part["backend_used"].as_str() {
            backends_seen.insert(b.to_string());
        }
        let m_failed = part["failed"].as_u64().unwrap_or(0) as usize;
        accum_failed += m_failed;
        if item.can_record_member_green && m_failed == 0 && !item.pending_green.is_empty() {
            pending_green.push((m.root.clone(), item.pending_green));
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
mod tests {
    use super::*;

    #[test]
    fn normalizes_names_and_routes_member_paths() {
        assert_eq!(normalize_pkg_name("My_Pkg.Core"), "my-pkg-core");
        assert_eq!(
            extract_dep_name("alpha_lib>=1.0; python_version>='3.11'"),
            Some("alpha-lib".to_string())
        );

        let members = vec![
            WorkspaceMember {
                name: Some("alpha".to_string()),
                rel_path: "packages/alpha".to_string(),
                root: PathBuf::from("/ws/packages/alpha"),
                deps: vec![],
            },
            WorkspaceMember {
                name: Some("beta".to_string()),
                rel_path: "packages/beta".to_string(),
                root: PathBuf::from("/ws/packages/beta"),
                deps: vec!["alpha".to_string()],
            },
        ];
        let routed = route_paths_to_members(
            &members,
            &["packages/alpha/tests/test_a.py::test_one".to_string()],
        );
        assert_eq!(
            routed,
            vec![(0, vec!["tests/test_a.py::test_one".to_string()])]
        );
        let seeds: BTreeSet<usize> = [0].into_iter().collect();
        let all = expand_reverse_dependents(&members, &seeds);
        assert_eq!(all, [0, 1].into_iter().collect());
    }

    #[test]
    fn discovers_members_honoring_excludes() {
        let dir = std::env::temp_dir().join(format!("ryjin_ws_unit_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("packages/alpha")).unwrap();
        std::fs::create_dir_all(dir.join("packages/skipme")).unwrap();
        std::fs::write(
            dir.join("pyproject.toml"),
            "[tool.uv.workspace]\nmembers = [\"packages/*\"]\nexclude = [\"packages/skipme\"]\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("packages/alpha/pyproject.toml"),
            "[project]\nname = \"alpha\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("packages/skipme/pyproject.toml"),
            "[project]\nname = \"skipme\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        let ws = discover_uv_workspace(&dir).unwrap().unwrap();
        assert_eq!(ws.len(), 1);
        assert_eq!(ws[0].rel_path, "packages/alpha");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
