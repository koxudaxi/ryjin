//! Coverage source-path discovery and scope matching across workspace-relative
//! modules, explicit test directories, and external or `site-packages` targets.

use crate::affected::discover_all_project_python_files;
use crate::cov_config::ResolvedCovConfig;
use heki_env::project_layout::detect_project_source_roots;
use ignore::WalkBuilder;
use rustc_hash::{FxHashMap, FxHashSet};
use std::path::{Path, PathBuf};

fn suffix_after_site_packages(rel: &str) -> &str {
    let mut best = rel;
    for marker in ["/site-packages/", "/dist-packages/"] {
        if let Some(pos) = best.rfind(marker) {
            best = &best[pos + marker.len()..];
        }
    }
    for prefix in ["site-packages/", "dist-packages/"] {
        if let Some(rest) = best.strip_prefix(prefix) {
            best = rest;
        }
    }
    best
}

fn has_test_dir_segment(rel: &str) -> bool {
    rel.split('/')
        .rev()
        .skip(1)
        .any(|p| p == "tests" || p == "testing")
}

pub(crate) fn is_test_rel_path(rel: &str, collected_test_files: &FxHashSet<String>) -> bool {
    if collected_test_files.contains(rel) {
        return true;
    }
    let fname = Path::new(rel)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    let scoped = suffix_after_site_packages(rel);
    fname == "conftest.py"
        || (fname.starts_with("test_") && fname.ends_with(".py"))
        || fname.ends_with("_test.py")
        || has_test_dir_segment(scoped)
}

fn is_test_rel_within_cov_source(
    rel: &str,
    src_norm: &str,
    collected_test_files: &FxHashSet<String>,
) -> bool {
    if collected_test_files.contains(rel) {
        return true;
    }
    let fname = Path::new(rel)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    if fname == "conftest.py"
        || (fname.starts_with("test_") && fname.ends_with(".py"))
        || fname.ends_with("_test.py")
    {
        return true;
    }
    let inner = if let Some(rest) = rel.strip_prefix(src_norm) {
        rest.trim_start_matches('/')
    } else {
        suffix_after_site_packages(rel)
    };
    has_test_dir_segment(inner)
}

pub(crate) fn is_explicit_test_cov_source(
    norm: &str,
    collected_test_files: &FxHashSet<String>,
) -> bool {
    if collected_test_files.contains(norm) {
        return true;
    }
    let scoped = suffix_after_site_packages(norm);
    let parts: Vec<&str> = scoped.split('/').filter(|p| !p.is_empty()).collect();
    if parts.iter().any(|p| *p == "tests" || *p == "testing") {
        return true;
    }
    let last = parts.last().copied().unwrap_or("");
    if last == "conftest"
        || last == "conftest.py"
        || last.starts_with("test_")
        || last.ends_with("_test")
        || last.ends_with("_test.py")
    {
        return true;
    }
    if !scoped.ends_with(".py") && scoped.contains('.') {
        return scoped.split('.').any(|p| {
            matches!(p, "tests" | "testing" | "conftest")
                || p.starts_with("test_")
                || p.ends_with("_test")
        });
    }
    false
}

