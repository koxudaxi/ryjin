//! Unified active pytest configuration resolver matching pytest 8/9 precedence.

use crate::lastfailed::{self, LastFailedConfig};
use crate::reports::{self, ConfiguredReportOptions};
use rustc_hash::FxHashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

#[derive(Debug, Clone)]
pub struct ActivePytestSettings {
    pub active_config_path: Option<PathBuf>,
    pub effective_rootdir: PathBuf,
    pub addopts_tokens: Vec<String>,
    pub python_files: Vec<String>,
    pub testpaths: Option<Vec<String>>,
    pub default_markexpr: Option<String>,
    pub doctest_active: bool,
    pub report_options: ConfiguredReportOptions,
    pub lastfailed_cfg: LastFailedConfig,
    pub scope_key: String,
    pub allow_pytest9: bool,
}

fn split_words(raw: &str) -> Vec<String> {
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

fn needs_pytest_version_probe(root: &Path, config_file: Option<&Path>) -> bool {
    if let Some(cf) = config_file {
        let full = if cf.is_absolute() {
            cf.to_path_buf()
        } else {
            root.join(cf)
        };
        if full.extension().and_then(|e| e.to_str()) == Some("toml") {
            if full.file_name().and_then(|n| n.to_str()) == Some("pyproject.toml") {
                return pyproject_has_native_tool_pytest(&full);
            }
            return true;
        }
        return false;
    }
    if root.join("pytest.toml").is_file() || root.join(".pytest.toml").is_file() {
        return true;
    }
    pyproject_has_native_tool_pytest(&root.join("pyproject.toml"))
}

fn pyproject_has_native_tool_pytest(path: &Path) -> bool {
    let Ok(txt) = std::fs::read_to_string(path) else {
        return false;
    };
    let Ok(doc) = toml::from_str::<toml::Table>(&txt) else {
        return false;
    };
    let Some(pt) = doc
        .get("tool")
        .and_then(|v| v.get("pytest"))
        .and_then(toml::Value::as_table)
    else {
        return false;
    };
    !pt.is_empty() && !pt.contains_key("ini_options")
}

pub fn pytest_major_at_least_9(
    root: &Path,
    config_file: Option<&Path>,
    python: Option<&Path>,
) -> bool {
    if !needs_pytest_version_probe(root, config_file) {
        return true;
    }
    static CACHE: OnceLock<Mutex<FxHashMap<String, bool>>> = OnceLock::new();
    let py = crate::daemon::resolve_python(root, python);
    let key = py.to_string_lossy().into_owned();
    if let Some(cached) = CACHE
        .get_or_init(|| Mutex::new(FxHashMap::default()))
        .lock()
        .ok()
        .and_then(|m| m.get(&key).copied())
    {
        return cached;
    }
    let mut cmd = std::process::Command::new(&py);
    crate::daemon::configure_python_child_env(&mut cmd, &py);
    let is_9 = cmd
        .args([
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
        .is_some_and(|major| major >= 9);
    if let Ok(mut m) = CACHE
        .get_or_init(|| Mutex::new(FxHashMap::default()))
        .lock()
    {
        m.insert(key, is_9);
    }
    is_9
}

fn read_table_string_list(tbl: &toml::Table, key: &str) -> Option<Vec<String>> {
    let val = tbl.get(key)?;
    let items: Vec<String> = match val.as_array() {
        Some(a) => a
            .iter()
            .filter_map(|x| x.as_str().map(str::trim))
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect(),
        None => val
            .as_str()
            .map(|s| {
                split_words(s)
                    .into_iter()
                    .filter(|x| !x.is_empty())
                    .collect()
            })
            .unwrap_or_default(),
    };
    (!items.is_empty()).then_some(items)
}

fn extract_override_inis(tokens: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < tokens.len() {
        let t = tokens[i].as_str();
        if matches!(t, "-o" | "--override-ini") && i + 1 < tokens.len() {
            out.push(tokens[i + 1].clone());
            i += 2;
            continue;
        }
        if let Some(v) = t.strip_prefix("--override-ini=") {
            out.push(v.to_string());
        } else if let Some(v) = t.strip_prefix("-o")
            && !v.is_empty()
        {
            out.push(v.to_string());
        }
        i += 1;
    }
    out
}

fn extract_default_markexpr(tokens: &[String]) -> Option<String> {
    let mut found = None;
    let mut i = 0usize;
    while i < tokens.len() {
        let t = tokens[i].as_str();
        if t == "-m" && i + 1 < tokens.len() {
            found = Some(tokens[i + 1].clone());
            i += 2;
            continue;
        }
        if let Some(v) = t.strip_prefix("-m=") {
            found = Some(v.to_string());
        } else if let Some(v) = t.strip_prefix("-m")
            && !v.is_empty()
        {
            found = Some(v.to_string());
        }
        i += 1;
    }
    found.filter(|s| !s.trim().is_empty())
}

fn tokens_enable_doctest(tokens: &[String]) -> bool {
    let mut disabled = false;
    let mut enabled = false;
    let mut i = 0usize;
    while i < tokens.len() {
        let t = tokens[i].as_str();
        if t == "--doctest-modules"
            || t == "--doctest-continue-on-failure"
            || t == "--doctest-glob"
            || t.starts_with("--doctest-glob=")
        {
            enabled = true;
        } else if t == "-p" && i + 1 < tokens.len() {
            let v = tokens[i + 1].trim();
            if v == "no:doctest" {
                disabled = true;
            } else if v == "doctest" {
                disabled = false;
            }
            i += 2;
            continue;
        } else if let Some(v) = t
            .strip_prefix("-p=")
            .or_else(|| t.strip_prefix("-p"))
            .filter(|v| !v.is_empty())
        {
            if v.trim() == "no:doctest" {
                disabled = true;
            } else if v.trim() == "doctest" {
                disabled = false;
            }
        }
        i += 1;
    }
    enabled && !disabled
}

fn rebase_testpath(root: &Path, effective_rootdir: &Path, raw: &str) -> String {
    let cleaned = raw.trim().trim_start_matches("./").trim_end_matches('/');
    if cleaned.is_empty() || cleaned == "." {
        if effective_rootdir == root {
            return ".".to_string();
        }
        return effective_rootdir
            .strip_prefix(root)
            .map(|r| {
                let s = r.to_string_lossy().replace('\\', "/");
                if s.is_empty() { ".".to_string() } else { s }
            })
            .unwrap_or_else(|_| effective_rootdir.to_string_lossy().replace('\\', "/"));
    }
    let abs = if Path::new(cleaned).is_absolute() {
        PathBuf::from(cleaned)
    } else {
        effective_rootdir.join(cleaned)
    };
    let abs_norm = std::path::absolute(&abs).unwrap_or(abs);
    if let Ok(rel) = abs_norm.strip_prefix(root) {
        let s = rel.to_string_lossy().replace('\\', "/");
        let s = s.trim_end_matches('/');
        if s.is_empty() {
            ".".to_string()
        } else {
            s.to_string()
        }
    } else if let (Ok(ca), Ok(cr)) = (
        std::fs::canonicalize(&abs_norm),
        std::fs::canonicalize(root),
    ) && let Ok(rel) = ca.strip_prefix(&cr)
    {
        let s = rel.to_string_lossy().replace('\\', "/");
        let s = s.trim_end_matches('/');
        if s.is_empty() {
            ".".to_string()
        } else {
            s.to_string()
        }
    } else {
        abs_norm.to_string_lossy().replace('\\', "/")
    }
}

fn effective_ini_value(
    table: Option<&toml::Table>,
    cfg_addopts_ov: &[String],
    env_ov: &[String],
    cli_ov: &[String],
    key: &str,
) -> Option<String> {
    for src in [cli_ov, env_ov, cfg_addopts_ov] {
        for (k, v) in src.iter().rev().filter_map(|o| o.split_once('=')) {
            if k.trim() == key {
                return Some(v.to_string());
            }
        }
    }
    let val = table?.get(key)?;
    match val {
        toml::Value::String(s) => Some(s.clone()),
        toml::Value::Array(arr) => {
            let items: Vec<&str> = arr.iter().filter_map(toml::Value::as_str).collect();
            Some(items.join(" "))
        }
        other => Some(other.to_string()),
    }
}

pub fn resolve_active_settings(
    root: &Path,
    config_file: Option<&Path>,
    cli_override_ini: &[String],
    python: Option<&Path>,
    raw_cli_args: &[String],
) -> ActivePytestSettings {
    let allow_pytest9 = pytest_major_at_least_9(root, config_file, python);
    let env_raw = std::env::var("PYTEST_ADDOPTS").ok();
    resolve_active_settings_with_env(
        root,
        config_file,
        cli_override_ini,
        env_raw.as_deref(),
        allow_pytest9,
        raw_cli_args,
    )
}

pub fn resolve_active_settings_with_env(
    root: &Path,
    config_file: Option<&Path>,
    cli_override_ini: &[String],
    pytest_addopts: Option<&str>,
    allow_pytest9: bool,
    raw_cli_args: &[String],
) -> ActivePytestSettings {
    let (active_config_path, table, effective_rootdir) = if let Some(cf) = config_file {
        let joined = if cf.is_absolute() {
            cf.to_path_buf()
        } else {
            root.join(cf)
        };
        let full = std::path::absolute(&joined).unwrap_or(joined);
        let rootdir = full.parent().unwrap_or(root).to_path_buf();
        let tbl = lastfailed::read_explicit_cfg_table_mode(root, &full, allow_pytest9);
        (Some(full), tbl, rootdir)
    } else {
        let (path, tbl) = lastfailed::read_active_cfg_path_and_table_mode(root, allow_pytest9);
        (path, tbl, root.to_path_buf())
    };

    let env_toks = pytest_addopts.map(split_words).unwrap_or_default();
    let env_ov = extract_override_inis(&env_toks);

    let ov_addopts = cli_override_ini
        .iter()
        .rev()
        .chain(env_ov.iter().rev())
        .filter_map(|o| o.split_once('='))
        .find(|(k, _)| k.trim() == "addopts")
        .map(|(_, v)| split_words(v));

    let cfg_addopts_toks = ov_addopts.unwrap_or_else(|| {
        table
            .as_ref()
            .and_then(|t| t.get("addopts"))
            .map(|v| match v.as_array() {
                Some(a) => a
                    .iter()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect(),
                None => v.as_str().map(split_words).unwrap_or_default(),
            })
            .unwrap_or_default()
    });
    let cfg_addopts_ov = extract_override_inis(&cfg_addopts_toks);

    let mut addopts_tokens = cfg_addopts_toks;
    addopts_tokens.extend(env_toks);

    let python_files = effective_ini_value(
        table.as_ref(),
        &cfg_addopts_ov,
        &env_ov,
        cli_override_ini,
        "python_files",
    )
    .map(|s| split_words(&s))
    .filter(|v| !v.is_empty())
    .or_else(|| {
        table
            .as_ref()
            .and_then(|t| read_table_string_list(t, "python_files"))
    })
    .unwrap_or_else(|| vec!["test_*.py".into(), "*_test.py".into()]);

    let testpaths = effective_ini_value(
        table.as_ref(),
        &cfg_addopts_ov,
        &env_ov,
        cli_override_ini,
        "testpaths",
    )
    .map(|s| {
        split_words(&s)
            .into_iter()
            .map(|tp| rebase_testpath(root, &effective_rootdir, &tp))
            .collect::<Vec<_>>()
    })
    .filter(|v| !v.is_empty());

    let default_markexpr = extract_default_markexpr(&addopts_tokens);

    let doctest_ini = ["doctest_optionflags", "doctest_encoding"].iter().any(|k| {
        effective_ini_value(
            table.as_ref(),
            &cfg_addopts_ov,
            &env_ov,
            cli_override_ini,
            k,
        )
        .is_some_and(|v| !v.trim().is_empty())
    });
    let mut combined_doc_toks = addopts_tokens.clone();
    combined_doc_toks.extend(raw_cli_args.iter().cloned());
    let doctest_active = doctest_ini || tokens_enable_doctest(&combined_doc_toks);

    let junit_suite_name = effective_ini_value(
        table.as_ref(),
        &cfg_addopts_ov,
        &env_ov,
        cli_override_ini,
        "junit_suite_name",
    )
    .map(|s| s.trim().to_string())
    .filter(|s| !s.is_empty())
    .unwrap_or_else(|| "pytest".to_string());
    let (junitxml, ctrf) = reports::extract_report_paths_from_tokens(&addopts_tokens);
    let report_options = ConfiguredReportOptions {
        junit_suite_name,
        junitxml,
        ctrf,
    };

    let lastfailed_cfg = if let Some(cf) = config_file {
        lastfailed::read_config_from_explicit_file_mode(
            root,
            cf,
            cli_override_ini,
            pytest_addopts,
            allow_pytest9,
        )
    } else {
        lastfailed::read_config_full(root, cli_override_ini, pytest_addopts, allow_pytest9)
    };

    let mut hasher = blake3::Hasher::new();
    if let Some(ref p) = active_config_path {
        hasher.update(p.to_string_lossy().as_bytes());
    }
    hasher.update(b"\0");
    hasher.update(effective_rootdir.to_string_lossy().as_bytes());
    hasher.update(b"\0");
    for pf in &python_files {
        hasher.update(pf.as_bytes());
        hasher.update(b"\n");
    }
    hasher.update(b"\0");
    if let Some(ref tps) = testpaths {
        for tp in tps {
            hasher.update(tp.as_bytes());
            hasher.update(b"\n");
        }
    }
    hasher.update(b"\0");
    hasher.update(&[u8::from(doctest_active)]);
    let scope_key = hasher.finalize().to_hex()[..16].to_string();

    ActivePytestSettings {
        active_config_path,
        effective_rootdir,
        addopts_tokens,
        python_files,
        testpaths,
        default_markexpr,
        doctest_active,
        report_options,
        lastfailed_cfg,
        scope_key,
        allow_pytest9,
    }
}
