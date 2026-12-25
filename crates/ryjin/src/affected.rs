//! Cross-file static affected-test selection engine powered by `heki_ast` & `heki_semantic`
//! with an incremental `(mtime_ns, size)` disk cache (`.ryjin_cache/dep_graph_v1.json`).

use crate::collector::read_norecursedirs;
use anyhow::Result;
use heki_ast::{parse_module, read_source};
use heki_env::{PythonVersion, RuntimeProfile};
use heki_semantic::{ModuleIdentity, analyze_module_as, resolve_relative_module};
use ignore::WalkBuilder;
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::{Instant, UNIX_EPOCH};

#[derive(Debug, Clone, Serialize)]
pub struct AffectedSummary {
    pub elapsed_ms: f64,
    pub cache_hits: usize,
    pub reparsed_files: usize,
    pub indexed_python_files: usize,
    pub changed_modules: Vec<String>,
    pub transitive_affected_modules: usize,
    pub affected_test_files: Vec<String>,
    pub fallback_full_suite: bool,
    pub parse_failures: usize,
    pub dynamic_edges_used: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ModuleNode {
    module_name: String,
    rel_path: String,
    mtime_ns: u128,
    size: u64,
    is_package: bool,
    is_test_file: bool,
    is_conftest: bool,
    conftest_dir: Option<String>,
    runtime_imports: Vec<RawImport>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RawImport {
    module: Option<String>,
    imported_name: String,
    level: u32,
    is_from: bool,
}

fn file_stamp(path: &Path) -> (u128, u64) {
    if let Ok(meta) = std::fs::metadata(path) {
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos());
        (mtime_ns, meta.len())
    } else {
        (0, 0)
    }
}

pub fn compute_affected_tests(root: &Path, changed_paths: &[PathBuf]) -> Result<AffectedSummary> {
    let t0 = Instant::now();
    let py_files = discover_all_project_python_files(root);
    let profile = RuntimeProfile::from(PythonVersion::PY313);

    let cache_path = root.join(".ryjin_cache").join("dep_graph_v1.json");
    let cached_map: FxHashMap<String, ModuleNode> = std::fs::read(&cache_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Vec<ModuleNode>>(&bytes).ok())
        .map(|vec| vec.into_iter().map(|n| (n.rel_path.clone(), n)).collect())
        .unwrap_or_default();

    let outcomes: Vec<Option<(ModuleNode, bool)>> = py_files
        .par_iter()
        .map(|path| {
            let rel_path = path
                .strip_prefix(root)
                .unwrap_or(path)
                .to_string_lossy()
                .replace('\\', "/");
            let (mtime_ns, size) = file_stamp(path);
            if let Some(existing) = cached_map.get(&rel_path)
                && existing.mtime_ns == mtime_ns
                && existing.size == size
            {
                return Some((existing.clone(), true));
            }
            parse_module_node(root, path, rel_path, mtime_ns, size, profile)
                .ok()
                .map(|n| (n, false))
        })
        .collect();

    let mut cache_hits = 0usize;
    let mut reparsed_files = 0usize;
    let mut parse_failures = 0usize;
    let mut nodes = Vec::with_capacity(outcomes.len());
    for item in outcomes {
        match item {
            Some((node, hit)) => {
                if hit {
                    cache_hits += 1;
                } else {
                    reparsed_files += 1;
                }
                nodes.push(node);
            }
            None => parse_failures += 1,
        }
    }

    if reparsed_files > 0 {
        if let Some(parent) = cache_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(encoded) = serde_json::to_vec(&nodes) {
            let _ = std::fs::write(&cache_path, encoded);
        }
    }

    let mut mod_to_idx: FxHashMap<String, usize> = FxHashMap::default();
    let mut path_to_idx: FxHashMap<String, usize> = FxHashMap::default();
    for (idx, node) in nodes.iter().enumerate() {
        mod_to_idx.insert(node.module_name.clone(), idx);
        path_to_idx.insert(node.rel_path.clone(), idx);
    }

    let mut reverse_deps: Vec<Vec<usize>> = vec![Vec::new(); nodes.len()];
    for (idx, node) in nodes.iter().enumerate() {
        for imp in &node.runtime_imports {
            for target_idx in resolve_import_targets(node, imp, &mod_to_idx) {
                if target_idx != idx {
                    reverse_deps[target_idx].push(idx);
                }
            }
        }
    }

    let mut queue = VecDeque::new();
    let mut visited: FxHashSet<usize> = FxHashSet::default();
    let mut changed_modules = Vec::new();
    let mut unindexed_change = false;

    for cpath in changed_paths {
        let rel = if cpath.is_absolute() {
            cpath
                .strip_prefix(root)
                .unwrap_or(cpath)
                .to_string_lossy()
                .replace('\\', "/")
        } else {
            cpath.to_string_lossy().replace('\\', "/")
        };
        if let Some(&idx) = path_to_idx.get(&rel) {
            if visited.insert(idx) {
                changed_modules.push(nodes[idx].module_name.clone());
                queue.push_back(idx);
            }
        } else {
            unindexed_change = true;
        }
    }

    let mut selected_set: FxHashSet<String> = FxHashSet::default();
    let mut dynamic_edges_used = 0usize;
    let dyn_reach = crate::coverage::load_dyn_reach(root);

    let fallback_full_suite = parse_failures > 0 || unindexed_change;
    let affected_test_files = if fallback_full_suite {
        let mut all_tests: Vec<String> = nodes
            .iter()
            .filter(|n| n.is_test_file)
            .map(|n| n.rel_path.clone())
            .collect();
        all_tests.sort();
        all_tests
    } else {
        while let Some(curr) = queue.pop_front() {
            for &importer in &reverse_deps[curr] {
                if visited.insert(importer) {
                    queue.push_back(importer);
                }
            }
            if nodes[curr].is_conftest
                && let Some(cdir) = &nodes[curr].conftest_dir
            {
                for (other_idx, other) in nodes.iter().enumerate() {
                    let under_dir =
                        cdir.is_empty() || other.rel_path.starts_with(&format!("{cdir}/"));
                    if under_dir && visited.insert(other_idx) {
                        queue.push_back(other_idx);
                    }
                }
            }
        }

        for &idx in &visited {
            let n = &nodes[idx];
            if n.is_test_file {
                selected_set.insert(n.rel_path.clone());
            }
            // Union dynamic subprocess reachability edges (`.marshal` spool) for scripts / CLI modules.
            if let Some(tests) = dyn_reach.get(&n.rel_path) {
                for t in tests {
                    if path_to_idx.contains_key(t) && selected_set.insert(t.clone()) {
                        dynamic_edges_used += 1;
                    }
                }
            }
        }

        let mut selected: Vec<String> = selected_set.into_iter().collect();
        selected.sort();
        selected
    };

    Ok(AffectedSummary {
        elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
        cache_hits,
        reparsed_files,
        indexed_python_files: nodes.len(),
        changed_modules,
        transitive_affected_modules: if fallback_full_suite {
            nodes.len()
        } else {
            visited.len()
        },
        affected_test_files,
        fallback_full_suite,
        parse_failures,
        dynamic_edges_used,
    })
}

fn should_skip_dir(name: &str, rel_str: &str) -> bool {
    if name.starts_with('.')
        || matches!(
            name,
            "__pycache__"
                | "venv"
                | "env"
                | "node_modules"
                | "target"
                | "build"
                | "dist"
                | "site"
                | "docs"
        )
    {
        return true;
    }
    name == "data" && (rel_str == "tests/data" || rel_str.starts_with("tests/data/"))
}

pub fn discover_all_project_python_files(root: &Path) -> Vec<PathBuf> {
    let norecurse = read_norecursedirs(root);
    let mut out = Vec::new();
    let root_clone = root.to_path_buf();
    let norec_clone = norecurse.clone();
    let walker = WalkBuilder::new(root)
        .hidden(false)
        .git_ignore(true)
        .filter_entry(move |entry| {
            if entry.depth() == 0 {
                return true;
            }
            let path = entry.path();
            let rel = path.strip_prefix(&root_clone).unwrap_or(path);
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            let name = entry.file_name().to_string_lossy();
            if entry.file_type().is_some_and(|ft| ft.is_dir())
                && should_skip_dir(name.as_ref(), &rel_str)
            {
                return false;
            }
            !(norec_clone.is_match(name.as_ref()) || norec_clone.is_match(&rel_str))
        })
        .build();
    for entry in walker.flatten() {
        let p = entry.path();
        if p.is_file() && p.extension().and_then(|e| e.to_str()) == Some("py") {
            out.push(p.to_path_buf());
        }
    }
    out.sort();
    out.dedup();
    out
}

fn parse_module_node(
    _root: &Path,
    path: &Path,
    rel_path: String,
    mtime_ns: u128,
    size: u64,
    profile: RuntimeProfile,
) -> Result<ModuleNode> {
    let (module_name, is_package) = module_name_from_rel_path(&rel_path);
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let is_conftest = file_name == "conftest.py";
    let is_test_file = !is_conftest
        && ((file_name.starts_with("test_") && file_name.ends_with(".py"))
            || file_name.ends_with("_test.py"));
    let conftest_dir = is_conftest.then(|| {
        Path::new(&rel_path)
            .parent()
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default()
    });

    let source = read_source(path)?;
    let parsed =
        parse_module(&source).map_err(|e| anyhow::anyhow!("parse error in {rel_path}: {e:?}"))?;
    let identity = ModuleIdentity {
        name: &module_name,
        is_package,
        root_is_package: false,
    };
    let sem = analyze_module_as(&parsed, &source, profile, Some(identity));

    let runtime_imports = sem
        .imports
        .iter()
        .filter(|imp| !imp.in_type_checking && !sem.in_main_guard(imp.span.start))
        .map(|imp| RawImport {
            module: imp.module.clone(),
            imported_name: imp.imported_name.clone(),
            level: imp.level,
            is_from: imp.is_from,
        })
        .collect();

    Ok(ModuleNode {
        module_name,
        rel_path,
        mtime_ns,
        size,
        is_package,
        is_test_file,
        is_conftest,
        conftest_dir,
        runtime_imports,
    })
}

fn module_name_from_rel_path(rel_path: &str) -> (String, bool) {
    let stripped = rel_path.strip_prefix("src/").unwrap_or(rel_path);
    let no_ext = stripped.strip_suffix(".py").unwrap_or(stripped);
    if let Some(pkg) = no_ext.strip_suffix("/__init__") {
        (pkg.replace('/', "."), true)
    } else if no_ext == "__init__" {
        (String::new(), true)
    } else {
        (no_ext.replace('/', "."), false)
    }
}

fn resolve_import_targets(
    importer: &ModuleNode,
    imp: &RawImport,
    mod_to_idx: &FxHashMap<String, usize>,
) -> Vec<usize> {
    let mut targets = Vec::new();
    let base_mod = if imp.level > 0 {
        resolve_relative_module(
            &importer.module_name,
            importer.is_package,
            imp.level,
            imp.module.as_deref(),
            false,
        )
    } else {
        imp.module.clone()
    };

    if imp.is_from {
        if let Some(base) = base_mod {
            if let Some(&idx) = mod_to_idx.get(&base) {
                targets.push(idx);
            }
            if !imp.imported_name.is_empty() && imp.imported_name != "*" {
                let candidate = if base.is_empty() {
                    imp.imported_name.clone()
                } else {
                    format!("{base}.{}", imp.imported_name)
                };
                if let Some(&sub_idx) = mod_to_idx.get(&candidate) {
                    targets.push(sub_idx);
                }
            }
        }
    } else {
        let full = base_mod.unwrap_or_else(|| imp.imported_name.clone());
        let mut prefix = String::new();
        for part in full.split('.') {
            if !prefix.is_empty() {
                prefix.push('.');
            }
            prefix.push_str(part);
            if let Some(&idx) = mod_to_idx.get(&prefix) {
                targets.push(idx);
            }
        }
    }
    targets
}
