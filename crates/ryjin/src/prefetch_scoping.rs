//! Target-scoped forward import closure, typed dependency-graph snapshot loading,
//! and fan-in ranked third-party C-extension prewarm selection.

use crate::semantic_hazards::{
    analyze_module_hazards, resolve_known_target_python_version, resolve_target_runtime_profile,
};
use heki_ast::{parse_module, read_source};
use heki_env::environment::{
    PythonBuild, dist_info_fingerprint, native_extensions, native_extensions_for,
};
use heki_env::project_layout::{detect_project_source_roots, module_of_path};
use heki_env::{PythonVersion, RuntimeProfile};
use heki_semantic::{ModuleIdentity, analyze_module_as, resolve_relative_module};
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::UNIX_EPOCH;

const PREWARM_CEXT_DENYLIST: &[&str] = &[
    "pytest",
    "_pytest",
    "pluggy",
    "ryjin",
    "zygote_host",
    "coverage",
    "pytest_cov",
    "time_machine",
    "_time_machine",
    "torch",
    "tensorflow",
    "jax",
    "jaxlib",
    "cupy",
    "pycuda",
    "playwright",
    "watchfiles",
    "grpc",
    "grpclib",
];

const PREWARM_CEXT_COMPANIONS: &[(&str, &[&str])] = &[
    ("pydantic", &["pydantic_core", "pydantic"]),
    ("aiohttp", &["multidict", "yarl", "frozenlist", "propcache"]),
    ("jsonschema", &["rpds"]),
    ("jinja2", &["markupsafe"]),
];

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct DepGraphSnapshot {
    #[serde(default)]
    pub source_roots: Option<Vec<String>>,
    pub nodes: Vec<DepGraphNode>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct DepGraphNode {
    pub module_name: String,
    pub rel_path: String,
    #[serde(default)]
    pub mtime_ns: u128,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub is_package: bool,
    #[serde(default)]
    #[allow(dead_code)]
    pub is_conftest: bool,
    #[serde(default)]
    pub runtime_imports: Vec<DepGraphImport>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct DepGraphImport {
    pub module: Option<String>,
    #[serde(default)]
    pub imported_name: String,
    #[serde(default)]
    pub level: u32,
    #[serde(default)]
    pub is_from: bool,
    #[serde(default)]
    pub prunable_tc: bool,
}

pub(crate) fn load_dep_graph_snapshot(
    root: &Path,
    expected_source_roots: &[String],
) -> Option<DepGraphSnapshot> {
    let path = root.join(".ryjin_cache").join("dep_graph_v3.json");
    let bytes = std::fs::read(&path).ok()?;
    let snap = serde_json::from_slice::<DepGraphSnapshot>(&bytes).ok()?;
    (snap.source_roots.as_deref() == Some(expected_source_roots)).then_some(snap)
}

pub(crate) fn all_module_names_for_rel_path(
    rel_path: &str,
    source_roots: &[String],
) -> Vec<String> {
    let mut out = Vec::new();
    let mut push_unique = |m: String| {
        if !m.is_empty() && !out.contains(&m) {
            out.push(m);
        }
    };
    if let Some((m, _)) = module_of_path(rel_path, source_roots) {
        push_unique(m);
    }
    for sr in source_roots {
        if let Some((m, _)) = module_of_path(rel_path, std::slice::from_ref(sr)) {
            push_unique(m);
        }
    }
    push_unique(module_name_from_rel_path(rel_path).0);
    out
}

fn file_stamp(path: &Path) -> Option<(u128, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    Some((mtime_ns, meta.len()))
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

fn parse_dep_node(
    root: &Path,
    rel_path: &str,
    source_roots: &[String],
    profile: RuntimeProfile,
) -> Option<DepGraphNode> {
    let abs = root.join(rel_path);
    let source = read_source(&abs).ok()?;
    let parsed = parse_module(&source).ok()?;
    let (module_name, is_package) = module_of_path(rel_path, source_roots)
        .unwrap_or_else(|| module_name_from_rel_path(rel_path));
    let is_conftest =
        Path::new(rel_path).file_name().and_then(|n| n.to_str()) == Some("conftest.py");
    let identity = ModuleIdentity {
        name: &module_name,
        is_package,
        root_is_package: false,
    };
    let sem = analyze_module_as(&parsed, &source, profile, Some(identity));
    let hazards = analyze_module_hazards(&parsed, &source, &sem);
    let runtime_imports = sem
        .imports
        .iter()
        .filter(|imp| {
            !sem.in_main_guard(imp.span.start)
                && !(imp.in_type_checking
                    && hazards.can_prune_type_checking_binding(&imp.bound_name))
        })
        .map(|imp| DepGraphImport {
            module: imp.module.clone(),
            imported_name: imp.imported_name.clone(),
            level: imp.level,
            is_from: imp.is_from,
            prunable_tc: false,
        })
        .collect();
    let (mtime_ns, size) = file_stamp(&abs).unwrap_or((0, 0));
    Some(DepGraphNode {
        module_name,
        rel_path: rel_path.to_string(),
        mtime_ns,
        size,
        is_package,
        is_conftest,
        runtime_imports,
    })
}

fn is_valid_prewarm_ident(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes[0].is_ascii_alphabetic()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
}

pub(crate) fn collect_first_party_top_names(root: &Path) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let detected = detect_project_source_roots(root);
    let mut bases = vec![(root.to_path_buf(), false), (root.join("src"), true)];
    for sr in detected {
        let clean = sr.trim_matches('/');
        if !clean.is_empty() && clean != "." && clean != "src" {
            bases.push((root.join(clean), true));
        }
    }
    for (base, is_src_dir) in bases {
        let Ok(rd) = std::fs::read_dir(&base) else {
            continue;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_file() && path.extension().and_then(|e| e.to_str()) == Some("py") {
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    out.insert(stem.to_string());
                }
            } else if ft.is_dir()
                && let Some(name) = entry.file_name().to_str()
            {
                let skip = name.starts_with('.')
                    || name == "__pycache__"
                    || name.ends_with(".egg-info")
                    || name.ends_with(".dist-info");
                if !skip && (is_src_dir || path.join("__init__.py").is_file()) {
                    out.insert(name.to_string());
                }
            }
        }
    }
    if let Ok(txt) = std::fs::read_to_string(root.join("pyproject.toml"))
        && let Ok(doc) = toml::from_str::<toml::Table>(&txt)
        && let Some(raw_name) = doc
            .get("project")
            .and_then(|v| v.get("name"))
            .and_then(toml::Value::as_str)
    {
        let norm = raw_name.trim().replace('-', "_");
        if !norm.is_empty() {
            out.insert(norm.to_ascii_lowercase());
            out.insert(norm);
        }
    }
    out
}

pub(crate) fn extract_cov_source_top_names(
    root: &Path,
    cov_sources: &[String],
) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let root_str = root.to_string_lossy().replace('\\', "/");
    let root_trim = root_str.trim_end_matches('/');
    for raw in cov_sources {
        let mut s = raw.trim().replace('\\', "/");
        if s.is_empty() || s == "." || s == "./" {
            continue;
        }
        if !root_trim.is_empty()
            && let Some(rest) = s.strip_prefix(root_trim)
        {
            s = rest.trim_start_matches('/').to_string();
        }
        while let Some(rest) = s.strip_prefix("./") {
            s = rest.to_string();
        }
        if let Some(rest) = s.strip_prefix("src/") {
            s = rest.to_string();
        } else {
            for sr in detect_project_source_roots(root) {
                let prefix = format!("{}/", sr.trim_matches('/'));
                if prefix != "./"
                    && let Some(rest) = s.strip_prefix(&prefix)
                {
                    s = rest.to_string();
                    break;
                }
            }
        }
        let s = s.trim_end_matches('/').trim_end_matches(".py");
        if s.is_empty() || s == "." {
            continue;
        }
        if let Some(first) = s.split(['/', '.']).next().filter(|p| !p.is_empty()) {
            let norm = first.replace('-', "_");
            out.insert(first.to_string());
            out.insert(norm.to_ascii_lowercase());
            out.insert(norm);
        }
        if let Some(last) = s.rsplit('/').next().filter(|p| !p.is_empty()) {
            let base = last.split('.').next().unwrap_or(last);
            if !base.is_empty() {
                let norm = base.replace('-', "_");
                out.insert(base.to_string());
                out.insert(norm.to_ascii_lowercase());
                out.insert(norm);
            }
        }
    }
    out
}

