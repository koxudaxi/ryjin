//! Cross-file static affected-test selection engine powered by `heki_ast` & `heki_semantic`
//! with an incremental `(mtime_ns, size)` disk cache (`.ryjin_cache/dep_graph_v3.json`).

#[path = "affected_graph.rs"]
mod affected_graph;
#[path = "affected_hints.rs"]
mod affected_hints;

use crate::collector::read_norecursedirs;
use crate::semantic_hazards::{
    FileFixtureUsage, ModuleHazardFlags, analyze_module_hazards, conftest_fixture_fps,
    extract_file_fixture_usage, resolve_target_runtime_profile,
};
use affected_graph::{
    build_conftest_autouse_fps, build_reverse_deps, compute_conftest_module_init_fp,
    compute_prev_baselines, expand_affected_bfs, extract_package_reexports, load_dep_baseline,
    save_dep_baseline,
};
use affected_hints::{
    CachedLoadHint, CachedLoadKind, effective_test_files, extract_load_hints, hint_matches_data_rel,
};
use anyhow::Result;
use globset::{Glob, GlobBuilder, GlobSet, GlobSetBuilder};
use heki_ast::{LineIndex, parse_module, read_source};
use heki_env::RuntimeProfile;
use heki_env::project_layout::{detect_project_source_roots, module_of_path};
use heki_semantic::{ModuleIdentity, analyze_module_as};
use ignore::WalkBuilder;
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Instant, UNIX_EPOCH};

const PYTEST_CONFIG_FILENAMES: &[&str] = &[
    "pytest.toml",
    ".pytest.toml",
    "pyproject.toml",
    "pytest.ini",
    ".pytest.ini",
    "tox.ini",
    "setup.cfg",
];

const LOCKFILE_NAMES: &[&str] = &[
    "uv.lock",
    "poetry.lock",
    "pdm.lock",
    "Pipfile.lock",
    "Pipfile",
];

const NATIVE_EXT_SUFFIXES: &[&str] = &[
    ".pyi", ".rs", ".c", ".cpp", ".cxx", ".h", ".hpp", ".pyx", ".pxd",
];

#[derive(Debug, Clone, Default)]
struct AffectedToolConfig {
    ignore: GlobSet,
    always_run_on: GlobSet,
}

fn build_affected_globset(patterns: &[String]) -> GlobSet {
    let mut b = GlobSetBuilder::new();
    for raw in patterns {
        let pat = raw.trim().replace('\\', "/");
        if pat.is_empty() {
            continue;
        }
        if let Ok(g) = GlobBuilder::new(&pat).literal_separator(false).build() {
            b.add(g);
        } else if let Ok(g) = Glob::new(&pat) {
            b.add(g);
        }
        if !pat.contains('/')
            && let Ok(g) = Glob::new(&format!("**/{pat}"))
        {
            b.add(g);
        }
    }
    b.build().unwrap_or_default()
}

fn read_affected_tool_config(root: &Path) -> AffectedToolConfig {
    let Ok(txt) = std::fs::read_to_string(root.join("pyproject.toml")) else {
        return AffectedToolConfig::default();
    };
    let Ok(doc) = toml::from_str::<toml::Table>(&txt) else {
        return AffectedToolConfig::default();
    };
    let Some(aff) = doc
        .get("tool")
        .and_then(|v| v.get("ryjin"))
        .and_then(|v| v.get("affected"))
        .and_then(toml::Value::as_table)
    else {
        return AffectedToolConfig::default();
    };
    let read_list = |key: &str| -> Vec<String> {
        aff.get(key)
            .and_then(toml::Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::trim))
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };
    AffectedToolConfig {
        ignore: build_affected_globset(&read_list("ignore")),
        always_run_on: build_affected_globset(&read_list("always_run_on")),
    }
}

fn is_cache_or_bytecode_rel(rel: &str) -> bool {
    rel.split('/').any(|part| {
        matches!(
            part,
            ".ryjin_cache" | "__pycache__" | ".pytest_cache" | ".mypy_cache" | ".ruff_cache"
        )
    }) || rel.ends_with(".pyc")
        || rel.ends_with(".pyo")
        || rel.ends_with(".pyd")
}

fn is_lockfile_or_native_rel(rel: &str) -> bool {
    let fname = rel.rsplit('/').next().unwrap_or(rel);
    if LOCKFILE_NAMES.contains(&fname)
        || (fname.starts_with("requirements") && fname.ends_with(".txt"))
    {
        return true;
    }
    let lower = rel.to_ascii_lowercase();
    NATIVE_EXT_SUFFIXES.iter().any(|ext| lower.ends_with(ext))
}

