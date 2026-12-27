//! Best-effort background OS page-cache prefetch for cold runs and daemon startups.

use heki_ast::{parse_module, read_source};
use heki_env::environment::{
    Choices, LibraryTypesConfig, ModuleInit, NativeExtension, Process, Root, Selection,
    dist_info_fingerprint, native_extensions, select,
};
use heki_env::pytest_plugins::{loaded_pytest_plugins, pytest_entry_points};
use heki_env::{PythonVersion, RuntimeProfile};
use heki_semantic::analyze_module_as;
use rayon::prelude::*;
use serde_json::Value;
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

const MAX_FILES: usize = 4_096;
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_TOTAL_BYTES: u64 = 128 * 1024 * 1024;
const CHUNK_BYTES: usize = 64 * 1024;
const MAX_AST_SAMPLE: usize = 64;
const SKIP_DIRS: [&str; 12] = [
    ".git",
    ".venv",
    "venv",
    "env",
    "node_modules",
    "target",
    "dist",
    "build",
    ".ryjin_cache",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
];

pub struct PrefetchGuard {
    cancel: Arc<AtomicBool>,
}

impl Drop for PrefetchGuard {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

pub fn spawn_cold_page_cache_prefetch(
    root: &Path,
    python: Option<&Path>,
    targets: &[String],
) -> PrefetchGuard {
    let cancel = Arc::new(AtomicBool::new(false));
    let bg = Arc::clone(&cancel);
    let root_b = root.to_path_buf();
    let py_b = python.map(Path::to_path_buf);
    let t_b = targets.to_vec();
    let _ = std::thread::Builder::new()
        .name("ryjin-pyc-prefetch".into())
        .spawn(move || {
            let files = collect_candidates(&root_b, py_b.as_deref(), &t_b, &bg);
            if files.is_empty() || bg.load(Ordering::Relaxed) {
                return;
            }
            if let Ok(pool) = rayon::ThreadPoolBuilder::new().num_threads(4).build() {
                pool.install(|| read_with_budget(&files, &bg, MAX_FILE_BYTES, MAX_TOTAL_BYTES));
            }
        });
    PrefetchGuard { cancel }
}

fn push_ok(path: &Path, out: &mut Vec<PathBuf>) -> bool {
    if out.len() >= MAX_FILES {
        return false;
    }
    let ok = std::fs::metadata(path)
        .is_ok_and(|m| m.is_file() && m.len() > 0 && m.len() <= MAX_FILE_BYTES);
    if ok {
        out.push(path.to_path_buf());
    }
    ok
}

fn collect_pyc(pycache: &Path, stem: Option<&str>, cancel: &AtomicBool, out: &mut Vec<PathBuf>) {
    let prefix = stem.map(|s| format!("{s}."));
    let Ok(rd) = std::fs::read_dir(pycache) else {
        return;
    };
    for e in rd.flatten() {
        if cancel.load(Ordering::Relaxed) || out.len() >= MAX_FILES {
            break;
        }
        let name = e.file_name();
        let s = name.to_string_lossy();
        if s.ends_with(".pyc") && prefix.as_deref().is_none_or(|p| s.starts_with(p)) {
            push_ok(&e.path(), out);
        }
    }
}

fn walk_tree(
    mut stack: Vec<PathBuf>,
    include_py: bool,
    cancel: &AtomicBool,
    out: &mut Vec<PathBuf>,
    mut py_out: Option<&mut Vec<PathBuf>>,
) {
    while let Some(dir) = stack.pop() {
        if cancel.load(Ordering::Relaxed) || out.len() >= MAX_FILES {
            break;
        }
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in rd.flatten() {
            if cancel.load(Ordering::Relaxed) || out.len() >= MAX_FILES {
                break;
            }
            let p = e.path();
            let Ok(ft) = e.file_type() else { continue };
            let name = e.file_name();
            let ns = name.to_string_lossy();
            if ft.is_dir() {
                if ns == "__pycache__" {
                    collect_pyc(&p, None, cancel, out);
                } else if !include_py || !SKIP_DIRS.contains(&ns.as_ref()) {
                    stack.push(p);
                }
            } else if ft.is_file() {
                let ext = p.extension().and_then(|s| s.to_str());
                if ext == Some("pyc") && !include_py {
                    push_ok(&p, out);
                } else if ext == Some("py")
                    && include_py
                    && push_ok(&p, out)
                    && let Some(ref mut v) = py_out
                {
                    v.push(p);
                }
            }
        }
    }
}

fn collect_candidates(
    root: &Path,
    python: Option<&Path>,
    targets: &[String],
    cancel: &AtomicBool,
) -> Vec<PathBuf> {
    let (mut files, mut py_files, mut stack) = (Vec::new(), Vec::new(), Vec::new());
    if targets.is_empty() {
        stack.push(root.to_path_buf());
    } else {
        for raw in targets {
            let fp = raw.split_once("::").map_or(raw.as_str(), |(f, _)| f);
            let abs = if Path::new(fp).is_absolute() {
                PathBuf::from(fp)
            } else {
                root.join(fp)
            };
            if abs.is_dir() {
                stack.push(abs);
            } else if abs.is_file()
                && push_ok(&abs, &mut files)
                && abs.extension().and_then(|s| s.to_str()) == Some("py")
            {
                py_files.push(abs.clone());
                if let (Some(par), Some(stem)) =
                    (abs.parent(), abs.file_stem().and_then(|s| s.to_str()))
                {
                    collect_pyc(&par.join("__pycache__"), Some(stem), cancel, &mut files);
                }
            }
        }
    }
    walk_tree(stack, true, cancel, &mut files, Some(&mut py_files));
    if !cancel.load(Ordering::Relaxed)
        && files.len() < MAX_FILES
        && let Some(sp) = discover_site_packages(root, python)
    {
        let top_pc = sp.join("__pycache__");
        for pkg in collect_external_packages(root, &py_files, cancel) {
            if cancel.load(Ordering::Relaxed) || files.len() >= MAX_FILES {
                break;
            }
            let dir = sp.join(&pkg);
            if dir.is_dir() {
                walk_tree(vec![dir], false, cancel, &mut files, None);
            } else if top_pc.is_dir() {
                collect_pyc(&top_pc, Some(&pkg), cancel, &mut files);
            }
        }
    }
    files
}

fn discover_site_packages(root: &Path, python: Option<&Path>) -> Option<PathBuf> {
    // Inspect siblings of the resolved symlink path without canonicalizing it.
    let venv = crate::daemon::resolve_python(root, python)
        .parent()?
        .parent()?
        .to_path_buf();
    if cfg!(windows) {
        let c = venv.join("Lib").join("site-packages");
        return c.is_dir().then_some(c);
    }
    for lib in ["lib", "lib64"] {
        let Ok(rd) = std::fs::read_dir(venv.join(lib)) else {
            continue;
        };
        for e in rd.flatten() {
            let sp = e.path().join("site-packages");
            if e.file_name().to_string_lossy().starts_with("python3") && sp.is_dir() {
                return Some(sp);
            }
        }
    }
    None
}

fn collect_external_packages(root: &Path, py: &[PathBuf], cancel: &AtomicBool) -> BTreeSet<String> {
    let warm = ["pytest", "_pytest", "pluggy", "iniconfig", "packaging"];
    let mut pkgs: BTreeSet<String> = warm.into_iter().map(Into::into).collect();
    let mut push = |from: bool, m: Option<&str>, n: &str| {
        let tgt = if from { m } else { m.or(Some(n)) };
        if let Some(h) = tgt
            .and_then(|s| s.split('.').next())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            pkgs.insert(h.into());
        }
    };
    if let Ok(bytes) = std::fs::read(root.join(".ryjin_cache/dep_graph_v1.json"))
        && let Ok(nodes) = serde_json::from_slice::<Vec<Value>>(&bytes)
    {
        for i in nodes
            .iter()
            .filter_map(|n| n["runtime_imports"].as_array())
            .flatten()
        {
            if i["level"].as_u64().unwrap_or(0) == 0 {
                push(
                    i["is_from"].as_bool().unwrap_or(false),
                    i["module"].as_str(),
                    i["imported_name"].as_str().unwrap_or(""),
                );
            }
        }
        return pkgs;
    }
    let profile = RuntimeProfile::from(PythonVersion::PY313);
    for p in py.iter().take(MAX_AST_SAMPLE) {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let Ok(src) = read_source(p) else { continue };
        let Ok(ast) = parse_module(&src) else {
            continue;
        };
        let sem = analyze_module_as(&ast, &src, profile, None);
        for i in sem.imports.iter().filter(|i| i.level == 0) {
            push(i.is_from, i.module.as_deref(), &i.imported_name);
        }
    }
    pkgs
}

