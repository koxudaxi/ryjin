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
    pub lfnf_explicit: bool,
    pub maxfail: Option<usize>,
    pub last_failed: bool,
    pub failed_first: bool,
    pub cache_clear: bool,
    pub cacheprovider_disabled: bool,
}

impl Default for LastFailedConfig {
    fn default() -> Self {
        Self {
            cache_dir: DEFAULT_CACHE_DIR.into(),
            last_failed_no_failures: "all".into(),
            lfnf_explicit: false,
            maxfail: None,
            last_failed: false,
            failed_first: false,
            cache_clear: false,
            cacheprovider_disabled: false,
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

fn extract_toml_pytest_table(
    t: &toml::Table,
    allow_root_pytest: bool,
    allow_pytest9: bool,
) -> Option<toml::Table> {
    if allow_root_pytest
        && allow_pytest9
        && let Some(pt) = t.get("pytest").and_then(toml::Value::as_table)
    {
        return Some(pt.clone());
    }
    if let Some(pt) = t
        .get("tool")
        .and_then(|v| v.get("pytest"))
        .and_then(toml::Value::as_table)
    {
        if let Some(ini_opts) = pt.get("ini_options").and_then(toml::Value::as_table) {
            return Some(ini_opts.clone());
        }
        if allow_pytest9 && !pt.is_empty() {
            return Some(pt.clone());
        }
    }
    None
}

pub(crate) fn read_explicit_cfg_table_mode(
    root: &Path,
    config_file: &Path,
    allow_pytest9: bool,
) -> Option<toml::Table> {
    let full = if config_file.is_absolute() {
        config_file.to_path_buf()
    } else {
        root.join(config_file)
    };
    let is_pyproject = full.file_name().and_then(|n| n.to_str()) == Some("pyproject.toml");
    if is_pyproject {
        let s = std::fs::read_to_string(&full).ok()?;
        let t = toml::from_str::<toml::Table>(&s).ok()?;
        extract_toml_pytest_table(&t, false, allow_pytest9)
    } else if full.extension().and_then(|e| e.to_str()) == Some("toml") {
        let s = std::fs::read_to_string(&full).ok()?;
        let t = toml::from_str::<toml::Table>(&s).ok()?;
        extract_toml_pytest_table(&t, true, allow_pytest9)
    } else {
        read_ini_section(&full, &["pytest", "tool:pytest"])
    }
}

fn read_explicit_cfg_table(root: &Path, config_file: &Path) -> Option<toml::Table> {
    let allow_pytest9 =
        crate::pytest_config::pytest_major_at_least_9(root, Some(config_file), None);
    read_explicit_cfg_table_mode(root, config_file, allow_pytest9)
}

/// Select the single active pytest configuration file and table following pytest precedence.
pub(crate) fn read_active_cfg_path_and_table_mode(
    root: &Path,
    allow_pytest_toml: bool,
) -> (Option<PathBuf>, Option<toml::Table>) {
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
        if !allow_pytest_toml && matches!(name, "pytest.toml" | ".pytest.toml") {
            continue;
        }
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
            if let Some(tbl) = extract_toml_pytest_table(&t, false, allow_pytest_toml) {
                return (Some(path), Some(tbl));
            }
        } else if name.ends_with(".toml") {
            let tbl = std::fs::read_to_string(&path)
                .ok()
                .and_then(|s| toml::from_str::<toml::Table>(&s).ok())
                .and_then(|t| t.get(section).and_then(toml::Value::as_table).cloned())
                .unwrap_or_default();
            return (Some(path), Some(tbl));
        } else if name.contains("pytest.") {
            return (
                Some(path.clone()),
                Some(read_ini_section(&path, &["pytest", "tool:pytest"]).unwrap_or_default()),
            );
        } else if let Some(tbl) = read_ini_section(&path, &[section]) {
            return (Some(path), Some(tbl));
        }
    }
    (None, None)
}

fn read_active_cfg_table_mode(root: &Path, allow_pytest_toml: bool) -> Option<toml::Table> {
    read_active_cfg_path_and_table_mode(root, allow_pytest_toml).1
}

pub fn python_supports_pytest_toml(root: &Path, python: Option<&Path>) -> bool {
    if !root.join("pytest.toml").is_file() && !root.join(".pytest.toml").is_file() {
        return true;
    }
    let py = crate::daemon::resolve_python(root, python);
    let mut cmd = std::process::Command::new(&py);
    crate::daemon::configure_python_child_env(&mut cmd, &py);
    cmd.args([
        "-c",
        "import pytest; print(pytest.__version__.split('.')[0])",
    ])
    .output()
    .ok()
    .filter(|o| o.status.success())
    .and_then(|o| {
        String::from_utf8_lossy(&o.stdout)
            .trim()
            .parse::<u32>()
            .ok()
    })
    .is_some_and(|major| major >= 9)
}

fn match_bracket_class(pat: &[char], start: usize, ch: char) -> Option<(bool, usize)> {
    let mut j = start + 1;
    if j >= pat.len() {
        return None;
    }
    let negate = pat[j] == '!';
    if negate {
        j += 1;
    }
    if j < pat.len() && pat[j] == ']' {
        j += 1;
    }
    while j < pat.len() && pat[j] != ']' {
        j += 1;
    }
    if j >= pat.len() {
        return None;
    }
    let end = j;
    let mut k = start + 1 + usize::from(negate);
    let mut matched = false;
    while k < end {
        let c = pat[k];
        if k + 2 < end && pat[k + 1] == '-' {
            let hi = pat[k + 2];
            if c <= ch && ch <= hi {
                matched = true;
            }
            k += 3;
        } else {
            if ch == c {
                matched = true;
            }
            k += 1;
        }
    }
    Some((if negate { !matched } else { matched }, end + 1))
}

/// Match `text` against a Python `fnmatch` pattern (`*` and `?` match `/`).
pub fn fnmatch_str(pattern: &str, text: &str) -> bool {
    let pat: Vec<char> = pattern.chars().collect();
    let txt: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;
    while ti < txt.len() {
        if pi < pat.len() && pat[pi] == '*' {
            while pi < pat.len() && pat[pi] == '*' {
                pi += 1;
            }
            if pi == pat.len() {
                return true;
            }
            star_pi = Some(pi);
            star_ti = ti;
        } else if pi < pat.len() && pat[pi] == '?' {
            pi += 1;
            ti += 1;
        } else if pi < pat.len()
            && pat[pi] == '['
            && let Some((hit, nxt)) = match_bracket_class(&pat, pi, txt[ti])
        {
            if hit {
                pi = nxt;
                ti += 1;
            } else if let Some(sp) = star_pi {
                pi = sp;
                star_ti += 1;
                ti = star_ti;
            } else {
                return false;
            }
        } else if pi < pat.len() && pat[pi] == txt[ti] {
            pi += 1;
            ti += 1;
        } else if let Some(sp) = star_pi {
            pi = sp;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < pat.len() && pat[pi] == '*' {
        pi += 1;
    }
    pi == pat.len()
}

pub fn matches_pytest_python_files(rel_posix: &str, name: &str, patterns: &[String]) -> bool {
    for raw in patterns {
        let pat = raw.trim().replace('\\', "/");
        if pat.is_empty() {
            continue;
        }
        if !pat.contains('/') {
            if fnmatch_str(&pat, name) {
                return true;
            }
        } else if fnmatch_str(&pat, rel_posix)
            || fnmatch_str(&format!("*/{}", pat.trim_start_matches('/')), rel_posix)
        {
            return true;
        }
    }
    false
}

/// Match a file path using `_pytest.pathlib.fnmatch_ex` semantics (path-containing
/// patterns match relative paths, absolute paths, and absolute suffixes with `*` crossing `/`).
pub fn matches_pytest_python_files_path(
    full_path: &Path,
    rel_posix: &str,
    name: &str,
    patterns: &[String],
) -> bool {
    let abs_posix = std::path::absolute(full_path)
        .unwrap_or_else(|_| full_path.to_path_buf())
        .to_string_lossy()
        .replace('\\', "/");
    for raw in patterns {
        let pat = raw.trim().replace('\\', "/");
        if pat.is_empty() {
            continue;
        }
        if !pat.contains('/') {
            if fnmatch_str(&pat, name) {
                return true;
            }
        } else if fnmatch_str(&pat, rel_posix)
            || fnmatch_str(&pat, &abs_posix)
            || fnmatch_str(&format!("*/{}", pat.trim_start_matches('/')), &abs_posix)
        {
            return true;
        }
    }
    false
}

fn extract_python_files_from_table(tbl: &toml::Table) -> Option<Vec<String>> {
    let val = tbl.get("python_files")?;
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

pub fn read_active_python_files_with_overrides(
    root: &Path,
    override_ini: &[String],
    allow_pytest_toml: bool,
) -> Option<Vec<String>> {
    for (k, v) in override_ini.iter().rev().filter_map(|o| o.split_once('=')) {
        if k.trim() == "python_files" {
            let items: Vec<String> = v.split_whitespace().map(str::to_string).collect();
            if !items.is_empty() {
                return Some(items);
            }
        }
    }
    extract_python_files_from_table(&read_active_cfg_table_mode(root, allow_pytest_toml)?)
}

pub fn read_active_python_files_for_runner(
    root: &Path,
    config_file: Option<&Path>,
    override_ini: &[String],
    python: Option<&Path>,
) -> Vec<String> {
    for (k, v) in override_ini.iter().rev().filter_map(|o| o.split_once('=')) {
        if k.trim() == "python_files" {
            let items: Vec<String> = v.split_whitespace().map(str::to_string).collect();
            if !items.is_empty() {
                return items;
            }
        }
    }
    let from_cfg = if let Some(cf) = config_file {
        read_explicit_cfg_table(root, cf).and_then(|t| extract_python_files_from_table(&t))
    } else {
        let allow_toml = python_supports_pytest_toml(root, python);
        read_active_python_files_with_overrides(root, override_ini, allow_toml)
    };
    from_cfg.unwrap_or_else(|| vec!["test_*.py".into(), "*_test.py".into()])
}

pub fn read_active_python_files(root: &Path) -> Option<Vec<String>> {
    read_active_python_files_with_overrides(root, &[], true)
}

fn set_lfnf(cfg: &mut LastFailedConfig, raw: &str) {
    if matches!(raw.trim(), "all" | "none") {
        cfg.last_failed_no_failures = raw.trim().into();
        cfg.lfnf_explicit = true;
    }
}

fn apply_addopts(cfg: &mut LastFailedConfig, toks: &[String], env_overrides: &mut Vec<String>) {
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
            ("-o" | "--override-ini", Some(v)) => {
                env_overrides.push(v.to_string());
                i += 1;
            }
            ("-p", Some(v)) => {
                cfg.cacheprovider_disabled = crate::cli_flags::plugins_disable_cacheprovider(
                    &[v.to_string()],
                    cfg.cacheprovider_disabled,
                );
                i += 1;
            }
            _ if t.starts_with("--maxfail=") => {
                cfg.maxfail = t[10..].trim().parse().ok().or(cfg.maxfail)
            }
            _ if t.starts_with("--lfnf=") => set_lfnf(cfg, &t[7..]),
            _ if t.starts_with("--last-failed-no-failures=") => set_lfnf(cfg, &t[26..]),
            _ if t.starts_with("--override-ini=") => env_overrides.push(t[15..].to_string()),
            _ if t.starts_with("-o") && t.len() > 2 => env_overrides.push(t[2..].to_string()),
            _ if t.starts_with("-p=") => {
                cfg.cacheprovider_disabled = crate::cli_flags::plugins_disable_cacheprovider(
                    &[t[3..].to_string()],
                    cfg.cacheprovider_disabled,
                );
            }
            _ if t.starts_with("-p") && t.len() > 2 => {
                cfg.cacheprovider_disabled = crate::cli_flags::plugins_disable_cacheprovider(
                    &[t[2..].to_string()],
                    cfg.cacheprovider_disabled,
                );
            }
            _ => {}
        }
        i += 1;
    }
}

pub fn read_config_full(
    root: &Path,
    override_ini: &[String],
    pytest_addopts: Option<&str>,
    allow_pytest_toml: bool,
) -> LastFailedConfig {
    let mut cfg = LastFailedConfig::default();
    let active = read_active_cfg_table_mode(root, allow_pytest_toml);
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
    let mut env_overrides = Vec::new();
    let mut env_toks = Vec::new();
    if let Some(env_raw) = pytest_addopts {
        env_toks = split_addopts(env_raw);
        let mut tmp_cfg = LastFailedConfig::default();
        apply_addopts(&mut tmp_cfg, &env_toks, &mut env_overrides);
    }
    let mut ov_addopts = None;
    for (k, v) in env_overrides
        .iter()
        .chain(override_ini.iter())
        .filter_map(|o| o.split_once('='))
    {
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
    let mut ignored_ov = Vec::new();
    if let Some(t) = file_toks {
        apply_addopts(&mut cfg, &t, &mut ignored_ov);
    }
    if !env_toks.is_empty() {
        apply_addopts(&mut cfg, &env_toks, &mut ignored_ov);
    }
    cfg
}

pub fn read_config_with_env(
    root: &Path,
    override_ini: &[String],
    pytest_addopts: Option<&str>,
) -> LastFailedConfig {
    read_config_full(root, override_ini, pytest_addopts, true)
}

pub fn read_config_from_explicit_file(
    root: &Path,
    config_file: &Path,
    override_ini: &[String],
) -> LastFailedConfig {
    let allow_pytest9 =
        crate::pytest_config::pytest_major_at_least_9(root, Some(config_file), None);
    let env_val = std::env::var("PYTEST_ADDOPTS").ok();
    read_config_from_explicit_file_mode(
        root,
        config_file,
        override_ini,
        env_val.as_deref(),
        allow_pytest9,
    )
}

pub fn read_config_from_explicit_file_mode(
    root: &Path,
    config_file: &Path,
    override_ini: &[String],
    pytest_addopts: Option<&str>,
    allow_pytest9: bool,
) -> LastFailedConfig {
    let mut cfg = LastFailedConfig::default();
    let active = read_explicit_cfg_table_mode(root, config_file, allow_pytest9);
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
    let mut env_overrides = Vec::new();
    let mut env_toks = Vec::new();
    if let Some(env_raw) = pytest_addopts {
        env_toks = split_addopts(env_raw);
        let mut tmp_cfg = LastFailedConfig::default();
        apply_addopts(&mut tmp_cfg, &env_toks, &mut env_overrides);
    }
    let mut ov_addopts = None;
    for (k, v) in env_overrides
        .iter()
        .chain(override_ini.iter())
        .filter_map(|o| o.split_once('='))
    {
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
    let mut ignored_ov = Vec::new();
    if let Some(t) = file_toks {
        apply_addopts(&mut cfg, &t, &mut ignored_ov);
    }
    if !env_toks.is_empty() {
        apply_addopts(&mut cfg, &env_toks, &mut ignored_ov);
    }
    cfg
}

pub fn read_config_for_runner(
    root: &Path,
    override_ini: &[String],
    python: Option<&Path>,
) -> LastFailedConfig {
    let allow_toml = python_supports_pytest_toml(root, python);
    let env_val = std::env::var("PYTEST_ADDOPTS").ok();
    read_config_full(root, override_ini, env_val.as_deref(), allow_toml)
}

pub fn read_config(root: &Path, override_ini: &[String]) -> LastFailedConfig {
    let env_val = std::env::var("PYTEST_ADDOPTS").ok();
    read_config_full(root, override_ini, env_val.as_deref(), true)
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

pub fn is_cacheprovider_disabled(lf_cfg: &LastFailedConfig, cli_plugins: &[String]) -> bool {
    crate::cli_flags::plugins_disable_cacheprovider(cli_plugins, lf_cfg.cacheprovider_disabled)
}

pub fn clear_caches(root: &Path, cache_dir: &str) {
    clear_caches_with_opts(root, cache_dir, true);
}

pub fn clear_caches_with_opts(root: &Path, cache_dir: &str, allow_pytest_cache: bool) {
    if allow_pytest_cache {
        let _ = std::fs::remove_dir_all(root.join(cache_dir).join("v"));
        let _ = std::fs::remove_dir_all(root.join(cache_dir).join("d"));
    }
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
    load_lastfailed_with_opts(root, cache_dir, true)
}

pub fn load_lastfailed_with_opts(
    root: &Path,
    cache_dir: &str,
    allow_pytest_cache: bool,
) -> BTreeSet<String> {
    let (rp, pp) = cache_paths(root, cache_dir);
    if !allow_pytest_cache {
        return parse_file(&rp).unwrap_or_default();
    }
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

/// Return true if `rel_posix` (relative to `base_for_rel`) is matched by `--ignore`
/// or `--ignore-glob` (resolved against `invocation_root`).
pub fn is_rel_ignored(
    invocation_root: &Path,
    base_for_rel: &Path,
    rel_posix: &str,
    ignores: &[String],
    ignore_globs: &[String],
) -> bool {
    let norm_rel = rel_posix.trim_start_matches("./").replace('\\', "/");
    let full = base_for_rel.join(&norm_rel);
    let abs_full = std::path::absolute(&full)
        .unwrap_or(full)
        .to_string_lossy()
        .replace('\\', "/");
    for ig in ignores {
        let ig_path = Path::new(ig.trim());
        let abs_ig = if ig_path.is_absolute() {
            std::path::absolute(ig_path).unwrap_or_else(|_| ig_path.to_path_buf())
        } else {
            std::path::absolute(invocation_root.join(ig_path))
                .unwrap_or_else(|_| invocation_root.join(ig_path))
        }
        .to_string_lossy()
        .replace('\\', "/");
        let abs_ig = abs_ig.trim_end_matches('/');
        if !abs_ig.is_empty() && (abs_full == abs_ig || abs_full.starts_with(&format!("{abs_ig}/")))
        {
            return true;
        }
    }
    let abs_inv_root =
        std::path::absolute(invocation_root).unwrap_or_else(|_| invocation_root.to_path_buf());
    for g in ignore_globs {
        let trimmed = g.trim();
        if trimmed.is_empty() {
            continue;
        }
        let abs_pat = if Path::new(trimmed).is_absolute() {
            std::path::absolute(Path::new(trimmed)).unwrap_or_else(|_| PathBuf::from(trimmed))
        } else {
            std::path::absolute(invocation_root.join(trimmed))
                .unwrap_or_else(|_| invocation_root.join(trimmed))
        }
        .to_string_lossy()
        .replace('\\', "/");
        if fnmatch_str(&abs_pat, &abs_full) {
            return true;
        }
        let mut cur = std::path::absolute(base_for_rel.join(&norm_rel))
            .unwrap_or_else(|_| base_for_rel.join(&norm_rel));
        while cur.pop() {
            if cur == abs_inv_root {
                break;
            }
            let cur_posix = cur.to_string_lossy().replace('\\', "/");
            if fnmatch_str(&abs_pat, &cur_posix) {
                return true;
            }
        }
    }
    false
}

pub fn plan_last_failed(
    root: &Path,
    targets: &[String],
    prev: &BTreeSet<String>,
    lfnf: &str,
) -> LastFailedPlan {
    plan_last_failed_for_roots(root, root, targets, prev, lfnf, &[], &[])
}

pub fn plan_last_failed_for_roots(
    invocation_root: &Path,
    lf_root: &Path,
    targets: &[String],
    prev: &BTreeSet<String>,
    lfnf: &str,
    ignores: &[String],
    ignore_globs: &[String],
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
    let nt: Vec<String> = targets.iter().map(|t| norm_rel(Some(lf_root), t)).collect();
    let (mut files, mut nodeids) = (BTreeSet::new(), BTreeSet::new());
    for entry in prev {
        let norm = normalize_nodeid(entry);
        let rel = norm.split_once("::").map_or(norm.as_str(), |(f, _)| f);
        let abs_file = lf_root.join(rel);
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
        if hit
            && abs_file.is_file()
            && !is_rel_ignored(invocation_root, lf_root, rel, ignores, ignore_globs)
        {
            let target_path = if lf_root == invocation_root {
                rel.to_string()
            } else {
                abs_file
                    .strip_prefix(invocation_root)
                    .map(|r| r.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_else(|_| abs_file.to_string_lossy().replace('\\', "/"))
            };
            files.insert(target_path);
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
    save_lastfailed_from_response_with_opts(root, cache_dir, prev, resp, true)
}

pub fn save_lastfailed_from_response_with_opts(
    root: &Path,
    cache_dir: &str,
    prev: &BTreeSet<String>,
    resp: &Value,
    allow_pytest_cache: bool,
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
    if let Err(err) = write_atomic(&rp, &buf) {
        eprintln!(
            "ryjin: warning: failed to update lastfailed cache at {}: {err}",
            rp.display()
        );
    }
    if allow_pytest_cache {
        if let Err(err) = write_atomic(&pp, &buf) {
            eprintln!(
                "ryjin: warning: failed to update lastfailed cache at {}: {err}",
                pp.display()
            );
        }
        let rc = root.join(cache_dir);
        let (gi, tag) = (rc.join(".gitignore"), rc.join("CACHEDIR.TAG"));
        if !gi.exists() {
            let _ = write_atomic(&gi, b"# Created by pytest automatically.\n*\n");
        }
        if !tag.exists() {
            let _ = write_atomic(&tag, b"Signature: 8a477f597d28d172789f06886806bc55\n");
        }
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
        let c_env = read_config_with_env(&d, &[], Some("--lf --lfnf=all -o cache_dir=.env_c"));
        assert!(c_env.last_failed && c_env.failed_first);
        assert_eq!(c_env.last_failed_no_failures, "all");
        assert_eq!(c_env.cache_dir, ".env_c");
        assert_eq!(c_env.maxfail, Some(2));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn config_skips_empty_native_tool_pytest_and_handles_pytest8_mode() {
        let d_nat = tmp("empty_tool_pytest");
        std::fs::write(d_nat.join("pyproject.toml"), "[tool.pytest]\n").unwrap();
        std::fs::write(
            d_nat.join("tox.ini"),
            "[pytest]\naddopts = --lf --lfnf=none\n",
        )
        .unwrap();
        let c_nat = read_config_full(&d_nat, &[], None, true);
        assert!(c_nat.last_failed);
        assert_eq!(c_nat.last_failed_no_failures, "none");
        assert!(c_nat.lfnf_explicit);
        let _ = std::fs::remove_dir_all(&d_nat);

        let d_p8 = tmp("pytest8_toml");
        std::fs::write(
            d_p8.join("pytest.toml"),
            "[pytest]\naddopts = \"--lf --lfnf=none\"\n",
        )
        .unwrap();
        std::fs::write(d_p8.join("pytest.ini"), "[pytest]\ncache_dir = .ini_c\n").unwrap();
        let c_p8 = read_config_full(&d_p8, &[], None, false);
        assert!(!c_p8.last_failed);
        assert!(!c_p8.lfnf_explicit);
        assert_eq!(c_p8.cache_dir, ".ini_c");
        let _ = std::fs::remove_dir_all(&d_p8);

        assert!(matches_pytest_python_files(
            "tests/test_a.py",
            "test_a.py",
            &["test_*.py".into()]
        ));
        assert!(!matches_pytest_python_files(
            "test_resources/helper.py",
            "helper.py",
            &["test_*.py".into()]
        ));
        assert!(matches_pytest_python_files(
            "checks/check_env.py",
            "check_env.py",
            &["check_*.py".into()]
        ));
        assert!(matches_pytest_python_files(
            "checks/foo.py",
            "foo.py",
            &["checks/*.py".into()]
        ));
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

    #[test]
    fn fnmatch_and_custom_toml_follow_pytest_semantics() {
        assert!(fnmatch_str("tests/*.py", "tests/sub/test_bad.py"));
        assert!(!fnmatch_str("tests/**/test_bad.py", "tests/test_bad.py"));
        assert!(fnmatch_str("tests/**/test_bad.py", "tests/sub/test_bad.py"));
        assert!(fnmatch_str("test_[ab]?.py", "test_a1.py"));
        assert!(!fnmatch_str("test_[!a].py", "test_a.py"));
        assert!(matches_pytest_python_files_path(
            Path::new("/repo/tests/sub/test_bad.py"),
            "tests/sub/test_bad.py",
            "test_bad.py",
            &["tests/*.py".into()],
        ));

        let d = tmp("custom_toml");
        let cfg_path = d.join("custom.toml");
        std::fs::write(
            &cfg_path,
            "[tool.pytest.ini_options]\naddopts = \"--lf --lfnf=none -p no:cacheprovider\"\npython_files = [\"check_*.py\"]\n",
        )
        .unwrap();
        let lf = read_config_from_explicit_file(&d, &cfg_path, &[]);
        assert!(lf.last_failed);
        assert_eq!(lf.last_failed_no_failures, "none");
        assert!(lf.cacheprovider_disabled);
        assert_eq!(
            read_active_python_files_for_runner(&d, Some(&cfg_path), &[], None),
            vec!["check_*.py".to_string()]
        );
        let _ = std::fs::remove_dir_all(&d);

        let d8 = tmp("native_tbl_gate");
        std::fs::write(
            d8.join("pyproject.toml"),
            "[tool.pytest]\npython_files = [\"alt_*.py\"]\n",
        )
        .unwrap();
        assert!(read_active_cfg_path_and_table_mode(&d8, false).1.is_none());
        let (p9, tbl9) = read_active_cfg_path_and_table_mode(&d8, true);
        assert_eq!(p9.as_deref(), Some(d8.join("pyproject.toml").as_path()));
        assert!(tbl9.is_some());
        let _ = std::fs::remove_dir_all(&d8);
    }
}