fn add_enclosing_conftests(
    root: &Path,
    dir_rel: &Path,
    known_rels: &FxHashSet<String>,
    seeds: &mut BTreeSet<String>,
) {
    let mut cur = PathBuf::new();
    let check = |cand: &str, seeds: &mut BTreeSet<String>| {
        if known_rels.contains(cand) || root.join(cand).is_file() {
            seeds.insert(cand.to_string());
        }
    };
    check("conftest.py", seeds);
    for comp in dir_rel.components() {
        cur.push(comp);
        let cand = cur.join("conftest.py").to_string_lossy().replace('\\', "/");
        check(&cand, seeds);
    }
}

fn resolve_internal_rels(
    importer: &DepGraphNode,
    imp: &DepGraphImport,
    mod_to_rels: &FxHashMap<String, Vec<String>>,
    known_rels: &FxHashSet<String>,
) -> Vec<String> {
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
            let mut prefix = String::new();
            for part in base.split('.').filter(|s| !s.is_empty()) {
                if !prefix.is_empty() {
                    prefix.push('.');
                }
                prefix.push_str(part);
                if let Some(rels) = mod_to_rels.get(&prefix) {
                    targets.extend(rels.iter().cloned());
                }
            }
            if !imp.imported_name.is_empty() && imp.imported_name != "*" {
                let candidate = if base.is_empty() {
                    imp.imported_name.clone()
                } else {
                    format!("{base}.{}", imp.imported_name)
                };
                if let Some(rels) = mod_to_rels.get(&candidate) {
                    targets.extend(rels.iter().cloned());
                }
            }
        }
    } else {
        let full = base_mod.unwrap_or_else(|| imp.imported_name.clone());
        let mut prefix = String::new();
        for part in full.split('.').filter(|s| !s.is_empty()) {
            if !prefix.is_empty() {
                prefix.push('.');
            }
            prefix.push_str(part);
            if let Some(rels) = mod_to_rels.get(&prefix) {
                targets.extend(rels.iter().cloned());
            }
        }
    }

    if targets.is_empty()
        && imp.level == 0
        && let Some(parent) = Path::new(&importer.rel_path)
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
    {
        let raw = if imp.is_from {
            imp.module.as_deref()
        } else {
            imp.module.as_deref().or(Some(imp.imported_name.as_str()))
        };
        if let Some(top) = raw
            .and_then(|s| s.split('.').next())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            for cand_path in [
                parent.join(format!("{top}.py")),
                parent.join(top).join("__init__.py"),
            ] {
                let cand = cand_path.to_string_lossy().replace('\\', "/");
                if known_rels.contains(&cand) {
                    targets.push(cand);
                }
            }
        }
    }
    targets
}