fn read_with_budget(files: &[PathBuf], cancel: &AtomicBool, max_f: u64, max_tot: u64) -> u64 {
    let total = AtomicU64::new(0);
    files.par_iter().for_each(|p| {
        if cancel.load(Ordering::Relaxed) || total.load(Ordering::Relaxed) >= max_tot {
            return;
        }
        let ok = std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.len() > 0 && m.len() <= max_f);
        let Ok(mut f) = (if ok { File::open(p) } else { return }) else {
            return;
        };
        let mut buf = [0u8; CHUNK_BYTES];
        while !cancel.load(Ordering::Relaxed) && total.load(Ordering::Relaxed) < max_tot {
            let Ok(n) = f.read(&mut buf) else { break };
            if n == 0 {
                break;
            }
            std::hint::black_box(&buf[..n]);
            total.fetch_add(n as u64, Ordering::Relaxed);
        }
    });
    total.load(Ordering::Relaxed)
}

const DENYLIST_PYTEST11: &[&str] = &[
    "pytest_cov",
    "pytest_cov.plugin",
    "cov",
    "xdist",
    "xdist.plugin",
    "xdist.looponfail",
    "xdist.dession",
    "xdist.dsession",
    "pytest_xdist",
    "pytest_split",
    "split",
    "pytest_randomly",
    "randomly",
    "pytest_rerunfailures",
    "rerunfailures",
    "flaky",
    "pytest_sugar",
    "sugar",
    "pytest_clarity",
    "clarity",
    "pytest_instafail",
    "instafail",
    "pytest_tldr",
    "tldr",
    "pytest_icdiff",
    "icdiff",
];