fn is_known_non_runtime_meta_rel(root: &Path, rel: &str) -> bool {
    let fname = rel.rsplit('/').next().unwrap_or(rel);
    let lower_rel = rel.to_ascii_lowercase();
    if lower_rel.ends_with(".md") || lower_rel.ends_with(".rst") {
        return true;
    }
    if rel == ".github" || rel.starts_with(".github/") || fname == ".gitignore" {
        return true;
    }
    if fname.starts_with("LICENSE") || fname.starts_with("CHANGELOG") {
        return true;
    }
    if (rel == "docs" || rel.starts_with("docs/"))
        && !root.join("docs").join("__init__.py").is_file()
    {
        return true;
    }
    false
}

fn find_enclosing_package_init(root: &Path, rel_posix: &str) -> Option<String> {
    if rel_posix.starts_with("tests/") || rel_posix.starts_with("testing/") {
        return None;
    }
    let mut cur = Path::new(rel_posix).parent();
    while let Some(dir) = cur {
        if dir.as_os_str().is_empty() {
            break;
        }
        let init_rel = dir.join("__init__.py");
        if root.join(&init_rel).is_file() {
            return Some(init_rel.to_string_lossy().replace('\\', "/"));
        }
        cur = dir.parent();
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AffectedPathKind {
    Ignore,
    ForceFullSuite,
    PythonFile,
    PackageResource { init_rel: String },
}

fn classify_changed_path(
    root: &Path,
    rel: &str,
    explicit_config: Option<&Path>,
    tool_cfg: &AffectedToolConfig,
) -> AffectedPathKind {
    let rel = rel.trim_start_matches("./");
    if rel.is_empty() || is_cache_or_bytecode_rel(rel) {
        return AffectedPathKind::Ignore;
    }
    let fname = rel.rsplit('/').next().unwrap_or(rel);
    if tool_cfg.always_run_on.is_match(rel) || tool_cfg.always_run_on.is_match(fname) {
        return AffectedPathKind::ForceFullSuite;
    }
    if is_config_or_root_conftest_rel(rel)
        || matches_explicit_config(root, rel, explicit_config)
        || is_lockfile_or_native_rel(rel)
    {
        return AffectedPathKind::ForceFullSuite;
    }
    if tool_cfg.ignore.is_match(rel)
        || tool_cfg.ignore.is_match(fname)
        || is_known_non_runtime_meta_rel(root, rel)
    {
        return AffectedPathKind::Ignore;
    }
    if rel.ends_with(".py") {
        if !root.join(rel).is_file() {
            return AffectedPathKind::ForceFullSuite;
        }
        return AffectedPathKind::PythonFile;
    }
    if let Some(init_rel) = find_enclosing_package_init(root, rel) {
        return AffectedPathKind::PackageResource { init_rel };
    }
    AffectedPathKind::ForceFullSuite
}

fn package_init_has_test_coverage(root: &Path, init_rel: &str) -> bool {
    let dyn_reach = crate::coverage::load_dyn_reach(root);
    if dyn_reach.get(init_rel).is_some_and(|v| !v.is_empty()) {
        return true;
    }
    compute_affected_tests(root, &[PathBuf::from(init_rel)])
        .ok()
        .is_some_and(|aff| !aff.fallback_full_suite && !aff.affected_test_files.is_empty())
}

#[derive(Debug, Clone)]
pub struct GitDiffOutcome {
    pub changed_files: Vec<PathBuf>,
    pub force_full_suite: bool,
    pub git_available: bool,
}

pub fn is_config_or_root_conftest_rel(rel_posix: &str) -> bool {
    if rel_posix == "conftest.py" {
        return true;
    }
    let file_name = rel_posix.rsplit('/').next().unwrap_or(rel_posix);
    PYTEST_CONFIG_FILENAMES.contains(&file_name)
        || file_name == ".env"
        || file_name.starts_with(".env.")
}

fn to_rel_posix(root: &Path, path: &Path) -> String {
    if path.is_absolute() {
        path.strip_prefix(root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/")
    } else {
        path.to_string_lossy().replace('\\', "/")
    }
}

fn matches_explicit_config(root: &Path, rel_posix: &str, explicit_cfg: Option<&Path>) -> bool {
    let Some(cf) = explicit_cfg else {
        return false;
    };
    let abs_cf = if cf.is_absolute() {
        std::path::absolute(cf).unwrap_or_else(|_| cf.to_path_buf())
    } else {
        std::path::absolute(root.join(cf)).unwrap_or_else(|_| root.join(cf))
    };
    let abs_rel =
        std::path::absolute(root.join(rel_posix)).unwrap_or_else(|_| root.join(rel_posix));
    abs_cf == abs_rel
        || std::fs::canonicalize(&abs_cf)
            .ok()
            .zip(std::fs::canonicalize(&abs_rel).ok())
            .is_some_and(|(a, b)| a == b)
}

pub fn requires_full_suite_fallback(root: &Path, changed_paths: &[PathBuf]) -> bool {
    requires_full_suite_fallback_with_cfg(root, changed_paths, None)
}

pub fn requires_full_suite_fallback_with_cfg(
    root: &Path,
    changed_paths: &[PathBuf],
    explicit_config: Option<&Path>,
) -> bool {
    let tool_cfg = read_affected_tool_config(root);
    for cpath in changed_paths {
        let rel = to_rel_posix(root, cpath);
        match classify_changed_path(root, &rel, explicit_config, &tool_cfg) {
            AffectedPathKind::ForceFullSuite => return true,
            AffectedPathKind::PackageResource { init_rel } => {
                if !package_init_has_test_coverage(root, &init_rel) {
                    return true;
                }
            }
            AffectedPathKind::Ignore | AffectedPathKind::PythonFile => {}
        }
    }
    false
}

pub fn is_git_revision(root: &Path, token: &str) -> bool {
    if token.is_empty() {
        return false;
    }
    if root.join(token).exists() || Path::new(token).exists() {
        return false;
    }
    let lower = token.to_ascii_lowercase();
    if [".py", ".toml", ".ini", ".cfg", ".json", ".yaml", ".yml"]
        .iter()
        .any(|ext| lower.ends_with(ext))
    {
        return false;
    }
    let rev = format!("{token}^{{commit}}");
    Command::new("git")
        .args(["rev-parse", "--verify", "--quiet", &rev])
        .current_dir(root)
        .output()
        .is_ok_and(|out| out.status.success())
}

fn run_git_nul_list(root: &Path, args: &[&str]) -> Option<Vec<String>> {
    let out = Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let entries = out
        .stdout
        .split(|&b| b == 0)
        .filter(|slice| !slice.is_empty())
        .map(|slice| String::from_utf8_lossy(slice).replace('\\', "/"))
        .collect();
    Some(entries)
}

pub fn collect_git_affected_files(root: &Path, base_ref: Option<&str>) -> GitDiffOutcome {
    collect_git_affected_files_with_cfg(root, base_ref, None)
}

pub fn collect_git_affected_files_with_cfg(
    root: &Path,
    base_ref: Option<&str>,
    explicit_config: Option<&Path>,
) -> GitDiffOutcome {
    let inside = Command::new("git")
        .args(["rev-parse", "--is-inside-work-tree"])
        .current_dir(root)
        .output()
        .is_ok_and(|out| out.status.success());
    if !inside {
        return GitDiffOutcome {
            changed_files: Vec::new(),
            force_full_suite: true,
            git_available: false,
        };
    }

    let mut raw_paths: BTreeSet<String> = BTreeSet::new();
    if let Some(r) = base_ref {
        let range_triple = format!("{r}...HEAD");
        if let Some(items) = run_git_nul_list(root, &["diff", "--name-only", "-z", &range_triple]) {
            raw_paths.extend(items);
        } else if let Some(items) =
            run_git_nul_list(root, &["diff", "--name-only", "-z", r, "HEAD"])
        {
            raw_paths.extend(items);
        }
        if let Some(items) = run_git_nul_list(root, &["diff", "--name-only", "-z", r]) {
            raw_paths.extend(items);
        }
    } else {
        if let Some(items) = run_git_nul_list(root, &["diff", "--name-only", "-z", "HEAD"]) {
            raw_paths.extend(items);
        } else if let Some(items) = run_git_nul_list(root, &["diff", "--name-only", "-z"]) {
            raw_paths.extend(items);
        }
        if let Some(items) = run_git_nul_list(root, &["diff", "--name-only", "--cached", "-z"]) {
            raw_paths.extend(items);
        }
    }
    if let Some(items) =
        run_git_nul_list(root, &["ls-files", "--others", "--exclude-standard", "-z"])
    {
        raw_paths.extend(items);
    }

    let tool_cfg = read_affected_tool_config(root);
    let mut changed_set: BTreeSet<PathBuf> = BTreeSet::new();
    let mut force_full_suite = false;
    for rel in raw_paths {
        match classify_changed_path(root, &rel, explicit_config, &tool_cfg) {
            AffectedPathKind::Ignore => {}
            AffectedPathKind::ForceFullSuite => {
                force_full_suite = true;
                changed_set.insert(PathBuf::from(&rel));
            }
            AffectedPathKind::PythonFile => {
                changed_set.insert(PathBuf::from(&rel));
            }
            AffectedPathKind::PackageResource { init_rel } => {
                changed_set.insert(PathBuf::from(&init_rel));
                changed_set.insert(PathBuf::from(&rel));
                if !package_init_has_test_coverage(root, &init_rel) {
                    force_full_suite = true;
                }
            }
        }
    }

    GitDiffOutcome {
        changed_files: changed_set.into_iter().collect(),
        force_full_suite,
        git_available: true,
    }
}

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
pub(crate) struct ModuleNode {
    pub(crate) module_name: String,
    pub(crate) rel_path: String,
    pub(crate) mtime_ns: u128,
    pub(crate) size: u64,
    pub(crate) is_package: bool,
    pub(crate) is_test_file: bool,
    pub(crate) is_conftest: bool,
    pub(crate) conftest_dir: Option<String>,
    pub(crate) runtime_imports: Vec<RawImport>,
    #[serde(default)]
    pub(crate) load_hints: Vec<CachedLoadHint>,
    #[serde(default)]
    pub(crate) content_hash: String,
    #[serde(default)]
    pub(crate) module_init_fp: String,
    #[serde(default)]
    pub(crate) all_is_open: bool,
    #[serde(default)]
    pub(crate) has_import_side_effects: bool,
    #[serde(default)]
    pub(crate) reexports: BTreeMap<String, String>,
    #[serde(default)]
    pub(crate) fixture_usage: FileFixtureUsage,
    #[serde(default)]
    pub(crate) conftest_fixture_fps: BTreeMap<String, String>,
    #[serde(default)]
    pub(crate) conftest_autouse_fps: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RawImport {
    pub(crate) module: Option<String>,
    pub(crate) imported_name: String,
    pub(crate) level: u32,
    pub(crate) is_from: bool,
    #[serde(default)]
    pub(crate) in_type_checking: bool,
    #[serde(default)]
    pub(crate) prunable_tc: bool,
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

pub fn unlink_stale_pyc_for_file(py_path: &Path) {
    if py_path.extension().and_then(|e| e.to_str()) != Some("py") {
        return;
    }
    let Some(stem) = py_path.file_stem().and_then(|s| s.to_str()) else {
        return;
    };
    let Some(parent) = py_path.parent() else {
        return;
    };
    let pycache = parent.join("__pycache__");
    let prefix = format!("{stem}.");
    if let Ok(entries) = std::fs::read_dir(pycache) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if let Some(s) = name.to_str()
                && s.starts_with(&prefix)
                && s.ends_with(".pyc")
            {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

pub fn unlink_stale_pycs_for_paths(root: &Path, paths: &[PathBuf]) {
    for p in paths {
        let abs = if p.is_absolute() {
            p.clone()
        } else {
            root.join(p)
        };
        unlink_stale_pyc_for_file(&abs);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DepGraphCache {
    python_files: Vec<String>,
    #[serde(default)]
    testpaths: Option<Vec<String>>,
    #[serde(default)]
    norecursedirs: Vec<String>,
    #[serde(default)]
    doctest_modules: bool,
    #[serde(default)]
    source_roots: Vec<String>,
    nodes: Vec<ModuleNode>,
}

pub(crate) fn rel_in_testpaths(rel_posix: &str, testpaths: Option<&[String]>) -> bool {
    let Some(tps) = testpaths.filter(|s| !s.is_empty()) else {
        return true;
    };
    tps.iter().any(|raw| {
        let tp = raw.trim().trim_start_matches("./").trim_end_matches('/');
        tp.is_empty() || tp == "." || rel_posix == tp || rel_posix.starts_with(&format!("{tp}/"))
    })
}

pub(crate) fn is_explicit_testpath_file(rel_posix: &str, testpaths: Option<&[String]>) -> bool {
    testpaths.is_some_and(|tps| {
        tps.iter().any(|raw| {
            let tp = raw.trim().trim_start_matches("./").trim_end_matches('/');
            tp == rel_posix
        })
    })
}

pub fn compute_affected_tests(root: &Path, changed_paths: &[PathBuf]) -> Result<AffectedSummary> {
    let settings =
        crate::pytest_config::resolve_active_settings_with_env(root, None, &[], None, true, &[]);
    compute_affected_tests_scoped(
        root,
        changed_paths,
        Some(&settings.python_files),
        settings.testpaths.as_deref(),
        settings.doctest_modules,
        Some(&settings.norecursedirs_patterns),
    )
}

pub fn compute_affected_tests_with_patterns(
    root: &Path,
    changed_paths: &[PathBuf],
    python_files: Option<&[String]>,
    testpaths: Option<&[String]>,
) -> Result<AffectedSummary> {
    compute_affected_tests_scoped(root, changed_paths, python_files, testpaths, false, None)
}

pub fn compute_affected_tests_scoped(
    root: &Path,
    changed_paths: &[PathBuf],
    python_files: Option<&[String]>,
    testpaths: Option<&[String]>,
    doctest_modules: bool,
    norecursedirs_override: Option<&[String]>,
) -> Result<AffectedSummary> {
    let t0 = Instant::now();
    unlink_stale_pycs_for_paths(root, changed_paths);
    let norec_key: Vec<String> = norecursedirs_override
        .map(|s| s.to_vec())
        .unwrap_or_default();
    let py_files = discover_all_project_python_files_with_norecurse(root, norecursedirs_override);
    let py_pats: Vec<String> = match python_files {
        Some(pats) => pats.to_vec(),
        None => crate::lastfailed::read_active_python_files(root)
            .unwrap_or_else(|| vec!["test_*.py".into(), "*_test.py".into()]),
    };
    let tp_owned: Option<Vec<String>> = testpaths.filter(|v| !v.is_empty()).map(|v| v.to_vec());
    let profile = resolve_target_runtime_profile(root, None);
    let source_roots = detect_project_source_roots(root);
    let test_files = effective_test_files(root, Some(&py_pats), tp_owned.as_deref());

    let changed_rel_set: FxHashSet<String> = changed_paths
        .iter()
        .map(|p| to_rel_posix(root, p).trim_start_matches("./").to_string())
        .collect();

    let cache_path = root.join(".ryjin_cache").join("dep_graph_v3.json");
    let cached_map: FxHashMap<String, ModuleNode> = std::fs::read(&cache_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<DepGraphCache>(&bytes).ok())
        .filter(|c| {
            c.python_files == py_pats
                && c.testpaths == tp_owned
                && c.norecursedirs == norec_key
                && c.doctest_modules == doctest_modules
                && c.source_roots == source_roots
        })
        .map(|c| {
            c.nodes
                .into_iter()
                .map(|n| (n.rel_path.clone(), n))
                .collect()
        })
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
            let force_reparse = changed_rel_set.contains(&rel_path);
            if let Some(existing) = cached_map.get(&rel_path) {
                if !force_reparse && existing.mtime_ns == mtime_ns && existing.size == size {
                    return Some((existing.clone(), true));
                }
                unlink_stale_pyc_for_file(path);
            }
            parse_module_node(
                path,
                rel_path,
                mtime_ns,
                size,
                profile,
                &source_roots,
                &test_files,
                tp_owned.as_deref(),
                doctest_modules,
            )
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

    let mut baseline_store = load_dep_baseline(root);
    let (prev_baselines, baseline_dirty) =
        compute_prev_baselines(&nodes, &cached_map, &mut baseline_store);

    if reparsed_files > 0 {
        let _ = crate::cache_dir::ensure_ryjin_cache_dir(root);
        if let Ok(encoded) = serde_json::to_vec(&DepGraphCache {
            python_files: py_pats.clone(),
            testpaths: tp_owned.clone(),
            norecursedirs: norec_key,
            doctest_modules,
            source_roots: source_roots.clone(),
            nodes: nodes.clone(),
        }) {
            let _ = std::fs::write(&cache_path, encoded);
        }
    }
    if baseline_dirty {
        save_dep_baseline(root, &baseline_store);
    }

    let mut mod_to_idx: FxHashMap<String, usize> = FxHashMap::default();
    let mut path_to_idx: FxHashMap<String, usize> = FxHashMap::default();
    for (idx, node) in nodes.iter().enumerate() {
        mod_to_idx.insert(node.module_name.clone(), idx);
        path_to_idx.insert(node.rel_path.clone(), idx);
    }
    for (idx, node) in nodes.iter().enumerate() {
        for alias in crate::prefetch::all_module_names_for_rel_path(&node.rel_path, &source_roots) {
            mod_to_idx.entry(alias).or_insert(idx);
        }
    }

    let mut queue = VecDeque::new();
    let mut visited: FxHashSet<usize> = FxHashSet::default();
    let mut directly_changed_indices: FxHashSet<usize> = FxHashSet::default();
    let mut changed_modules = Vec::new();
    let mut unindexed_change = false;
    let mut has_package_resource = false;
    let mut static_data_matched = false;
    let mut selected_set: FxHashSet<String> = FxHashSet::default();
    let mut dynamic_edges_used = 0usize;
    let dyn_reach = crate::coverage::load_dyn_reach(root);
    let tool_cfg = read_affected_tool_config(root);
    let union_dyn_tests = |key: &str, sel: &mut FxHashSet<String>, dyn_used: &mut usize| -> bool {
        let Some(tests) = dyn_reach.get(key) else {
            return false;
        };
        let mut matched_valid = false;
        for raw_t in tests {
            let t = raw_t
                .replace('\\', "/")
                .trim_start_matches("./")
                .to_string();
            let valid = path_to_idx
                .get(&t)
                .is_some_and(|&tidx| nodes[tidx].is_test_file)
                || (root.join(&t).is_file() && is_explicit_testpath_file(&t, tp_owned.as_deref()));
            if valid {
                matched_valid = true;
                if sel.insert(t) {
                    *dyn_used += 1;
                }
            }
        }
        matched_valid
    };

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
        let rel = rel.trim_start_matches("./").to_string();
        if let Some(&idx) = path_to_idx.get(&rel) {
            directly_changed_indices.insert(idx);
            if visited.insert(idx) {
                changed_modules.push(nodes[idx].module_name.clone());
                queue.push_back(idx);
            }
            continue;
        }
        // Check static load_hints (`open`, `Path`, `importlib.resources`, `FileRelativePath`) and dynamic reachability.
        let mut matched_hint_owners = false;
        if !rel.ends_with(".py") {
            let fname = rel.rsplit('/').next().unwrap_or(&rel);
            let is_hard_fallback = tool_cfg.always_run_on.is_match(&rel)
                || tool_cfg.always_run_on.is_match(fname)
                || is_config_or_root_conftest_rel(&rel)
                || is_lockfile_or_native_rel(&rel);
            let is_ignored = tool_cfg.ignore.is_match(&rel)
                || tool_cfg.ignore.is_match(fname)
                || is_known_non_runtime_meta_rel(root, &rel);
            if !is_hard_fallback && !is_ignored {
                for (idx, n) in nodes.iter().enumerate() {
                    if n.load_hints.iter().any(|h| {
                        matches!(
                            h.kind,
                            CachedLoadKind::File
                                | CachedLoadKind::Resource
                                | CachedLoadKind::FileRelativePath
                        ) && hint_matches_data_rel(root, h, &rel, &n.rel_path)
                    }) {
                        matched_hint_owners = true;
                        static_data_matched = true;
                        if visited.insert(idx) {
                            changed_modules.push(n.module_name.clone());
                            queue.push_back(idx);
                        }
                    }
                }
                if union_dyn_tests(&rel, &mut selected_set, &mut dynamic_edges_used) {
                    matched_hint_owners = true;
                    has_package_resource = true;
                }
            }
        }
        if matched_hint_owners {
            continue;
        }
        match classify_changed_path(root, &rel, None, &tool_cfg) {
            AffectedPathKind::Ignore => {}
            AffectedPathKind::PackageResource { init_rel } => {
                // Soundness: an unreferenced non-Python file with neither static load_hints nor
                // dynamic reachability must fall back to the full suite.
                if dyn_reach.get(&rel).is_none_or(Vec::is_empty) {
                    unindexed_change = true;
                } else {
                    has_package_resource = true;
                    if let Some(&idx) = path_to_idx.get(&init_rel) {
                        directly_changed_indices.insert(idx);
                        if visited.insert(idx) {
                            changed_modules.push(nodes[idx].module_name.clone());
                            queue.push_back(idx);
                        }
                    }
                }
            }
            AffectedPathKind::ForceFullSuite | AffectedPathKind::PythonFile => {
                unindexed_change = true;
            }
        }
    }

    let _ = static_data_matched;

    let reverse_deps = build_reverse_deps(
        &nodes,
        &mod_to_idx,
        &directly_changed_indices,
        &prev_baselines,
    );

    let mut fallback_full_suite = parse_failures > 0 || unindexed_change;
    let affected_test_files = if fallback_full_suite {
        let mut all_tests: Vec<String> = nodes
            .iter()
            .filter(|n| n.is_test_file)
            .map(|n| n.rel_path.clone())
            .collect();
        all_tests.sort();
        all_tests
    } else {
        visited = expand_affected_bfs(
            &nodes,
            &reverse_deps,
            visited,
            queue,
            &directly_changed_indices,
            &prev_baselines,
        );

        for &idx in &visited {
            let n = &nodes[idx];
            if n.is_test_file {
                selected_set.insert(n.rel_path.clone());
            }
            // Union dynamic subprocess reachability edges (`.marshal` spool) for scripts / CLI modules.
            let _ = union_dyn_tests(&n.rel_path, &mut selected_set, &mut dynamic_edges_used);
        }

        if has_package_resource && selected_set.is_empty() {
            fallback_full_suite = true;
            let mut all_tests: Vec<String> = nodes
                .iter()
                .filter(|n| n.is_test_file)
                .map(|n| n.rel_path.clone())
                .collect();
            all_tests.sort();
            all_tests
        } else {
            let mut selected: Vec<String> = selected_set.into_iter().collect();
            selected.sort();
            selected
        }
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

fn should_skip_dir(root: &Path, name: &str, rel_str: &str) -> bool {
    if name == "docs" && root.join("docs").join("__init__.py").is_file() {
        return false;
    }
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
    discover_all_project_python_files_with_norecurse(root, None)
}

pub fn discover_all_project_python_files_with_norecurse(
    root: &Path,
    norecursedirs_override: Option<&[String]>,
) -> Vec<PathBuf> {
    let norecurse = match norecursedirs_override {
        Some(pats) => crate::collector::build_norecursedirs_globset(pats),
        None => read_norecursedirs(root),
    };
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
                && should_skip_dir(&root_clone, name.as_ref(), &rel_str)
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

#[allow(clippy::too_many_arguments)]
fn parse_module_node(
    path: &Path,
    rel_path: String,
    mtime_ns: u128,
    size: u64,
    profile: RuntimeProfile,
    source_roots: &[String],
    test_files: &heki_env::pytest_settings::TestFiles,
    testpaths: Option<&[String]>,
    doctest_modules: bool,
) -> Result<ModuleNode> {
    let (module_name, is_package) = module_of_path(&rel_path, source_roots)
        .unwrap_or_else(|| module_name_from_rel_path(&rel_path));
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let is_conftest = file_name == "conftest.py";
    let is_test_file = !is_conftest
        && (is_explicit_testpath_file(&rel_path, testpaths)
            || test_files.contains(&rel_path)
            || (rel_in_testpaths(&rel_path, testpaths)
                && doctest_modules
                && file_name != "setup.py"
                && file_name != "__main__.py"));
    let conftest_dir = is_conftest.then(|| {
        Path::new(&rel_path)
            .parent()
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default()
    });

    let source = read_source(path)?;
    let content_hash = blake3::hash(source.as_bytes()).to_hex().to_string();
    let parsed =
        parse_module(&source).map_err(|e| anyhow::anyhow!("parse error in {rel_path}: {e:?}"))?;
    let identity = ModuleIdentity {
        name: &module_name,
        is_package,
        root_is_package: false,
    };
    let sem = analyze_module_as(&parsed, &source, profile, Some(identity));
    let hazards = analyze_module_hazards(&parsed, &source, &sem);
    let load_hints = extract_load_hints(&sem, &parsed);
    let line_idx = LineIndex::from_source(&source);

    let fixture_usage = extract_file_fixture_usage(&parsed, &line_idx);
    let (conftest_fixture_fps_map, conftest_autouse_fps_map, module_init_fp) = if is_conftest {
        let all_fps = conftest_fixture_fps(&parsed, &source, &line_idx);
        let autouse_fps = build_conftest_autouse_fps(&fixture_usage, &all_fps);
        let init_fp = compute_conftest_module_init_fp(&parsed, &source, &line_idx);
        (all_fps, autouse_fps, init_fp)
    } else {
        (
            BTreeMap::new(),
            BTreeMap::new(),
            hazards.module_init_fp.clone(),
        )
    };
    let reexports = if is_package {
        extract_package_reexports(&parsed, &sem, &module_name)
    } else {
        BTreeMap::new()
    };

    let runtime_imports = sem
        .imports
        .iter()
        .filter(|imp| !sem.in_main_guard(imp.span.start))
        .map(|imp| {
            let prunable_tc =
                imp.in_type_checking && hazards.can_prune_type_checking_binding(&imp.bound_name);
            RawImport {
                module: imp.module.clone(),
                imported_name: imp.imported_name.clone(),
                level: imp.level,
                is_from: imp.is_from,
                in_type_checking: imp.in_type_checking,
                prunable_tc,
            }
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
        load_hints,
        content_hash,
        module_init_fp,
        all_is_open: hazards.all_is_open,
        has_import_side_effects: hazards
            .flags
            .contains(ModuleHazardFlags::HAS_IMPORT_SIDE_EFFECTS),
        reexports,
        fixture_usage,
        conftest_fixture_fps: conftest_fixture_fps_map,
        conftest_autouse_fps: conftest_autouse_fps_map,
    })
}

/// Collect static top-level and dotted module imports across the repository for
/// early negative filtering of confirmed single-phase C-extensions.
pub fn collect_static_imported_modules(root: &Path) -> Vec<String> {
    let mut out = BTreeSet::new();
    let cache_path = root.join(".ryjin_cache").join("dep_graph_v3.json");
    if let Ok(bytes) = std::fs::read(&cache_path)
        && let Ok(cache) = serde_json::from_slice::<DepGraphCache>(&bytes)
    {
        for node in &cache.nodes {
            for imp in &node.runtime_imports {
                if imp.level == 0 && !imp.in_type_checking {
                    if let Some(ref m) = imp.module {
                        out.insert(m.clone());
                        if let Some(top) = m.split('.').next() {
                            out.insert(top.to_string());
                        }
                    } else if !imp.imported_name.is_empty() {
                        out.insert(imp.imported_name.clone());
                        if let Some(top) = imp.imported_name.split('.').next() {
                            out.insert(top.to_string());
                        }
                    }
                }
            }
        }
        return out.into_iter().collect();
    }
    let profile = resolve_target_runtime_profile(root, None);
    let per_file: Vec<Vec<String>> = discover_all_project_python_files(root)
        .par_iter()
        .filter_map(|p| {
            let src = read_source(p).ok()?;
            let parsed = parse_module(&src).ok()?;
            let sem = analyze_module_as(&parsed, &src, profile, None);
            let mut mods = Vec::new();
            for imp in sem
                .imports
                .iter()
                .filter(|i| i.level == 0 && !i.in_type_checking)
            {
                if let Some(ref m) = imp.module {
                    mods.push(m.clone());
                    if let Some(top) = m.split('.').next() {
                        mods.push(top.to_string());
                    }
                } else {
                    mods.push(imp.imported_name.clone());
                    if let Some(top) = imp.imported_name.split('.').next() {
                        mods.push(top.to_string());
                    }
                }
            }
            Some(mods)
        })
        .collect();
    for mods in per_file {
        out.extend(mods);
    }
    out.into_iter().collect()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dotenv_files_trigger_full_suite_fallback() {
        assert!(is_config_or_root_conftest_rel(".env"));
        assert!(is_config_or_root_conftest_rel(".env.local"));
        assert!(is_config_or_root_conftest_rel("config/.env"));
        assert!(is_config_or_root_conftest_rel("config/.env.test"));
        assert!(!is_config_or_root_conftest_rel(".envrc"));
        assert!(!is_config_or_root_conftest_rel("src/app.py"));
    }

    #[test]
    fn unlink_stale_pycs_removes_only_target_module_bytecode() {
        let root = std::env::temp_dir().join(format!("ryjin_unlink_pyc_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let pycache = root.join("pkg").join("__pycache__");
        std::fs::create_dir_all(&pycache).unwrap();
        let target_py = root.join("pkg").join("mod.py");
        let target_pyc = pycache.join("mod.cpython-314.pyc");
        let target_opt_pyc = pycache.join("mod.cpython-314.opt-1.pyc");
        let sibling_pyc = pycache.join("other.cpython-314.pyc");
        let prefix_pyc = pycache.join("mod_extra.cpython-314.pyc");
        std::fs::write(&target_py, "x = 1\n").unwrap();
        for p in [&target_pyc, &target_opt_pyc, &sibling_pyc, &prefix_pyc] {
            std::fs::write(p, b"pyc").unwrap();
        }
        unlink_stale_pycs_for_paths(&root, &[PathBuf::from("pkg/mod.py")]);
        assert!(!target_pyc.exists());
        assert!(!target_opt_pyc.exists());
        assert!(sibling_pyc.exists());
        assert!(prefix_pyc.exists());
        let _ = std::fs::remove_dir_all(&root);
    }
}