fn record_node_external_imports(
    node: &DepGraphNode,
    mod_to_rels: &FxHashMap<String, Vec<String>>,
    known_rels: &FxHashSet<String>,
    first_party_tops: &BTreeSet<String>,
    fan_in: &mut BTreeMap<String, usize>,
) -> Vec<String> {
    let mut internal_next = Vec::new();
    let mut local_ext = BTreeSet::new();
    for imp in &node.runtime_imports {
        if imp.prunable_tc {
            continue;
        }
        let resolved = resolve_internal_rels(node, imp, mod_to_rels, known_rels);
        let has_internal = !resolved.is_empty();
        internal_next.extend(resolved);
        if imp.level != 0 || has_internal {
            continue;
        }
        let target = if imp.is_from {
            imp.module.as_deref()
        } else {
            imp.module.as_deref().or(Some(imp.imported_name.as_str()))
        };
        if let Some(raw_mod) = target.map(str::trim).filter(|s| !s.is_empty()) {
            let top = raw_mod.split('.').next().unwrap_or(raw_mod).trim();
            if !top.is_empty() && !first_party_tops.contains(top) && !mod_to_rels.contains_key(top)
            {
                local_ext.insert(top.to_string());
                if raw_mod != top {
                    local_ext.insert(raw_mod.to_string());
                }
            }
        }
    }
    for m in local_ext {
        *fan_in.entry(m).or_insert(0) += 1;
    }
    internal_next
}

