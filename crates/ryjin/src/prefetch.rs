//! Best-effort background OS page-cache prefetch for cold runs and daemon startups.

use heki_ast::{parse_module, read_source};
use heki_env::{PythonVersion, RuntimeProfile};
use heki_semantic::analyze_module_as;
use rayon::prelude::*;
use serde_json::Value;
use std::collections::BTreeSet;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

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