fn expand_cov_source_norms(root: Option<&Path>, src: &str) -> Vec<(String, bool)> {
    let norm = src.trim_end_matches('/').replace('\\', "/");
    let mut out = vec![(norm.clone(), true)];
    let Some(root) = root else {
        return out;
    };
    let root_canon = root.canonicalize().ok();
    let raw_cand = if Path::new(src).is_absolute() {
        PathBuf::from(src)
    } else if !norm.is_empty() && norm != "." {
        root.join(&norm)
    } else {
        return out;
    };
    if raw_cand.exists()
        && let Ok(canon) = std::fs::canonicalize(&raw_cand)
    {
        let canon_str = canon
            .to_string_lossy()
            .replace('\\', "/")
            .trim_end_matches('/')
            .to_string();
        if !canon_str.is_empty() && !out.iter().any(|(s, _)| s == &canon_str) {
            out.push((canon_str, false));
        }
        if let Some(rel) = canon.strip_prefix(root).ok().or_else(|| {
            root_canon
                .as_deref()
                .and_then(|rc| canon.strip_prefix(rc).ok())
        }) {
            let rel_str = rel
                .to_string_lossy()
                .replace('\\', "/")
                .trim_end_matches('/')
                .to_string();
            if !rel_str.is_empty() && !out.iter().any(|(s, _)| s == &rel_str) {
                out.push((rel_str, false));
            }
        }
    }
    out
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn is_source_file_in_scope(
    rel: &str,
    cov_sources: &[String],
    collected_test_files: &FxHashSet<String>,
) -> bool {
    is_source_file_in_scope_with_roots(rel, cov_sources, &[], collected_test_files)
}

pub(crate) fn is_source_file_in_scope_with_roots(
    rel: &str,
    cov_sources: &[String],
    source_roots: &[String],
    collected_test_files: &FxHashSet<String>,
) -> bool {
    is_source_file_in_scope_for_root(None, rel, cov_sources, source_roots, collected_test_files)
}

pub(crate) fn is_source_file_in_scope_for_root(
    root: Option<&Path>,
    rel: &str,
    cov_sources: &[String],
    source_roots: &[String],
    collected_test_files: &FxHashSet<String>,
) -> bool {
    let is_test = is_test_rel_path(rel, collected_test_files);
    if cov_sources.is_empty() {
        return !is_test;
    }
    cov_sources.iter().any(|src| {
        let norm = src.trim_end_matches('/').replace('\\', "/");
        if norm == "." || norm.is_empty() {
            return !is_test;
        }
        let explicit_test_src = is_explicit_test_cov_source(&norm, collected_test_files);
        for (cand_norm, is_raw) in expand_cov_source_norms(root, src) {
            if rel == cand_norm || rel.starts_with(&format!("{cand_norm}/")) {
                if !explicit_test_src
                    && is_test_rel_within_cov_source(rel, &cand_norm, collected_test_files)
                {
                    continue;
                }
                return true;
            }
            if !is_raw {
                continue;
            }
            if is_test && !explicit_test_src {
                continue;
            }
            let mod_path = cand_norm.replace('.', "/");
            let scoped = suffix_after_site_packages(rel);
            if rel == format!("src/{mod_path}.py")
                || rel.starts_with(&format!("src/{mod_path}/"))
                || rel == format!("{mod_path}.py")
                || rel.starts_with(&format!("{mod_path}/"))
                || scoped == format!("{mod_path}.py")
                || scoped.starts_with(&format!("{mod_path}/"))
                || source_roots.iter().any(|sr| {
                    let clean = sr.trim_matches('/');
                    !clean.is_empty()
                        && clean != "."
                        && (rel == format!("{clean}/{mod_path}.py")
                            || rel.starts_with(&format!("{clean}/{mod_path}/")))
                })
            {
                return true;
            }
        }
        false
    })
}

#[cfg(test)]
pub(crate) fn resolve_cov_source_paths(
    root: &Path,
    cov_sources: &[String],
) -> Option<Vec<PathBuf>> {
    resolve_cov_source_paths_with_overrides(root, cov_sources, &FxHashMap::default())
}

fn resolve_cov_source_paths_with_overrides(
    root: &Path,
    cov_sources: &[String],
    overrides: &FxHashMap<String, Vec<String>>,
) -> Option<Vec<PathBuf>> {
    if cov_sources.is_empty() {
        return None;
    }
    let detected_roots = detect_project_source_roots(root);
    let mut roots = Vec::new();
    for src in cov_sources {
        let norm = src.trim_end_matches('/').replace('\\', "/");
        if norm.is_empty() || norm == "." {
            return None;
        }
        let mut candidates = Vec::new();
        if let Some(ov_list) = overrides.get(src).filter(|v| !v.is_empty()) {
            for ov in ov_list {
                let ov_p = PathBuf::from(ov);
                let abs_p = if ov_p.is_absolute() {
                    ov_p
                } else {
                    root.join(ov_p)
                };
                if let Ok(canon) = abs_p.canonicalize() {
                    candidates.push(canon);
                }
                candidates.push(abs_p);
            }
        } else if Path::new(&norm).is_absolute() {
            let abs_p = PathBuf::from(&norm);
            if let Ok(canon) = abs_p.canonicalize() {
                candidates.push(canon);
            }
            candidates.push(abs_p);
        } else {
            let mod_path = norm.replace('.', "/");
            let direct = root.join(&norm);
            if let Ok(canon) = direct.canonicalize() {
                candidates.push(canon);
            }
            candidates.extend([
                direct,
                root.join(format!("{mod_path}.py")),
                root.join(&mod_path),
                root.join("src").join(format!("{mod_path}.py")),
                root.join("src").join(&mod_path),
            ]);
            for sr in &detected_roots {
                let clean = sr.trim_matches('/');
                if !clean.is_empty() && clean != "." && clean != "src" {
                    candidates.push(root.join(clean).join(format!("{mod_path}.py")));
                    candidates.push(root.join(clean).join(&mod_path));
                }
            }
        }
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
        // Disable ignore filters so gitignored generated modules (e.g. `_version.py`) are discovered like `coverage.py`.
        let walker = WalkBuilder::new(&p)
            .standard_filters(false)
            .hidden(false)
            .filter_entry(|entry| {
                if entry.depth() == 0 {
                    return true;
                }
                let name = entry.file_name().to_string_lossy();
                if entry.file_type().is_some_and(|ft| ft.is_dir()) {
                    return !name.starts_with('.')
                        && !matches!(
                            name.as_ref(),
                            "__pycache__"
                                | "venv"
                                | "env"
                                | "node_modules"
                                | "target"
                                | "build"
                                | "dist"
                        )
                        && entry.path().join("__init__.py").is_file();
                }
                if entry.file_type().is_some_and(|ft| ft.is_file()) {
                    let is_py = entry.path().extension().and_then(|e| e.to_str()) == Some("py");
                    return is_py
                        && !name.starts_with('.')
                        && !name.chars().any(|c| {
                            matches!(
                                c,
                                '#' | '~'
                                    | '!'
                                    | '$'
                                    | '@'
                                    | '%'
                                    | '^'
                                    | '&'
                                    | '*'
                                    | '('
                                    | ')'
                                    | '+'
                                    | '='
                                    | ','
                            )
                        });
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

pub fn discover_in_scope_cov_rel_paths(
    root: &Path,
    cfg: &ResolvedCovConfig,
    collected_test_files: &FxHashSet<String>,
    raw_file_lines: &FxHashMap<String, Vec<u32>>,
    raw_branch_arcs: &FxHashMap<String, Vec<(u32, i32)>>,
) -> Vec<String> {
    let run_inc = cfg.effective_run_include();
    let mut all_py =
        resolve_cov_source_paths_with_overrides(root, &cfg.sources, &cfg.resolved_source_overrides)
            .unwrap_or_else(|| discover_all_project_python_files(root));
    for key in raw_file_lines.keys().chain(raw_branch_arcs.keys()) {
        let p = PathBuf::from(key);
        let full = if p.is_absolute() { p } else { root.join(p) };
        if full.is_file() && full.extension().and_then(|e| e.to_str()) == Some("py") {
            all_py.push(full);
        }
    }
    let root_canon = root.canonicalize().ok();
    let source_roots = detect_project_source_roots(root);
    let mut scope_sources = cfg.sources.clone();
    for ov_list in cfg.resolved_source_overrides.values() {
        for ov in ov_list {
            if !scope_sources.contains(ov) {
                scope_sources.push(ov.clone());
            }
        }
    }
    let mut rels: Vec<String> = all_py
        .into_iter()
        .filter_map(|path| {
            let rel = path
                .strip_prefix(root)
                .ok()
                .or_else(|| {
                    root_canon
                        .as_deref()
                        .and_then(|rc| path.strip_prefix(rc).ok())
                })
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            if is_source_file_in_scope_for_root(
                Some(root),
                &rel,
                &scope_sources,
                &source_roots,
                collected_test_files,
            ) && crate::cov_config::matches_cov_file_filters(
                root,
                &rel,
                &cfg.omit,
                run_inc,
                &cfg.report_include,
            ) {
                Some(rel)
            } else {
                None
            }
        })
        .collect();
    rels.sort();
    rels.dedup();
    rels
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_package_source_matches_site_packages_paths() {
        let collected = FxHashSet::default();
        let sources = vec!["my_pkg".to_string()];
        assert!(is_source_file_in_scope_for_root(
            None,
            "/venv/lib/python3.14/site-packages/my_pkg/mod.py",
            &sources,
            &[],
            &collected,
        ));
        assert!(is_source_file_in_scope_for_root(
            None,
            "/venv/lib/python3.14/site-packages/my_pkg.py",
            &sources,
            &[],
            &collected,
        ));
        assert!(!is_source_file_in_scope_for_root(
            None,
            "/venv/lib/python3.14/site-packages/other_pkg/mod.py",
            &sources,
            &[],
            &collected,
        ));
        assert!(!is_source_file_in_scope_for_root(
            None,
            "/venv/lib/python3.14/site-packages/my_pkg/tests/test_mod.py",
            &sources,
            &[],
            &collected,
        ));
    }

    #[test]
    fn resolved_source_overrides_prefer_wheel_dir_without_walking_checkout_src() {
        let base = std::env::temp_dir().join(format!(
            "ryjin_cov_scope_override_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let root = base.join("proj");
        let wheel_pkg = base.join("venv/lib/python3.14/site-packages/my_pkg");
        std::fs::create_dir_all(root.join("src/my_pkg")).unwrap();
        std::fs::create_dir_all(&wheel_pkg).unwrap();
        std::fs::write(root.join("src/my_pkg/__init__.py"), "x = 1\n").unwrap();
        std::fs::write(wheel_pkg.join("__init__.py"), "x = 1\n").unwrap();
        let wheel_str = wheel_pkg
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let mut cfg = ResolvedCovConfig {
            sources: vec!["my_pkg".to_string()],
            ..Default::default()
        };
        cfg.resolved_source_overrides
            .insert("my_pkg".to_string(), vec![wheel_str.clone()]);
        let rels = discover_in_scope_cov_rel_paths(
            &root,
            &cfg,
            &FxHashSet::default(),
            &FxHashMap::default(),
            &FxHashMap::default(),
        );
        assert_eq!(rels.len(), 1, "expected only wheel copy, got {rels:?}");
        assert!(
            rels[0].ends_with("site-packages/my_pkg/__init__.py"),
            "unexpected resolved path: {rels:?}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}