const COLLECTION_NEUTRAL_PYTEST11: &[&str] = &[
    "anyio",
    "hypothesispytest",
    "_hypothesis_pytestplugin",
    "inline_snapshot",
    "pytest_mock",
    "timeout",
    "pytest_timeout",
    "time_machine",
    "typeguard",
    "syrupy",
    "pytest_env",
    "respx",
    "pytest_httpx",
    "pytest_freezer",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredPytestPlugin {
    pub name: String,
    pub entry_point: String,
    pub source: String,
}

pub fn normalize_plugin_key(raw: &str) -> String {
    raw.trim().to_ascii_lowercase().replace('-', "_")
}

pub fn plugin_key_variants(name: &str, entry_point: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mod_path = entry_point.split(':').next().unwrap_or("").trim();
    for raw in [name, mod_path] {
        let clean = raw.trim();
        if clean.is_empty() {
            continue;
        }
        let low = clean.to_ascii_lowercase();
        let norm = low.replace('-', "_");
        out.insert(low);
        out.insert(norm.clone());
        let top = norm.split('.').next().unwrap_or(norm.as_str()).to_string();
        out.insert(top.clone());
        if let Some(rest) = top.strip_prefix("pytest_") {
            out.insert(rest.to_string());
        } else {
            out.insert(format!("pytest_{top}"));
        }
    }
    out
}

pub fn is_denylisted_pytest11(name: &str, entry_point: &str) -> bool {
    let mod_path = entry_point
        .split(':')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
        .replace('-', "_");
    let name_low = name.trim().to_ascii_lowercase();
    let name_norm = normalize_plugin_key(name);
    let top_mod = mod_path.split('.').next().unwrap_or(mod_path.as_str());
    DENYLIST_PYTEST11.contains(&name_low.as_str())
        || DENYLIST_PYTEST11.contains(&name_norm.as_str())
        || DENYLIST_PYTEST11.contains(&mod_path.as_str())
        || DENYLIST_PYTEST11.contains(&top_mod)
}

fn is_collection_neutral_pytest11(name: &str, entry_point: &str) -> bool {
    let mod_path = entry_point
        .split(':')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
        .replace('-', "_");
    let name_norm = normalize_plugin_key(name);
    let top_mod = mod_path.split('.').next().unwrap_or(mod_path.as_str());
    COLLECTION_NEUTRAL_PYTEST11.contains(&name_norm.as_str())
        || COLLECTION_NEUTRAL_PYTEST11.contains(&mod_path.as_str())
        || COLLECTION_NEUTRAL_PYTEST11.contains(&top_mod)
}

fn parse_entry_points_pytest11(
    path: &Path,
    source_label: &str,
    out: &mut Vec<DiscoveredPytestPlugin>,
) {
    let Ok(txt) = std::fs::read_to_string(path) else {
        return;
    };
    let mut in_pytest11 = false;
    for raw in txt.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with(['#', ';']) {
            continue;
        }
        if let Some(hdr) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            in_pytest11 = hdr.trim() == "pytest11";
            continue;
        }
        if in_pytest11 && let Some((k, v)) = line.split_once('=') {
            let name = k.trim();
            let val = v.trim();
            if !name.is_empty() && !val.is_empty() {
                out.push(DiscoveredPytestPlugin {
                    name: name.to_string(),
                    entry_point: val.to_string(),
                    source: source_label.to_string(),
                });
            }
        }
    }
}

