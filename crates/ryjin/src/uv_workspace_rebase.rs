//! Path and CLI-filter rebasing helpers for isolated `[tool.uv.workspace]` member runs.

use crate::uv_workspace::WorkspaceMember;
use globset::GlobSet;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;

const REBASE_SKIP_DIRS: &[&str] = &[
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

pub(crate) fn collect_excluded_dirs(
    ws_root: &Path,
    dir: &Path,
    max_depth: usize,
    exc_set: &GlobSet,
    out: &mut Vec<String>,
) {
    if max_depth == 0 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        if !entry.file_type().is_ok_and(|ft| ft.is_dir()) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if REBASE_SKIP_DIRS.contains(&name.as_str()) {
            continue;
        }
        let Ok(rel) = path.strip_prefix(ws_root) else {
            continue;
        };
        let rel_posix = rel.to_string_lossy().replace('\\', "/");
        if exc_set.is_match(&rel_posix) {
            out.push(rel_posix);
            continue;
        }
        collect_excluded_dirs(ws_root, &path, max_depth - 1, exc_set, out);
    }
}

pub(crate) fn rebase_probes_for_member(ws_root: &Path, probes: &[String]) -> Vec<String> {
    probes
        .iter()
        .map(|raw| {
            let spec = raw.trim();
            if let Some((left, right)) = spec.rsplit_once(':')
                && !right.is_empty()
                && right.bytes().all(|b| b.is_ascii_digit())
                && !Path::new(left).is_absolute()
            {
                let abs = ws_root.join(left);
                let norm = std::path::absolute(&abs).unwrap_or(abs);
                format!("{}:{right}", norm.display())
            } else {
                raw.clone()
            }
        })
        .collect()
}

fn target_covered_by_ignore(target_file: &str, ignore_rel: &str) -> bool {
    target_file == ignore_rel || target_file.starts_with(&format!("{ignore_rel}/"))
}

pub(crate) fn normalize_target_against_root(ws_root: &Path, raw_path_part: &str) -> String {
    let p = Path::new(raw_path_part);
    let stripped = if p.is_absolute() {
        if let Ok(rel) = p.strip_prefix(ws_root) {
            rel.to_string_lossy().into_owned()
        } else if let Ok(canon_root) = std::fs::canonicalize(ws_root)
            && let Ok(rel) = p.strip_prefix(&canon_root)
        {
            rel.to_string_lossy().into_owned()
        } else {
            return raw_path_part.replace('\\', "/");
        }
    } else {
        raw_path_part.to_string()
    };
    stripped
        .trim_start_matches("./")
        .trim_end_matches('/')
        .replace('\\', "/")
}

pub(crate) fn rebase_ignores_for_member(
    ws_root: &Path,
    member: &WorkspaceMember,
    ignores: &[String],
    explicit_targets: &[String],
    explicit_member_dir: bool,
) -> Option<Vec<String>> {
    let target_files: Vec<String> = explicit_targets
        .iter()
        .map(|t| {
            let f = t.split_once("::").map_or(t.as_str(), |(a, _)| a);
            normalize_target_against_root(&member.root, f)
        })
        .collect();
    let has_targets = !target_files.is_empty();
    let mut out = Vec::new();
    for raw in ignores {
        let norm = normalize_target_against_root(ws_root, raw);
        if norm.is_empty() || norm == "." {
            if !has_targets && !explicit_member_dir {
                return None;
            }
            continue;
        }
        if member.rel_path == "." {
            if !target_files
                .iter()
                .any(|tf| target_covered_by_ignore(tf, &norm))
            {
                out.push(norm);
            }
        } else if norm == member.rel_path || member.rel_path.starts_with(&format!("{norm}/")) {
            if !has_targets && !explicit_member_dir {
                return None;
            }
        } else if let Some(rest) = norm.strip_prefix(&format!("{}/", member.rel_path)) {
            if !target_files
                .iter()
                .any(|tf| target_covered_by_ignore(tf, rest))
            {
                out.push(rest.to_string());
            }
        } else if Path::new(&norm).is_absolute() {
            out.push(norm);
        }
    }
    Some(out)
}