/// Compute the forward transitive import closure starting from `targets`, enclosing
/// `conftest.py` files, and `extra_plugin_mods`, returning external top-level and dotted
/// module fan-in counts scoped to that closure. Falls back to scanning all project `.py`
/// files when `targets` is empty (full suite run).
pub fn collect_target_scoped_external_imports(
    root: &Path,
    python: Option<&Path>,
    targets: &[String],
    extra_plugin_mods: &[String],
) -> BTreeMap<String, usize> {
    let all_py = crate::affected::discover_all_project_python_files(root);
    collect_target_scoped_external_imports_with_files(
        root,
        python,
        targets,
        extra_plugin_mods,
        &all_py,
    )
}

/// Variant of `collect_target_scoped_external_imports` that reuses a pre-discovered
/// project Python file list so callers can avoid duplicate full-repository walks.
pub(crate) fn collect_target_scoped_external_imports_with_files(
    root: &Path,
    python: Option<&Path>,
    targets: &[String],
    extra_plugin_mods: &[String],
    all_py: &[PathBuf],
) -> BTreeMap<String, usize> {
    let profile = resolve_target_runtime_profile(root, python);
    let source_roots = detect_project_source_roots(root);
    let mut known_rels: FxHashSet<String> = FxHashSet::default();
    let mut mod_to_rels: FxHashMap<String, Vec<String>> = FxHashMap::default();
    for p in all_py {
        let rel = p
            .strip_prefix(root)
            .unwrap_or(p)
            .to_string_lossy()
            .replace('\\', "/");
        known_rels.insert(rel.clone());
        for mod_name in all_module_names_for_rel_path(&rel, &source_roots) {
            let entry = mod_to_rels.entry(mod_name).or_default();
            if !entry.contains(&rel) {
                entry.push(rel.clone());
            }
        }
    }

    let mut cached_nodes: FxHashMap<String, DepGraphNode> = FxHashMap::default();
    if let Some(snap) = load_dep_graph_snapshot(root, &source_roots) {
        for node in snap.nodes {
            let rel = node.rel_path.replace('\\', "/");
            let fresh = if node.mtime_ns == 0 && node.size == 0 {
                true
            } else {
                file_stamp(&root.join(&rel))
                    .is_some_and(|(m, s)| m == node.mtime_ns && s == node.size)
            };
            if fresh {
                known_rels.insert(rel.clone());
                if !node.module_name.is_empty() {
                    let entry = mod_to_rels.entry(node.module_name.clone()).or_default();
                    if !entry.contains(&rel) {
                        entry.push(rel.clone());
                    }
                }
                cached_nodes.insert(rel, node);
            }
        }
    }

    let first_party_tops = collect_first_party_top_names(root);
    let mut seeds: BTreeSet<String> = BTreeSet::new();
    let full_suite = targets.is_empty();
    if full_suite {
        seeds.extend(known_rels.iter().cloned());
    } else {
        for raw in targets {
            let base = raw.split("::").next().unwrap_or(raw).trim();
            if base.is_empty() {
                continue;
            }
            let raw_path = Path::new(base);
            let rel = if raw_path.is_absolute() {
                raw_path
                    .strip_prefix(root)
                    .unwrap_or(raw_path)
                    .to_string_lossy()
                    .replace('\\', "/")
            } else {
                base.replace('\\', "/")
            };
            let rel = rel
                .trim_start_matches("./")
                .trim_end_matches('/')
                .to_string();
            let abs = root.join(&rel);
            if abs.is_file() {
                if rel.ends_with(".py") {
                    seeds.insert(rel.clone());
                    let dir_rel = Path::new(&rel).parent().unwrap_or(Path::new(""));
                    add_enclosing_conftests(root, dir_rel, &known_rels, &mut seeds);
                }
            } else if abs.is_dir() {
                let prefix = if rel.is_empty() || rel == "." {
                    String::new()
                } else {
                    format!("{rel}/")
                };
                for r in &known_rels {
                    if prefix.is_empty() || r.starts_with(&prefix) {
                        seeds.insert(r.clone());
                    }
                }
                add_enclosing_conftests(root, Path::new(&rel), &known_rels, &mut seeds);
            } else if known_rels.contains(&rel) {
                seeds.insert(rel.clone());
                let dir_rel = Path::new(&rel).parent().unwrap_or(Path::new(""));
                add_enclosing_conftests(root, dir_rel, &known_rels, &mut seeds);
            } else if let Some(rels) = mod_to_rels.get(base) {
                for r in rels {
                    seeds.insert(r.clone());
                    let dir_rel = Path::new(r).parent().unwrap_or(Path::new(""));
                    add_enclosing_conftests(root, dir_rel, &known_rels, &mut seeds);
                }
            }
        }
        if seeds.is_empty() {
            seeds.extend(known_rels.iter().cloned());
        }
    }

    let mut fan_in: BTreeMap<String, usize> = BTreeMap::new();
    let mut plugin_ext: BTreeSet<String> = BTreeSet::new();
    for raw_plugin in extra_plugin_mods {
        let mod_path = raw_plugin.split(':').next().unwrap_or(raw_plugin).trim();
        if mod_path.is_empty() {
            continue;
        }
        let mut matched_first_party = false;
        let mut prefix = String::new();
        for part in mod_path.split('.').filter(|s| !s.is_empty()) {
            if !prefix.is_empty() {
                prefix.push('.');
            }
            prefix.push_str(part);
            if let Some(rels) = mod_to_rels.get(&prefix) {
                matched_first_party = true;
                for r in rels {
                    seeds.insert(r.clone());
                }
            }
        }
        if !matched_first_party {
            let top = mod_path.split('.').next().unwrap_or(mod_path).trim();
            if !top.is_empty() && !first_party_tops.contains(top) {
                plugin_ext.insert(top.to_string());
                if mod_path != top {
                    plugin_ext.insert(mod_path.to_string());
                }
            }
        }
    }
    for m in plugin_ext {
        *fan_in.entry(m).or_insert(0) += 1;
    }

    if full_suite {
        let seed_vec: Vec<String> = seeds.into_iter().collect();
        let nodes: Vec<DepGraphNode> = seed_vec
            .par_iter()
            .filter_map(|rel| {
                cached_nodes
                    .get(rel)
                    .cloned()
                    .or_else(|| parse_dep_node(root, rel, &source_roots, profile))
            })
            .collect();
        for node in &nodes {
            let _ = record_node_external_imports(
                node,
                &mod_to_rels,
                &known_rels,
                &first_party_tops,
                &mut fan_in,
            );
        }
        return fan_in;
    }

    let mut frontier: Vec<String> = Vec::new();
    let mut visited: FxHashSet<String> = FxHashSet::default();
    for s in seeds {
        if visited.insert(s.clone()) {
            frontier.push(s);
        }
    }
    while !frontier.is_empty() {
        let parsed_nodes: Vec<DepGraphNode> = frontier
            .par_iter()
            .filter_map(|rel| match cached_nodes.get(rel) {
                Some(cached) => Some(cached.clone()),
                None => parse_dep_node(root, rel, &source_roots, profile),
            })
            .collect();
        let mut next_frontier = Vec::new();
        for node in &parsed_nodes {
            let next_rels = record_node_external_imports(
                node,
                &mod_to_rels,
                &known_rels,
                &first_party_tops,
                &mut fan_in,
            );
            for next in next_rels {
                if visited.insert(next.clone()) {
                    next_frontier.push(next);
                }
            }
        }
        frontier = next_frontier;
    }

    fan_in
}