fn scan_metadata_dir_for_pytest11(
    dir: &Path,
    source_label: &str,
    out: &mut Vec<DiscoveredPytestPlugin>,
) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let name = entry.file_name();
        let ns = name.to_string_lossy();
        if ns.ends_with(".dist-info") || ns.ends_with(".egg-info") {
            let ep = entry.path().join("entry_points.txt");
            if ep.is_file() {
                parse_entry_points_pytest11(&ep, source_label, out);
            }
        }
    }
}

fn scan_pyproject_pytest11(root: &Path, out: &mut Vec<DiscoveredPytestPlugin>) {
    let pp = root.join("pyproject.toml");
    let Ok(txt) = std::fs::read_to_string(&pp) else {
        return;
    };
    let Ok(doc) = toml::from_str::<toml::Table>(&txt) else {
        return;
    };
    let tables = [
        doc.get("project")
            .and_then(|v| v.get("entry-points"))
            .and_then(|v| v.get("pytest11"))
            .and_then(toml::Value::as_table),
        doc.get("tool")
            .and_then(|v| v.get("poetry"))
            .and_then(|v| v.get("plugins"))
            .and_then(|v| v.get("pytest11"))
            .and_then(toml::Value::as_table),
    ];
    for tbl in tables.into_iter().flatten() {
        for (k, v) in tbl {
            if let Some(ep) = v.as_str() {
                let name = k.trim();
                let val = ep.trim();
                if !name.is_empty() && !val.is_empty() {
                    out.push(DiscoveredPytestPlugin {
                        name: name.to_string(),
                        entry_point: val.to_string(),
                        source: "pyproject.toml".to_string(),
                    });
                }
            }
        }
    }
}

fn venv_includes_system_site_packages(venv_root: &Path) -> bool {
    let cfg = venv_root.join("pyvenv.cfg");
    let Ok(txt) = std::fs::read_to_string(cfg) else {
        return false;
    };
    txt.lines().any(|line| {
        line.split_once('=').is_some_and(|(k, v)| {
            k.trim()
                .eq_ignore_ascii_case("include-system-site-packages")
                && v.trim().eq_ignore_ascii_case("true")
        })
    })
}

/// Resolve site-packages and `.pth` roots via `heki_env::environment::select` without
/// dereferencing `.venv/bin/python` symlinks. Returns `(roots, isolated_venv)`.
pub fn resolve_python_env_roots(root: &Path, python: Option<&Path>) -> (Vec<Root>, bool) {
    let py = crate::daemon::resolve_python(root, python);
    let has_dir = py.parent().is_some_and(|p| !p.as_os_str().is_empty());
    let selection = select(
        root,
        &LibraryTypesConfig::default(),
        Choices {
            python: has_dir.then_some(py.as_path()),
            discover: Some(true),
        },
        &Process::current(),
    );
    if let Ok(Selection::Found(env)) = selection {
        let isolated = !env.roots.is_empty() && !venv_includes_system_site_packages(&env.dir);
        return (env.roots, isolated);
    }
    if let Some(sp) = discover_site_packages(root, python) {
        let venv_root = py.parent().and_then(Path::parent);
        let isolated = !venv_root.is_some_and(venv_includes_system_site_packages);
        return (
            vec![Root {
                path: sp,
                pth: None,
            }],
            isolated,
        );
    }
    (Vec::new(), false)
}

