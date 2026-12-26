//! Path and CLI-filter rebasing helpers for isolated `[tool.uv.workspace]` member runs.

use crate::uv_workspace::WorkspaceMember;
use std::path::Path;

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

/// Rebase `--deselect` prefixes into a member's relative namespace.
/// Returns `None` when a prefix deselects the entire member.
pub(crate) fn rebase_deselect_for_member(
    ws_root: &Path,
    member: &WorkspaceMember,
    deselect: &[String],
) -> Option<Vec<String>> {
    let mut out = Vec::new();
    for raw in deselect {
        let (p, suf) = raw
            .split_once("::")
            .map_or((raw.as_str(), None), |(a, b)| (a, Some(b)));
        let norm = normalize_target_against_root(ws_root, p);
        if suf.is_none()
            && (norm.is_empty()
                || norm == "."
                || (member.rel_path != "."
                    && (norm == member.rel_path
                        || member.rel_path.starts_with(&format!("{norm}/")))))
        {
            return None;
        }
        if member.rel_path == "." {
            out.push(raw.clone());
        } else if let Some(rest) = norm.strip_prefix(&format!("{}/", member.rel_path)) {
            out.push(match suf {
                Some(s) => format!("{rest}::{s}"),
                None => rest.to_string(),
            });
        }
    }
    Some(out)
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