/// Return active `[pytest11]` and explicit `-p` plugin module paths for target scoping.
pub fn active_pytest11_plugin_modules(
    root: &Path,
    python: Option<&Path>,
    cli_plugins: &[String],
    disable_autoload: bool,
) -> Vec<String> {
    let mut disabled_variants: BTreeSet<String> = BTreeSet::new();
    let mut active_mods: BTreeSet<String> = BTreeSet::new();
    for raw in cli_plugins {
        let trimmed = raw.trim();
        if let Some(rest) = trimmed.strip_prefix("no:") {
            disabled_variants.extend(super::plugin_key_variants(rest, ""));
        } else if !trimmed.is_empty() && !super::is_denylisted_pytest11(trimmed, trimmed) {
            let mod_path = trimmed.split(':').next().unwrap_or(trimmed).trim();
            if !mod_path.is_empty() {
                active_mods.insert(mod_path.to_string());
            }
        }
    }
    if !disable_autoload {
        let (plugins, _) = super::discover_pytest11_plugins(root, python);
        for p in plugins {
            if super::is_denylisted_pytest11(&p.name, &p.entry_point) {
                continue;
            }
            let variants = super::plugin_key_variants(&p.name, &p.entry_point);
            if variants.iter().any(|v| disabled_variants.contains(v)) {
                continue;
            }
            let mod_path = p.entry_point.split(':').next().unwrap_or("").trim();
            if !mod_path.is_empty() {
                active_mods.insert(mod_path.to_string());
            }
        }
    }
    active_mods.into_iter().collect()
}