/// Compute a cheap BLAKE3 fingerprint over `*.dist-info` names and mtimes for daemon freshness.
pub fn compute_dist_info_fingerprint(root: &Path, python: Option<&Path>) -> Option<String> {
    let (roots, _) = resolve_python_env_roots(root, python);
    if roots.is_empty() {
        return None;
    }
    Some(dist_info_fingerprint(&roots).to_hex().to_string())
}

/// Return confirmed `ModuleInit::SinglePhase` native extensions in the resolved environment.
/// Note: `ModuleInit::MultiPhase` is NOT proof of sub-interpreter safety; only use `SinglePhase`
/// as an early negative filter alongside runtime fallbacks and denylists.
pub fn find_single_phase_extensions(root: &Path, python: Option<&Path>) -> Vec<NativeExtension> {
    let (roots, _) = resolve_python_env_roots(root, python);
    if roots.is_empty() {
        return Vec::new();
    }
    let fp = dist_info_fingerprint(&roots).to_hex().to_string();
    let root_key: Vec<PathBuf> = roots.iter().map(|r| r.path.clone()).collect();
    let cache_key = (fp, root_key);
    type ExtCache = Mutex<Option<((String, Vec<PathBuf>), Vec<NativeExtension>)>>;
    static CACHE: OnceLock<ExtCache> = OnceLock::new();
    let lock = CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = lock.lock()
        && let Some((ref k, ref cached)) = *guard
        && *k == cache_key
    {
        return cached.clone();
    }
    let single_phase: Vec<NativeExtension> = native_extensions(&roots)
        .into_iter()
        .filter(|ext| ext.init == ModuleInit::SinglePhase)
        .collect();
    if let Ok(mut guard) = lock.lock() {
        *guard = Some((cache_key, single_phase.clone()));
    }
    single_phase
}

/// Return true if any confirmed single-phase C-extension matches a module name in `imports`.
pub fn matches_single_phase_import(
    imports: &[String],
    single_phase_exts: &[NativeExtension],
) -> Vec<String> {
    let mut hits = Vec::new();
    for ext in single_phase_exts {
        let top = ext.module.split('.').next().unwrap_or(ext.module.as_str());
        if imports
            .iter()
            .any(|imp| imp == &ext.module || imp == top || imp.starts_with(&format!("{top}.")))
        {
            hits.push(ext.module.clone());
        }
    }
    hits.sort();
    hits.dedup();
    hits
}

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
    "grpc",
    "grpclib",
];

const PREWARM_CEXT_COMPANIONS: &[(&str, &[&str])] = &[
    ("pydantic", &["pydantic_core", "pydantic"]),
    ("aiohttp", &["multidict", "yarl", "frozenlist", "propcache"]),
    ("jsonschema", &["rpds"]),
    ("jinja2", &["markupsafe"]),
];

fn is_valid_prewarm_ident(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes[0].is_ascii_alphabetic()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
}

fn collect_first_party_top_names(root: &Path) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for base in [root.to_path_buf(), root.join("src")] {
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
                && path.join("__init__.py").is_file()
                && let Some(name) = entry.file_name().to_str()
            {
                out.insert(name.to_string());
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

fn collect_all_runtime_top_imports(root: &Path) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let cache_path = root.join(".ryjin_cache").join("dep_graph_v2.json");
    if let Ok(bytes) = std::fs::read(&cache_path)
        && let Ok(doc) = serde_json::from_slice::<Value>(&bytes)
        && let Some(nodes) = doc.get("nodes").and_then(Value::as_array)
    {
        for node in nodes {
            if let Some(imps) = node.get("runtime_imports").and_then(Value::as_array) {
                for imp in imps {
                    if imp.get("level").and_then(Value::as_u64).unwrap_or(0) != 0 {
                        continue;
                    }
                    let is_from = imp.get("is_from").and_then(Value::as_bool).unwrap_or(false);
                    let module = imp.get("module").and_then(Value::as_str);
                    let imported = imp
                        .get("imported_name")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let target = if is_from {
                        module
                    } else {
                        module.or(Some(imported))
                    };
                    if let Some(top) = target
                        .and_then(|s| s.split('.').next())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        out.insert(top.to_string());
                    }
                }
            }
        }
        return out;
    }

    let profile = RuntimeProfile::from(PythonVersion::PY313);
    let py_files = crate::affected::discover_all_project_python_files(root);
    let per_file: Vec<Vec<String>> = py_files
        .par_iter()
        .filter_map(|path| {
            let src = read_source(path).ok()?;
            let parsed = parse_module(&src).ok()?;
            let sem = analyze_module_as(&parsed, &src, profile, None);
            let mut mods = Vec::new();
            for imp in &sem.imports {
                if imp.level != 0 || imp.in_type_checking || sem.in_main_guard(imp.span.start) {
                    continue;
                }
                let target = if imp.is_from {
                    imp.module.as_deref()
                } else {
                    imp.module.as_deref().or(Some(imp.imported_name.as_str()))
                };
                if let Some(top) = target
                    .and_then(|s| s.split('.').next())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    mods.push(top.to_string());
                }
            }
            Some(mods)
        })
        .collect();
    for mods in per_file {
        out.extend(mods);
    }
    out
}