/// Return true when an `--ignore-glob` pattern matches a non-root member directory or any
/// ancestor directory strictly below `ws_root`, unless the member was explicitly targeted.
pub(crate) fn member_excluded_by_ignore_globs(
    ws_root: &Path,
    member: &WorkspaceMember,
    ignore_globs: &[String],
    has_explicit_targets: bool,
    explicit_member_dir: bool,
) -> bool {
    if member.rel_path == "."
        || has_explicit_targets
        || explicit_member_dir
        || ignore_globs.is_empty()
    {
        return false;
    }
    let abs_pats: Vec<String> = ignore_globs
        .iter()
        .filter_map(|g| {
            let trimmed = g.trim();
            if trimmed.is_empty() {
                return None;
            }
            let p = Path::new(trimmed);
            let abs = if p.is_absolute() {
                std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf())
            } else {
                std::path::absolute(ws_root.join(p)).unwrap_or_else(|_| ws_root.join(p))
            };
            Some(abs.to_string_lossy().replace('\\', "/"))
        })
        .collect();
    if abs_pats.is_empty() {
        return false;
    }
    let ws_abs = std::path::absolute(ws_root).unwrap_or_else(|_| ws_root.to_path_buf());
    let mut cur = std::path::absolute(&member.root).unwrap_or_else(|_| member.root.clone());
    loop {
        if cur == ws_abs {
            break;
        }
        let cur_posix = cur.to_string_lossy().replace('\\', "/");
        if abs_pats
            .iter()
            .any(|pat| crate::lastfailed::fnmatch_str(pat, &cur_posix))
        {
            return true;
        }
        if !cur.pop() {
            break;
        }
    }
    false
}

/// Rebase `--deselect` prefixes into a member's relative namespace while preserving
/// pytest's string-prefix matching semantics and trailing separators.
/// Returns `None` when a prefix deselects the entire member.
pub(crate) fn rebase_deselect_for_member(
    ws_root: &Path,
    member: &WorkspaceMember,
    deselect: &[String],
) -> Option<Vec<String>> {
    let mut out = Vec::new();
    for raw in deselect {
        let mut norm = raw.replace('\\', "/");
        if let Some(p) = Path::new(&norm).is_absolute().then_some(norm.clone()) {
            let abs_p = Path::new(&p);
            if let Ok(rel) = abs_p.strip_prefix(ws_root) {
                norm = rel.to_string_lossy().replace('\\', "/");
            } else if let Ok(canon_root) = std::fs::canonicalize(ws_root)
                && let Ok(rel) = abs_p.strip_prefix(&canon_root)
            {
                norm = rel.to_string_lossy().replace('\\', "/");
            }
        }
        let mut clean = norm.as_str();
        while let Some(rest) = clean.strip_prefix("./") {
            clean = rest;
        }
        if clean.is_empty() {
            return None;
        }
        if member.rel_path == "." {
            out.push(clean.to_string());
        } else {
            let member_ns = format!("{}/", member.rel_path);
            if member_ns.starts_with(clean) {
                return None;
            }
            if let Some(rest) = clean.strip_prefix(&member_ns) {
                out.push(rest.to_string());
            }
        }
    }
    Some(out)
}

pub(crate) fn extract_dep_name(spec: &str) -> Option<String> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return None;
    }
    let end = trimmed
        .find(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '-' | '_' | '.'))
        .unwrap_or(trimmed.len());
    let name = &trimmed[..end];
    (!name.is_empty()).then(|| crate::uv_workspace::normalize_pkg_name(name))
}

pub(crate) fn parse_member_metadata(member_root: &Path) -> (Option<String>, Vec<String>) {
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
        .map(crate::uv_workspace::normalize_pkg_name);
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

pub(crate) fn expand_reverse_dependents_impl(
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

pub(crate) fn prefix_rel_path(member_rel: &str, raw: &str) -> String {
    if raw.is_empty() || raw.starts_with('<') || Path::new(raw).is_absolute() {
        return raw.to_string();
    }
    let norm = raw.replace('\\', "/");
    if member_rel.is_empty() || member_rel == "." {
        return norm;
    }
    format!("{member_rel}/{norm}")
}