fn cached_native_ext_tops(root: &Path, python: Option<&Path>) -> BTreeSet<String> {
    let (roots, _) = super::resolve_python_env_roots(root, python);
    if roots.is_empty() {
        return BTreeSet::new();
    }
    let known_ver = resolve_known_target_python_version(root, python);
    let fp = dist_info_fingerprint(&roots).to_hex().to_string();
    let root_key: Vec<PathBuf> = roots.iter().map(|r| r.path.clone()).collect();
    let cache_key = (fp, root_key, known_ver);
    type TopsCache = Mutex<
        Option<(
            (String, Vec<PathBuf>, Option<PythonVersion>),
            BTreeSet<String>,
        )>,
    >;
    static CACHE: OnceLock<TopsCache> = OnceLock::new();
    let lock = CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = lock.lock()
        && let Some((ref k, ref cached)) = *guard
        && *k == cache_key
    {
        return cached.clone();
    }
    let exts = match known_ver {
        Some(py_ver) => native_extensions_for(
            &roots,
            PythonBuild {
                version: py_ver,
                free_threaded: None,
            },
        ),
        None => native_extensions(&roots),
    };
    let tops: BTreeSet<String> = exts
        .into_iter()
        .filter_map(|ext| {
            ext.module
                .split('.')
                .next()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        })
        .collect();
    if let Ok(mut guard) = lock.lock() {
        *guard = Some((cache_key, tops.clone()));
    }
    tops
}

/// Discover safe third-party non-covered C-extension top-level packages imported by the
/// target closure, ranked by descending fan-in (capped at 32).
pub fn compute_prewarm_cexts_scoped(
    root: &Path,
    python: Option<&Path>,
    targets: &[String],
    cov_sources: &[String],
    extra_plugin_mods: &[String],
) -> Vec<String> {
    let native_ext_tops = cached_native_ext_tops(root, python);
    if native_ext_tops.is_empty() {
        return Vec::new();
    }
    let ext_fan_in =
        collect_target_scoped_external_imports(root, python, targets, extra_plugin_mods);
    compute_prewarm_cexts_from_fan_in(root, python, cov_sources, &ext_fan_in)
}

pub(crate) fn compute_prewarm_cexts_from_fan_in(
    root: &Path,
    python: Option<&Path>,
    cov_sources: &[String],
    ext_fan_in: &BTreeMap<String, usize>,
) -> Vec<String> {
    let native_ext_tops = cached_native_ext_tops(root, python);
    if native_ext_tops.is_empty() || ext_fan_in.is_empty() {
        return Vec::new();
    }
    let first_party = collect_first_party_top_names(root);
    let cov_excluded = extract_cov_source_top_names(root, cov_sources);

    let mut scores: BTreeMap<String, usize> = BTreeMap::new();
    for top in &native_ext_tops {
        if let Some(&count) = ext_fan_in.get(top) {
            *scores.entry(top.clone()).or_insert(0) += count;
        }
    }
    for (wrapper, companions) in PREWARM_CEXT_COMPANIONS {
        if let Some(&w_count) = ext_fan_in.get(*wrapper) {
            for comp in *companions {
                if native_ext_tops.contains(*comp) {
                    let entry = scores.entry((*comp).to_string()).or_insert(0);
                    *entry = (*entry).max(w_count);
                }
            }
        }
    }

    let mut ranked: Vec<(String, usize)> = scores
        .into_iter()
        .filter(|(name, _)| {
            is_valid_prewarm_ident(name)
                && !first_party.contains(name)
                && !cov_excluded.contains(name)
                && !PREWARM_CEXT_DENYLIST.contains(&name.as_str())
        })
        .collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    ranked.into_iter().take(32).map(|(name, _)| name).collect()
}

/// Discover safe third-party C-extension top-level packages imported by the repository
/// so the host can pre-import them once before forking parallel workers.
pub fn compute_prewarm_cexts(root: &Path, python: Option<&Path>) -> Vec<String> {
    compute_prewarm_cexts_scoped(root, python, &[], &[], &[])
}