/// Discover safe third-party C-extension top-level packages imported by the repository
/// so the host can pre-import them once before forking parallel workers.
pub fn compute_prewarm_cexts(root: &Path, python: Option<&Path>) -> Vec<String> {
    let (roots, _) = resolve_python_env_roots(root, python);
    if roots.is_empty() {
        return Vec::new();
    }
    let cache_dir = root.join(".ryjin_cache");
    let cache_path = cache_dir.join("prewarm_cexts_v1.json");
    let has_dep_graph = cache_dir.join("dep_graph_v2.json").is_file();
    let dist_fp = if !has_dep_graph {
        compute_dist_info_fingerprint(root, python)
    } else {
        None
    };
    if !has_dep_graph
        && let Some(ref fp) = dist_fp
        && let Ok(raw) = std::fs::read(&cache_path)
        && let Ok(val) = serde_json::from_slice::<serde_json::Value>(&raw)
        && val.get("dist_fp").and_then(serde_json::Value::as_str) == Some(fp.as_str())
        && let Some(arr) = val.get("cexts").and_then(serde_json::Value::as_array)
    {
        return arr
            .iter()
            .filter_map(|v| v.as_str().map(ToOwned::to_owned))
            .collect();
    }
    let native_ext_tops: BTreeSet<String> = native_extensions(&roots)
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
    if native_ext_tops.is_empty() {
        return Vec::new();
    }
    let imported_top_mods = collect_all_runtime_top_imports(root);
    if imported_top_mods.is_empty() {
        return Vec::new();
    }
    let first_party = collect_first_party_top_names(root);
    let mut candidates = BTreeSet::new();
    for top in &native_ext_tops {
        if imported_top_mods.contains(top) {
            candidates.insert(top.clone());
        }
    }
    for (wrapper, companions) in PREWARM_CEXT_COMPANIONS {
        if imported_top_mods.contains(*wrapper) {
            for comp in *companions {
                if native_ext_tops.contains(*comp) {
                    candidates.insert((*comp).to_string());
                }
            }
        }
    }
    let result: Vec<String> = candidates
        .into_iter()
        .filter(|name| {
            is_valid_prewarm_ident(name)
                && !first_party.contains(name)
                && !PREWARM_CEXT_DENYLIST.contains(&name.as_str())
        })
        .take(32)
        .collect();
    if !has_dep_graph
        && cache_dir.is_dir()
        && let Some(ref fp) = dist_fp
    {
        let payload = serde_json::json!({ "dist_fp": fp, "cexts": result });
        let _ = std::fs::write(&cache_path, payload.to_string());
    }
    result
}

