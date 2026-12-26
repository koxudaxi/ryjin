//! Bidirectional pytest-compatible `lastfailed` cache and config resolution.

use anyhow::Result;
use serde_json::{Map, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
const DEFAULT_CACHE_DIR: &str = ".pytest_cache";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LastFailedConfig {
    pub cache_dir: String,
    pub last_failed_no_failures: String,
    pub maxfail: Option<usize>,
    pub last_failed: bool,
    pub failed_first: bool,
    pub cache_clear: bool,
}

impl Default for LastFailedConfig {
    fn default() -> Self {
        Self {
            cache_dir: DEFAULT_CACHE_DIR.into(),
            last_failed_no_failures: "all".into(),
            maxfail: None,
            last_failed: false,
            failed_first: false,
            cache_clear: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LastFailedPlan {
    RunAll,
    DeselectAll,
    Selected {
        target_files: Vec<String>,
        nodeids: Vec<String>,
    },
}

fn split_addopts(raw: &str) -> Vec<String> {
    let (mut out, mut cur, mut q) = (Vec::new(), String::new(), None);
    for ch in raw.chars() {
        match q {
            Some(c) if ch == c => q = None,
            Some(_) => cur.push(ch),
            None if matches!(ch, '\'' | '"') => q = Some(ch),
            None if ch.is_whitespace() && !cur.is_empty() => out.push(std::mem::take(&mut cur)),
            None if !ch.is_whitespace() => cur.push(ch),
            None => {}
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn read_ini_section(path: &Path, allowed_sections: &[&str]) -> Option<toml::Table> {
    let txt = std::fs::read_to_string(path).ok()?;
    let mut found_section = false;
    let mut in_section = false;
    let mut map = toml::Table::new();
    let mut lines = txt.lines().peekable();
    while let Some(line) = lines.next() {
        let t = line.trim();
        if t.is_empty() || t.starts_with(['#', ';']) {
            continue;
        }
        if let Some(h) = t.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            in_section = allowed_sections.contains(&h.trim());
            if in_section {
                found_section = true;
            }
            continue;
        }
        if let Some((k, v)) = t.split_once('=').filter(|_| in_section) {
            let mut val = v.trim().to_string();
            while lines.peek().is_some_and(|n| n.starts_with([' ', '\t'])) {
                let c = lines.next()?.trim();
                if !c.is_empty() && !c.starts_with(['#', ';']) {
                    if !val.is_empty() {
                        val.push(' ');
                    }
                    val.push_str(c);
                }
            }
            map.insert(k.trim().to_string(), toml::Value::String(val));
        }
    }
    found_section.then_some(map)
}

/// Select the single active pytest configuration table following pytest 9.2 precedence.
fn read_active_cfg_table(root: &Path) -> Option<toml::Table> {
    const FILES: &[(&str, &str)] = &[
        ("pytest.toml", "pytest"),
        (".pytest.toml", "pytest"),
        ("pytest.ini", "pytest"),
        (".pytest.ini", "pytest"),
        ("pyproject.toml", "tool.pytest"),
        ("tox.ini", "pytest"),
        ("setup.cfg", "tool:pytest"),
    ];
    for &(name, section) in FILES {
        let path = root.join(name);
        if !path.is_file() {
            continue;
        }
        if name == "pyproject.toml" {
            let Ok(s) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Ok(t) = toml::from_str::<toml::Table>(&s) else {
                continue;
            };
            if let Some(pt) = t
                .get("tool")
                .and_then(|v| v.get("pytest"))
                .and_then(toml::Value::as_table)
            {
                return Some(
                    pt.get("ini_options")
                        .and_then(toml::Value::as_table)
                        .unwrap_or(pt)
                        .clone(),
                );
            }
        } else if name.ends_with(".toml") {
            let tbl = std::fs::read_to_string(&path)
                .ok()
                .and_then(|s| toml::from_str::<toml::Table>(&s).ok())
                .and_then(|t| t.get(section).and_then(toml::Value::as_table).cloned())
                .unwrap_or_default();
            return Some(tbl);
        } else if name.contains("pytest.") {
            return Some(read_ini_section(&path, &["pytest", "tool:pytest"]).unwrap_or_default());
        } else if let Some(tbl) = read_ini_section(&path, &[section]) {
            return Some(tbl);
        }
    }
    None
}

pub fn read_active_python_files(root: &Path) -> Option<Vec<String>> {
    let val = read_active_cfg_table(root)?.get("python_files")?.clone();
    let items: Vec<String> = match val.as_array() {
        Some(a) => a
            .iter()
            .filter_map(|x| x.as_str().map(str::trim))
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect(),
        None => val
            .as_str()
            .map(|s| s.split_whitespace().map(str::to_string).collect())
            .unwrap_or_default(),
    };
    (!items.is_empty()).then_some(items)
}

fn set_lfnf(cfg: &mut LastFailedConfig, raw: &str) {
    if matches!(raw.trim(), "all" | "none") {
        cfg.last_failed_no_failures = raw.trim().into();
    }
}

fn apply_addopts(cfg: &mut LastFailedConfig, toks: &[String]) {
    let mut i = 0;
    while i < toks.len() {
        let t = toks[i].as_str();
        match (t, toks.get(i + 1).map(String::as_str)) {
            ("--lf" | "--last-failed", _) => cfg.last_failed = true,
            ("--ff" | "--failed-first", _) => cfg.failed_first = true,
            ("--cache-clear", _) => cfg.cache_clear = true,
            ("-x" | "--exitfirst", _) => cfg.maxfail = Some(1),
            ("--maxfail", Some(v)) => {
                cfg.maxfail = v.trim().parse().ok().or(cfg.maxfail);
                i += 1;
            }
            ("--lfnf" | "--last-failed-no-failures", Some(v)) => {
                set_lfnf(cfg, v);
                i += 1;
            }
            _ if t.starts_with("--maxfail=") => {
                cfg.maxfail = t[10..].trim().parse().ok().or(cfg.maxfail)
            }
            _ if t.starts_with("--lfnf=") => set_lfnf(cfg, &t[7..]),
            _ if t.starts_with("--last-failed-no-failures=") => set_lfnf(cfg, &t[26..]),
            _ => {}
        }
        i += 1;
    }
}

pub fn read_config_with_env(
    root: &Path,
    override_ini: &[String],
    pytest_addopts: Option<&str>,
) -> LastFailedConfig {
    let mut cfg = LastFailedConfig::default();
    let active = read_active_cfg_table(root);
    let cfg_str = |k| {
        active
            .as_ref()
            .and_then(|t| t.get(k))
            .and_then(|v| Some(v.as_str()?.trim().to_string()))
    };
    if let Some(s) = cfg_str("cache_dir").filter(|s| !s.is_empty()) {
        cfg.cache_dir = s;
    }
    if let Some(s) = cfg_str("last_failed_no_failures") {
        set_lfnf(&mut cfg, &s);
    }
    let mut ov_addopts = None;
    for (k, v) in override_ini.iter().filter_map(|o| o.split_once('=')) {
        match k.trim() {
            "cache_dir" if !v.trim().is_empty() => cfg.cache_dir = v.trim().into(),
            "last_failed_no_failures" => set_lfnf(&mut cfg, v),
            "addopts" => ov_addopts = Some(split_addopts(v)),
            _ => {}
        }
    }
    let file_toks = ov_addopts.or_else(|| {
        let v = active.as_ref()?.get("addopts")?;
        Some(match v.as_array() {
            Some(a) => a.iter().filter_map(|x| Some(x.as_str()?.into())).collect(),
            None => v.as_str().map(split_addopts).unwrap_or_default(),
        })
    });
    if let Some(t) = file_toks {
        apply_addopts(&mut cfg, &t);
    }
    if let Some(env_raw) = pytest_addopts {
        apply_addopts(&mut cfg, &split_addopts(env_raw));
    }
    cfg
}

pub fn read_config(root: &Path, override_ini: &[String]) -> LastFailedConfig {
    let env_val = std::env::var("PYTEST_ADDOPTS").ok();
    read_config_with_env(root, override_ini, env_val.as_deref())
}

fn norm_rel(root: Option<&Path>, raw: &str) -> String {
    let (file, rest) = raw
        .split_once("::")
        .map_or((raw, None), |(f, r)| (f, Some(r)));
    let p = Path::new(file);
    let base = root
        .filter(|_| p.is_absolute())
        .and_then(|r| p.strip_prefix(r).ok())
        .map_or_else(|| file.to_string(), |r| r.to_string_lossy().into_owned())
        .replace('\\', "/");
    let mut s = base.as_str();
    while let Some(r) = s.strip_prefix("./") {
        s = r;
    }
    rest.map_or_else(|| s.trim_end_matches('/').into(), |r| format!("{s}::{r}"))
}

pub fn normalize_nodeid(raw: &str) -> String {
    norm_rel(None, raw)
}
fn cache_paths(root: &Path, cache_dir: &str) -> (PathBuf, PathBuf) {
    (
        root.join(".ryjin_cache/lastfailed.json"),
        root.join(cache_dir).join("v/cache/lastfailed"),
    )
}

pub fn clear_caches(root: &Path, cache_dir: &str) {
    let _ = std::fs::remove_dir_all(root.join(cache_dir).join("v"));
    let _ = std::fs::remove_dir_all(root.join(cache_dir).join("d"));
    let _ = std::fs::remove_file(cache_paths(root, cache_dir).0);
}

fn parse_file(path: &Path) -> Option<BTreeSet<String>> {
    let val: Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    Some(
        val.as_object()?
            .iter()
            .filter(|(k, v)| !k.is_empty() && v.as_bool() == Some(true))
            .map(|(k, _)| normalize_nodeid(k))
            .collect(),
    )
}

pub fn load_lastfailed(root: &Path, cache_dir: &str) -> BTreeSet<String> {
    let (rp, pp) = cache_paths(root, cache_dir);
    // Prefer the newer cache file so upstream pytest runs (including `{}` on pass) stay in sync.
    let mtime = |p: &Path| std::fs::metadata(p).ok().and_then(|m| m.modified().ok());
    let mut cands: Vec<(Option<SystemTime>, usize, &Path)> = [(1, rp.as_path()), (0, pp.as_path())]
        .into_iter()
        .filter(|(_, p)| p.is_file())
        .map(|(tie, p)| (mtime(p), tie, p))
        .collect();
    cands.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    cands
        .into_iter()
        .find_map(|(_, _, p)| parse_file(p))
        .unwrap_or_default()
}

pub fn plan_last_failed(
    root: &Path,
    targets: &[String],
    prev: &BTreeSet<String>,
    lfnf: &str,
) -> LastFailedPlan {
    let fallback = || {
        if lfnf == "none" {
            LastFailedPlan::DeselectAll
        } else {
            LastFailedPlan::RunAll
        }
    };
    if prev.is_empty() {
        return fallback();
    }
    let nt: Vec<String> = targets.iter().map(|t| norm_rel(Some(root), t)).collect();
    let (mut files, mut nodeids) = (BTreeSet::new(), BTreeSet::new());
    for entry in prev {
        let norm = normalize_nodeid(entry);
        let rel = norm.split_once("::").map_or(norm.as_str(), |(f, _)| f);
        let hit = nt.is_empty()
            || nt.iter().any(|t| {
                t.is_empty()
                    || t == "."
                    || if t.contains("::") {
                        norm == *t
                            || norm
                                .strip_prefix(t.as_str())
                                .is_some_and(|r| r.starts_with("::") || r.starts_with('['))
                    } else {
                        rel == t
                            || rel
                                .strip_prefix(t.as_str())
                                .is_some_and(|r| r.starts_with('/'))
                    }
            });
        if hit && root.join(rel).is_file() {
            files.insert(rel.to_string());
            nodeids.insert(norm);
        }
    }
    if !nodeids.is_empty() {
        LastFailedPlan::Selected {
            target_files: files.into_iter().collect(),
            nodeids: nodeids.into_iter().collect(),
        }
    } else if !targets.is_empty() {
        LastFailedPlan::RunAll
    } else {
        fallback()
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(p) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(p)?;
    }
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("lf");
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!(".{name}.{}.{seq}.tmp", std::process::id()));
    if let Err(err) = std::fs::write(&tmp, bytes).and_then(|()| std::fs::rename(&tmp, path)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err.into());
    }
    Ok(())
}

pub fn save_lastfailed_from_response(
    root: &Path,
    cache_dir: &str,
    prev: &BTreeSet<String>,
    resp: &Value,
) -> Result<()> {
    let mut next: BTreeSet<String> = prev.iter().map(|s| normalize_nodeid(s)).collect();
    let cleared = resp["cleared_lastfailed"].as_array().into_iter().flatten();
    for norm in cleared.filter_map(Value::as_str).map(normalize_nodeid) {
        next.remove(&norm);
        if let Some((f, _)) = norm.split_once("::") {
            next.remove(f);
        }
    }
    let fails = resp["failures"].as_array().into_iter().flatten();
    for nid in fails.filter_map(|f| f["node_id"].as_str()) {
        if !nid.is_empty() && !nid.starts_with('<') {
            next.insert(normalize_nodeid(nid));
        }
    }
    let map: Map<String, Value> = next.into_iter().map(|k| (k, Value::Bool(true))).collect();
    let mut buf = serde_json::to_vec_pretty(&Value::Object(map))?;
    buf.push(b'\n');
    let (rp, pp) = cache_paths(root, cache_dir);
    for p in [&rp, &pp] {
        if let Err(err) = write_atomic(p, &buf) {
            eprintln!(
                "ryjin: warning: failed to update lastfailed cache at {}: {err}",
                p.display()
            );
        }
    }
    let rc = root.join(cache_dir);
    let (gi, tag) = (rc.join(".gitignore"), rc.join("CACHEDIR.TAG"));
    if !gi.exists() {
        let _ = write_atomic(&gi, b"# Created by pytest automatically.\n*\n");
    }
    if !tag.exists() {
        let _ = write_atomic(&tag, b"Signature: 8a477f597d28d172789f06886806bc55\n");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;

    fn tmp(tag: &str) -> PathBuf {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let d = std::env::temp_dir().join(format!("ryjin_lf_{tag}_{}_{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn config_reads_pyproject_and_overrides() {
        let d = tmp("cfg");
        let toml = "[tool.pytest.ini_options]\ncache_dir = \".c\"\n\
            last_failed_no_failures = \"none\"\naddopts = \"--ff --maxfail=2 --cache-clear\"\n";
        std::fs::write(d.join("pyproject.toml"), toml).unwrap();
        let c = read_config_with_env(&d, &[], None);
        assert_eq!(c.cache_dir, ".c");
        assert_eq!(c.last_failed_no_failures, "none");
        assert_eq!(c.maxfail, Some(2));
        assert!(c.failed_first && c.cache_clear && !c.last_failed);
        let ov = vec!["cache_dir=.o".into(), "addopts=--lf --lfnf=all -x".into()];
        let c2 = read_config_with_env(&d, &ov, None);
        assert_eq!(c2.cache_dir, ".o");
        assert_eq!(c2.last_failed_no_failures, "all");
        assert_eq!(c2.maxfail, Some(1));
        assert!(c2.last_failed && !c2.failed_first);

        // PYTEST_ADDOPTS layers after config file addopts.
        let c_env = read_config_with_env(&d, &[], Some("--lf --lfnf=all"));
        assert!(c_env.last_failed && c_env.failed_first);
        assert_eq!(c_env.last_failed_no_failures, "all");
        assert_eq!(c_env.maxfail, Some(2));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn config_selects_single_active_file_including_pytest_toml() {
        let d_empty = tmp("empty_ini");
        std::fs::write(d_empty.join("pytest.ini"), "").unwrap();
        std::fs::write(
            d_empty.join("pyproject.toml"),
            "[tool.pytest.ini_options]\naddopts = \"--lf --lfnf=none\"\ncache_dir = \".low\"\n",
        )
        .unwrap();
        let c_empty = read_config_with_env(&d_empty, &[], None);
        assert!(!c_empty.last_failed);
        assert_eq!(c_empty.last_failed_no_failures, "all");
        assert_eq!(c_empty.cache_dir, DEFAULT_CACHE_DIR);
        let _ = std::fs::remove_dir_all(&d_empty);

        let d_toml = tmp("pytest_toml");
        std::fs::write(
            d_toml.join("pytest.toml"),
            "[pytest]\ncache_dir = \".pt\"\npython_files = [\"check_*.py\"]\n",
        )
        .unwrap();
        std::fs::write(
            d_toml.join("pyproject.toml"),
            "[tool.pytest.ini_options]\naddopts = \"--lf\"\ncache_dir = \".pyproj\"\n",
        )
        .unwrap();
        let c_toml = read_config_with_env(&d_toml, &[], None);
        assert_eq!(c_toml.cache_dir, ".pt");
        assert!(!c_toml.last_failed);
        assert_eq!(
            read_active_python_files(&d_toml),
            Some(vec!["check_*.py".into()])
        );
        let _ = std::fs::remove_dir_all(&d_toml);
    }

    #[test]
    fn load_prefers_newer_mtime_and_clear_removes_both() {
        let d = tmp("mtime");
        let (rp, pp) = cache_paths(&d, DEFAULT_CACHE_DIR);
        std::fs::create_dir_all(rp.parent().unwrap()).unwrap();
        std::fs::create_dir_all(pp.parent().unwrap()).unwrap();
        std::fs::write(&rp, r#"{"tests\\a.py::t1": true}"#).unwrap();
        std::thread::sleep(Duration::from_millis(25));
        std::fs::write(&pp, "{}").unwrap();
        assert!(load_lastfailed(&d, DEFAULT_CACHE_DIR).is_empty());
        std::thread::sleep(Duration::from_millis(25));
        std::fs::write(&rp, r#"{"tests\\b.py::t2": true, "c.py::x": false}"#).unwrap();
        assert_eq!(
            load_lastfailed(&d, DEFAULT_CACHE_DIR),
            BTreeSet::from(["tests/b.py::t2".into()])
        );
        let ddir = d.join(DEFAULT_CACHE_DIR).join("d");
        std::fs::create_dir_all(&ddir).unwrap();
        std::fs::write(ddir.join("artifact.txt"), b"x").unwrap();
        clear_caches(&d, DEFAULT_CACHE_DIR);
        assert!(!rp.exists() && !d.join(DEFAULT_CACHE_DIR).join("v").exists() && !ddir.exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn plan_scopes_targets_deleted_files_and_lfnf() {
        use LastFailedPlan::*;
        let d = tmp("plan");
        std::fs::create_dir_all(d.join("t/s")).unwrap();
        let _ = (
            std::fs::write(d.join("t/a.py"), ""),
            std::fs::write(d.join("t/s/b.py"), ""),
        );
        let prev = BTreeSet::from([
            "t/a.py::t1".into(),
            "t/s/b.py::t2".into(),
            "t/g.py::t3".into(),
        ]);
        let (empty, gone) = (BTreeSet::new(), BTreeSet::from(["t/g.py::t3".into()]));
        assert_eq!(plan_last_failed(&d, &[], &empty, "none"), DeselectAll);
        assert_eq!(plan_last_failed(&d, &[], &empty, "all"), RunAll);
        let sel = Selected {
            target_files: vec!["t/s/b.py".into()],
            nodeids: vec!["t/s/b.py::t2".into()],
        };
        assert_eq!(plan_last_failed(&d, &["t/s".into()], &prev, "none"), sel);
        assert_eq!(
            plan_last_failed(&d, &["t/o.py".into()], &prev, "none"),
            RunAll
        );
        assert_eq!(plan_last_failed(&d, &[], &gone, "none"), DeselectAll);
        assert_eq!(plan_last_failed(&d, &[], &gone, "all"), RunAll);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn save_dual_writes_clears_collection_key_and_skips_synthetic() {
        let d = tmp("save");
        let prev = BTreeSet::from(["a.py".into(), "a.py::ok".into(), "k.py::bad".into()]);
        let resp = json!({"cleared_lastfailed": ["a.py::ok"], "failures": [{"node_id": "n.py::b"}, {"node_id": "<timeout>"}, {"node_id": "<snapshot-conflict>"}, {"node_id": "<sessionfinish>"}, {"node_id": "<collection>"}]});
        save_lastfailed_from_response(&d, DEFAULT_CACHE_DIR, &prev, &resp).unwrap();
        let exp = BTreeSet::from(["k.py::bad".into(), "n.py::b".into()]);
        let (rp, pp) = cache_paths(&d, DEFAULT_CACHE_DIR);
        assert_eq!(parse_file(&rp), Some(exp.clone()));
        assert_eq!(parse_file(&pp), Some(exp));
        assert!(d.join(".pytest_cache/.gitignore").is_file());
        assert!(d.join(".pytest_cache/CACHEDIR.TAG").is_file());
        let _ = std::fs::remove_dir_all(&d);
    }
}