/// Discover `[pytest11]` entry points across active `site-packages` (via `heki_env::pytest_plugins`),
/// `.egg-info`, `PYTHONPATH`, and `pyproject.toml`. Returns `(plugins, site_packages_resolved)`.
pub fn discover_pytest11_plugins(
    root: &Path,
    python: Option<&Path>,
) -> (Vec<DiscoveredPytestPlugin>, bool) {
    let mut plugins = Vec::new();
    let (roots, site_packages_resolved) = resolve_python_env_roots(root, python);
    for ep in pytest_entry_points(&roots) {
        let target = match ep.object {
            Some(obj) => format!("{}:{obj}", ep.module),
            None => ep.module,
        };
        plugins.push(DiscoveredPytestPlugin {
            name: ep.name,
            entry_point: target,
            source: "site-packages".to_string(),
        });
    }
    for r in &roots {
        if let Ok(rd) = std::fs::read_dir(&r.path) {
            for entry in rd.flatten() {
                let name = entry.file_name();
                if name.to_string_lossy().ends_with(".egg-info") {
                    let ep = entry.path().join("entry_points.txt");
                    if ep.is_file() {
                        parse_entry_points_pytest11(&ep, "site-packages", &mut plugins);
                    }
                }
            }
        }
    }
    if let Some(py_path) = std::env::var_os("PYTHONPATH") {
        for dir in std::env::split_paths(&py_path) {
            if dir.is_dir() {
                scan_metadata_dir_for_pytest11(&dir, "PYTHONPATH", &mut plugins);
            }
        }
    }
    scan_metadata_dir_for_pytest11(root, "project", &mut plugins);
    scan_pyproject_pytest11(root, &mut plugins);
    plugins.sort_by(|a, b| {
        a.name
            .cmp(&b.name)
            .then_with(|| a.entry_point.cmp(&b.entry_point))
            .then_with(|| a.source.cmp(&b.source))
    });
    plugins.dedup_by(|a, b| a.name == b.name && a.entry_point == b.entry_point);
    (plugins, site_packages_resolved)
}

/// Return true if any auto-loaded `[pytest11]` plugin could alter pytest collection
/// (or if non-venv `site-packages` could not be statically resolved).
pub fn has_collection_altering_autoload_plugins(
    root: &Path,
    python: Option<&Path>,
    disabled_keys: &BTreeSet<String>,
) -> bool {
    let disable_env = std::env::var_os("PYTEST_DISABLE_PLUGIN_AUTOLOAD");
    if disable_env.as_deref().is_some_and(|v| !v.is_empty()) {
        return false;
    }
    let (roots, site_packages_resolved) = resolve_python_env_roots(root, python);
    if !site_packages_resolved {
        return true;
    }
    let mut opts = Vec::new();
    for dk in disabled_keys {
        opts.push("-p".to_string());
        opts.push(format!("no:{dk}"));
    }
    let installed_eps = pytest_entry_points(&roots);
    for ep in loaded_pytest_plugins(
        &installed_eps,
        &opts,
        disable_env.as_deref().or(Some(OsStr::new(""))),
    ) {
        let target = match &ep.object {
            Some(obj) => format!("{}:{obj}", ep.module),
            None => ep.module.clone(),
        };
        if is_denylisted_pytest11(&ep.name, &target)
            || is_collection_neutral_pytest11(&ep.name, &target)
        {
            continue;
        }
        return true;
    }
    let norm_disabled: BTreeSet<String> = disabled_keys
        .iter()
        .flat_map(|k| plugin_key_variants(k, ""))
        .collect();
    let (plugins, _) = discover_pytest11_plugins(root, python);
    for p in plugins {
        if p.source == "site-packages" {
            let variants = plugin_key_variants(&p.name, &p.entry_point);
            if variants.iter().any(|v| norm_disabled.contains(v)) {
                continue;
            }
            if is_denylisted_pytest11(&p.name, &p.entry_point)
                || is_collection_neutral_pytest11(&p.name, &p.entry_point)
            {
                continue;
            }
            // Also catch `.egg-info` entries not covered by `pytest_entry_points`.
            if installed_eps.iter().any(|ep| ep.name == p.name) {
                continue;
            }
            return true;
        }
        let variants = plugin_key_variants(&p.name, &p.entry_point);
        if variants.iter().any(|v| norm_disabled.contains(v)) {
            continue;
        }
        if is_denylisted_pytest11(&p.name, &p.entry_point)
            || is_collection_neutral_pytest11(&p.name, &p.entry_point)
        {
            continue;
        }
        return true;
    }
    false
}

/// Remove `.pyc` files whose source `.py` could have been edited within the same
/// timestamp second with an identical byte size, preventing stale bytecode loads.
pub fn unlink_subsecond_stale_pycs(root: &Path) {
    let py_files = crate::affected::discover_all_project_python_files(root);
    let dirs: BTreeSet<PathBuf> = py_files
        .into_iter()
        .filter_map(|p| p.parent().map(Path::to_path_buf))
        .collect();
    if dirs.is_empty() {
        return;
    }
    dirs.par_iter().for_each(|dir| {
        let pycache = dir.join("__pycache__");
        if !pycache.is_dir() {
            return;
        }
        let Ok(entries) = std::fs::read_dir(&pycache) else {
            return;
        };
        for entry in entries.flatten() {
            let pyc_path = entry.path();
            let fname_os = entry.file_name();
            let Some(fname) = fname_os.to_str() else {
                continue;
            };
            if !fname.ends_with(".pyc") {
                continue;
            }
            let Some(stem) = fname.split('.').next().filter(|s| !s.is_empty()) else {
                continue;
            };
            let src_py = dir.join(format!("{stem}.py"));
            let (Ok(py_meta), Ok(pyc_meta)) =
                (std::fs::metadata(&src_py), std::fs::metadata(&pyc_path))
            else {
                continue;
            };
            let (Ok(py_mtime), Ok(pyc_mtime)) = (py_meta.modified(), pyc_meta.modified()) else {
                continue;
            };
            let source_not_older = py_mtime >= pyc_mtime;
            let within_compile_race_window = !source_not_older
                && pyc_mtime.duration_since(py_mtime).unwrap_or_default()
                    <= std::time::Duration::from_secs(1);
            if !source_not_older && !within_compile_race_window {
                continue;
            }
            let mut should_remove = false;
            if pyc_meta.len() < 16 {
                should_remove = source_not_older;
            } else if let Ok(mut f) = File::open(&pyc_path) {
                let mut hdr = [0u8; 16];
                if f.read_exact(&mut hdr).is_err() {
                    should_remove = source_not_older;
                } else if u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) != 0 {
                    // Preserve PEP 552 hash-based bytecode so CPython validates its source hash.
                    continue;
                } else if source_not_older {
                    should_remove = true;
                } else {
                    let pyc_hdr_sec = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
                    let pyc_hdr_size = u32::from_le_bytes([hdr[12], hdr[13], hdr[14], hdr[15]]);
                    let py_sec = py_mtime
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs() as u32;
                    let py_size = (py_meta.len() & 0xFFFF_FFFF) as u32;
                    if py_sec == pyc_hdr_sec && py_size == pyc_hdr_size {
                        should_remove = true;
                    }
                }
            }
            if should_remove {
                let _ = std::fs::remove_file(&pyc_path);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ryjin_pf_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn discovers_first_party_and_site_package_pyc() {
        let d = tmp("disc");
        #[cfg(windows)]
        let (py, sp, bin_dir) = (
            d.join(".venv/Scripts/python.exe"),
            d.join(".venv/Lib/site-packages"),
            d.join(".venv/Scripts"),
        );
        #[cfg(not(windows))]
        let (py, sp, bin_dir) = (
            d.join(".venv/bin/python"),
            d.join(".venv/lib/python3.13/site-packages"),
            d.join(".venv/bin"),
        );
        for p in [
            d.join("t/__pycache__"),
            bin_dir,
            sp.join("httpx/__pycache__"),
            sp.join("pytest/__pycache__"),
        ] {
            std::fs::create_dir_all(p).unwrap();
        }
        for (p, b) in [
            (d.join("t/a.py"), &b"import httpx\n"[..]),
            (d.join("t/__pycache__/a.cpython-313.pyc"), b"p"),
            (py.clone(), b""),
            (sp.join("httpx/__pycache__/i.pyc"), b"h"),
            (sp.join("pytest/__pycache__/i.pyc"), b"t"),
        ] {
            std::fs::write(p, b).unwrap();
        }
        let cands = collect_candidates(&d, Some(&py), &[], &AtomicBool::new(false));
        for e in [
            "a.cpython-313.pyc",
            "httpx/__pycache__/i.pyc",
            "pytest/__pycache__/i.pyc",
        ] {
            assert!(cands.iter().any(|p| p.ends_with(Path::new(e))));
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn respects_size_caps_and_cancel_on_drop() {
        let d = tmp("caps");
        let (small, big) = (d.join("s.pyc"), d.join("b.pyc"));
        std::fs::write(&small, [1u8; 32]).unwrap();
        std::fs::write(&big, [2u8; 256]).unwrap();
        let off = AtomicBool::new(false);
        assert_eq!(read_with_budget(&[small.clone(), big], &off, 64, 1024), 32);
        let flag = Arc::new(AtomicBool::new(false));
        drop(PrefetchGuard {
            cancel: Arc::clone(&flag),
        });
        assert!(flag.load(Ordering::Relaxed));
        assert_eq!(read_with_budget(&[small], &flag, 64, 1024), 0);
        let _ = std::fs::remove_dir_all(&d);
    }
}
