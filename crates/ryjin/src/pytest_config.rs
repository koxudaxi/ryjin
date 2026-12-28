//! Unified active pytest configuration resolver matching pytest 8/9 precedence.

use crate::lastfailed::{self, LastFailedConfig};
use crate::reports::{self, ConfiguredReportOptions};
use rustc_hash::FxHashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

#[derive(Debug, Clone)]
pub struct ActivePytestSettings {
    pub active_config_path: Option<PathBuf>,
    pub invalid_explicit_config: Option<String>,
    pub effective_rootdir: PathBuf,
    pub addopts_tokens: Vec<String>,
    pub python_files: Vec<String>,
    pub testpaths: Option<Vec<String>>,
    pub norecursedirs_patterns: Vec<String>,
    pub norecursedirs: globset::GlobSet,
    pub configured_ignores: Vec<String>,
    pub configured_ignore_globs: Vec<String>,
    pub default_markexpr: Option<String>,
    pub doctest_active: bool,
    pub doctest_modules: bool,
    pub has_selection_filters: bool,
    pub has_active_external_plugins: bool,
    pub report_options: ConfiguredReportOptions,
    pub lastfailed_cfg: LastFailedConfig,
    pub scope_key: String,
    pub portable_scope_key: String,
    pub allow_pytest9: bool,
}

/// Split a shell-like option string using `heki_env::pytest_settings::shell_words`.
pub fn split_shlex_words(s: &str) -> Vec<String> {
    heki_env::pytest_settings::shell_words(s)
}

fn split_words(raw: &str) -> Vec<String> {
    split_shlex_words(raw)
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

fn tokens_enable_doctest(tokens: &[String]) -> (bool, bool) {
    let mut disabled = false;
    let mut enabled_any = false;
    let mut enabled_modules = false;
    let mut i = 0usize;
    while i < tokens.len() {
        let t = tokens[i].as_str();
        if t == "--doctest-modules" {
            enabled_any = true;
            enabled_modules = true;
        } else if t == "--doctest-continue-on-failure"
            || t == "--doctest-glob"
            || t.starts_with("--doctest-glob=")
        {
            enabled_any = true;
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
    (enabled_any && !disabled, enabled_modules && !disabled)
}

fn extract_rootdir_flag(tokens: &[String]) -> Option<String> {
    let mut found = None;
    let mut i = 0usize;
    while i < tokens.len() {
        let t = tokens[i].as_str();
        if t == "--" {
            break;
        }
        if t == "--rootdir" && i + 1 < tokens.len() {
            found = Some(tokens[i + 1].clone());
            i += 2;
            continue;
        }
        if let Some(v) = t.strip_prefix("--rootdir=") {
            found = Some(v.to_string());
        }
        i += 1;
    }
    found.filter(|s| !s.trim().is_empty())
}

fn extract_config_file_flag(tokens: &[String]) -> Option<PathBuf> {
    let mut found = None;
    let mut i = 0usize;
    while i < tokens.len() {
        let t = tokens[i].as_str();
        if t == "--" {
            break;
        }
        if matches!(t, "-c" | "--config-file") && i + 1 < tokens.len() {
            found = Some(PathBuf::from(&tokens[i + 1]));
            i += 2;
            continue;
        }
        if let Some(v) = t
            .strip_prefix("--config-file=")
            .or_else(|| t.strip_prefix("-c="))
        {
            found = Some(PathBuf::from(v));
        } else if let Some(v) = t.strip_prefix("-c")
            && !v.is_empty()
        {
            found = Some(PathBuf::from(v));
        }
        i += 1;
    }
    found
}

fn extract_ignore_flags(tokens: &[String]) -> (Vec<String>, Vec<String>) {
    let mut ignores = Vec::new();
    let mut ignore_globs = Vec::new();
    let mut i = 0usize;
    while i < tokens.len() {
        let t = tokens[i].as_str();
        if t == "--" {
            break;
        }
        if t == "--ignore" && i + 1 < tokens.len() {
            ignores.push(tokens[i + 1].clone());
            i += 2;
            continue;
        }
        if let Some(v) = t.strip_prefix("--ignore=") {
            ignores.push(v.to_string());
        } else if t == "--ignore-glob" && i + 1 < tokens.len() {
            ignore_globs.push(tokens[i + 1].clone());
            i += 2;
            continue;
        } else if let Some(v) = t.strip_prefix("--ignore-glob=") {
            ignore_globs.push(v.to_string());
        }
        i += 1;
    }
    (ignores, ignore_globs)
}

fn collect_plugin_flags(
    tokens: &[String],
    disable_autoload: &mut bool,
    disabled_keys: &mut std::collections::BTreeSet<String>,
) -> bool {
    let mut enabled_external = false;
    let mut i = 0usize;
    while i < tokens.len() {
        let t = tokens[i].as_str();
        if t == "--" {
            break;
        }
        if t == "--disable-plugin-autoload" {
            *disable_autoload = true;
            i += 1;
            continue;
        }
        let val = if t == "-p" && i + 1 < tokens.len() {
            i += 2;
            Some(tokens[i - 1].as_str())
        } else if let Some(v) = t.strip_prefix("-p=") {
            i += 1;
            Some(v)
        } else if let Some(v) = t.strip_prefix("-p")
            && !v.is_empty()
        {
            i += 1;
            Some(v)
        } else {
            i += 1;
            None
        };
        if let Some(v) = val {
            let trimmed = v.trim();
            if let Some(disabled) = trimmed.strip_prefix("no:") {
                let d = disabled.trim();
                if !d.is_empty() {
                    disabled_keys.insert(d.to_string());
                }
            } else if !trimmed.is_empty() {
                enabled_external = true;
                for vkey in crate::prefetch::plugin_key_variants(trimmed, "") {
                    disabled_keys
                        .retain(|k| !crate::prefetch::plugin_key_variants(k, "").contains(&vkey));
                }
            }
        }
    }
    enabled_external
}

fn same_dir(a: &Path, b: &Path) -> bool {
    let aa = std::path::absolute(a).unwrap_or_else(|_| a.to_path_buf());
    let ab = std::path::absolute(b).unwrap_or_else(|_| b.to_path_buf());
    if aa == ab {
        return true;
    }
    std::fs::canonicalize(&aa)
        .ok()
        .zip(std::fs::canonicalize(&ab).ok())
        .is_some_and(|(ca, cb)| ca == cb)
}

fn has_glob_meta(s: &str) -> bool {
    s.contains('*') || s.contains('?') || s.contains('[')
}

fn glob_segments_match(pat: &[&str], path: &[&str]) -> bool {
    if pat.is_empty() {
        return path.is_empty();
    }
    if pat[0] == "**" {
        if glob_segments_match(&pat[1..], path) {
            return true;
        }
        return !path.is_empty()
            && !path[0].starts_with('.')
            && glob_segments_match(pat, &path[1..]);
    }
    if path.is_empty() {
        return false;
    }
    if path[0].starts_with('.') && !pat[0].starts_with('.') {
        return false;
    }
    lastfailed::fnmatch_str(pat[0], path[0]) && glob_segments_match(&pat[1..], &path[1..])
}

fn lexical_normalize_path(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else if !matches!(
                    out.components().next_back(),
                    Some(Component::RootDir | Component::Prefix(_))
                ) {
                    out.push(comp);
                }
            }
            other => out.push(other),
        }
    }
    out
}

fn expand_testpaths_for_root(root: &Path, raw_entries: &[String]) -> Option<Vec<String>> {
    if raw_entries.is_empty() {
        return None;
    }
    let norm_root =
        lexical_normalize_path(&std::path::absolute(root).unwrap_or_else(|_| root.to_path_buf()));
    let mut matched: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut has_any_glob = false;
    let mut glob_pats: Vec<String> = Vec::new();
    for raw in raw_entries {
        let mut cleaned = raw.trim().replace('\\', "/");
        while let Some(rest) = cleaned.strip_prefix("./") {
            cleaned = rest.to_string();
        }
        let cleaned = cleaned.trim_end_matches('/');
        if cleaned.is_empty() || cleaned == "." {
            matched.insert(".".to_string());
            continue;
        }
        if has_glob_meta(cleaned) {
            has_any_glob = true;
            let norm_glob = lexical_normalize_path(Path::new(cleaned))
                .to_string_lossy()
                .replace('\\', "/");
            glob_pats.push(norm_glob);
            continue;
        }
        let joined = if Path::new(cleaned).is_absolute() {
            PathBuf::from(cleaned)
        } else {
            norm_root.join(cleaned)
        };
        let norm_abs = lexical_normalize_path(&std::path::absolute(&joined).unwrap_or(joined));
        if norm_abs.exists() {
            let rel = norm_abs
                .strip_prefix(&norm_root)
                .map(|r| r.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|_| norm_abs.to_string_lossy().replace('\\', "/"));
            let rel = rel.trim_end_matches('/');
            matched.insert(if rel.is_empty() {
                ".".to_string()
            } else {
                rel.to_string()
            });
        }
    }
    if has_any_glob {
        let walker = ignore::WalkBuilder::new(root)
            .hidden(false)
            .git_ignore(false)
            .filter_entry(|entry| {
                if entry.depth() == 0 {
                    return true;
                }
                !matches!(entry.file_name().to_string_lossy().as_ref(), ".git")
            })
            .build();
        let split_pats: Vec<Vec<&str>> = glob_pats
            .iter()
            .map(|p| p.split('/').filter(|s| !s.is_empty()).collect())
            .collect();
        for entry in walker.flatten() {
            if entry.depth() == 0 {
                continue;
            }
            let Ok(rel) = entry.path().strip_prefix(root) else {
                continue;
            };
            let rel_posix = rel.to_string_lossy().replace('\\', "/");
            let rel_segs: Vec<&str> = rel_posix.split('/').filter(|s| !s.is_empty()).collect();
            if split_pats.iter().any(|p| glob_segments_match(p, &rel_segs)) {
                matched.insert(rel_posix);
            }
        }
    }
    (!matched.is_empty()).then(|| matched.into_iter().collect())
}

fn tokens_have_selection_filters(tokens: &[String], override_inis: &[String]) -> bool {
    for tok in tokens {
        let t = tok.as_str();
        if matches!(
            t,
            "-k" | "-m"
                | "--deselect"
                | "--ignore"
                | "--ignore-glob"
                | "--lf"
                | "--last-failed"
                | "-x"
                | "--exitfirst"
                | "--maxfail"
                | "-p"
        ) || t.starts_with("-k=")
            || t.starts_with("-m=")
            || t.starts_with("--deselect=")
            || t.starts_with("--ignore=")
            || t.starts_with("--ignore-glob=")
            || t.starts_with("--maxfail=")
            || t.starts_with("-p=")
            || (t.starts_with("-p") && t.len() > 2)
        {
            return true;
        }
    }
    override_inis.iter().any(|ov| {
        ov.split_once('=').is_some_and(|(k, _)| {
            matches!(
                k.trim(),
                "python_files" | "testpaths" | "addopts" | "norecursedirs"
            )
        })
    })
}

fn effective_ini_list(
    table: Option<&toml::Table>,
    cfg_addopts_ov: &[String],
    env_ov: &[String],
    cli_ov: &[String],
    key: &str,
) -> Option<Vec<String>> {
    for src in [cli_ov, env_ov, cfg_addopts_ov] {
        for (k, v) in src.iter().rev().filter_map(|o| o.split_once('=')) {
            if k.trim() == key {
                return Some(split_words(v));
            }
        }
    }
    let val = table?.get(key)?;
    match val {
        toml::Value::Array(arr) => Some(
            arr.iter()
                .filter_map(toml::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .collect(),
        ),
        toml::Value::String(s) => Some(split_words(s)),
        other => Some(split_words(&other.to_string())),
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
    resolve_active_settings_with_rootdir(
        root,
        None,
        config_file,
        cli_override_ini,
        python,
        raw_cli_args,
    )
}

pub fn resolve_active_settings_with_rootdir(
    root: &Path,
    forced_rootdir: Option<&Path>,
    config_file: Option<&Path>,
    cli_override_ini: &[String],
    python: Option<&Path>,
    raw_cli_args: &[String],
) -> ActivePytestSettings {
    let allow_pytest9 = pytest_major_at_least_9(root, config_file, python);
    let env_raw = std::env::var("PYTEST_ADDOPTS").ok();
    resolve_active_settings_inner(
        root,
        forced_rootdir,
        config_file,
        cli_override_ini,
        env_raw.as_deref(),
        allow_pytest9,
        python,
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
    resolve_active_settings_inner(
        root,
        None,
        config_file,
        cli_override_ini,
        pytest_addopts,
        allow_pytest9,
        None,
        raw_cli_args,
    )
}

pub fn resolve_active_settings_with_env_and_rootdir(
    root: &Path,
    forced_rootdir: Option<&Path>,
    config_file: Option<&Path>,
    cli_override_ini: &[String],
    pytest_addopts: Option<&str>,
    allow_pytest9: bool,
    raw_cli_args: &[String],
) -> ActivePytestSettings {
    resolve_active_settings_inner(
        root,
        forced_rootdir,
        config_file,
        cli_override_ini,
        pytest_addopts,
        allow_pytest9,
        None,
        raw_cli_args,
    )
}

#[allow(clippy::too_many_arguments)]
fn resolve_active_settings_inner(
    root: &Path,
    forced_rootdir: Option<&Path>,
    config_file: Option<&Path>,
    cli_override_ini: &[String],
    pytest_addopts: Option<&str>,
    allow_pytest9: bool,
    python: Option<&Path>,
    raw_cli_args: &[String],
) -> ActivePytestSettings {
    let env_toks = pytest_addopts.map(split_words).unwrap_or_default();
    let env_ov = extract_override_inis(&env_toks);
    let env_cfg_file = extract_config_file_flag(&env_toks);
    let effective_config_file: Option<PathBuf> =
        config_file.map(Path::to_path_buf).or(env_cfg_file);

    let heki_settings =
        heki_env::pytest_settings::resolve_pytest_settings(root, effective_config_file.as_deref());
    let mut invalid_explicit_config: Option<String> = None;
    let (active_config_path, table, cfg_rootdir) = if let Some(ref cf) = effective_config_file {
        let joined = if cf.is_absolute() {
            cf.to_path_buf()
        } else {
            root.join(cf)
        };
        let full = std::path::absolute(&joined).unwrap_or(joined);
        if !full.is_file() || std::fs::read(&full).is_err() {
            invalid_explicit_config = Some(format!(
                "ERROR: Config file '{}' not found or unreadable. Check your '-c/--config-file' option.",
                full.display()
            ));
        }
        let tbl = lastfailed::read_explicit_cfg_table_mode(root, &full, allow_pytest9);
        (Some(full), tbl, heki_settings.rootdir.clone())
    } else if !allow_pytest9
        && heki_settings.format == Some(heki_env::pytest_settings::PytestFormat::Toml)
    {
        let (path, tbl) = lastfailed::read_active_cfg_path_and_table_mode(root, false);
        (path, tbl, root.to_path_buf())
    } else {
        let tbl = lastfailed::read_active_cfg_path_and_table_mode(root, allow_pytest9).1;
        (
            heki_settings.config_path.clone(),
            tbl,
            heki_settings.rootdir.clone(),
        )
    };

    let ov_addopts = cli_override_ini
        .iter()
        .rev()
        .chain(env_ov.iter().rev())
        .filter_map(|o| o.split_once('='))
        .find(|(k, _)| k.trim() == "addopts")
        .map(|(_, v)| split_words(v));

    let cfg_addopts_toks = ov_addopts.unwrap_or_else(|| {
        if allow_pytest9
            || heki_settings.format != Some(heki_env::pytest_settings::PytestFormat::Toml)
        {
            heki_settings.addopts()
        } else {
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
        }
    });
    let cfg_addopts_ov = extract_override_inis(&cfg_addopts_toks);

    let mut addopts_tokens = cfg_addopts_toks;
    addopts_tokens.extend(env_toks);
    let (configured_ignores, configured_ignore_globs) = extract_ignore_flags(&addopts_tokens);
    let has_env_plugins = std::env::var("PYTEST_PLUGINS")
        .ok()
        .is_some_and(|v| !v.trim().is_empty());
    let mut disable_autoload = false;
    let mut disabled_keys = std::collections::BTreeSet::new();
    let enabled_in_addopts =
        collect_plugin_flags(&addopts_tokens, &mut disable_autoload, &mut disabled_keys);
    let enabled_in_cli =
        collect_plugin_flags(raw_cli_args, &mut disable_autoload, &mut disabled_keys);
    let has_autoload_altering = !disable_autoload
        && crate::prefetch::has_collection_altering_autoload_plugins(root, python, &disabled_keys);
    let has_active_external_plugins =
        has_env_plugins || enabled_in_addopts || enabled_in_cli || has_autoload_altering;

    let cli_rootdir = forced_rootdir
        .map(Path::to_path_buf)
        .or_else(|| extract_rootdir_flag(raw_cli_args).map(PathBuf::from))
        .or_else(|| extract_rootdir_flag(&addopts_tokens).map(PathBuf::from));
    let effective_rootdir = match cli_rootdir {
        Some(rd) => {
            let joined = if rd.is_absolute() { rd } else { root.join(rd) };
            std::path::absolute(&joined).unwrap_or(joined)
        }
        None => cfg_rootdir,
    };

    let use_heki_settings = allow_pytest9
        || heki_settings.format != Some(heki_env::pytest_settings::PytestFormat::Toml);
    let effective_heki = if use_heki_settings {
        let mut all_ov: Vec<&str> = Vec::new();
        for ov in cfg_addopts_ov.iter().chain(&env_ov).chain(cli_override_ini) {
            all_ov.push(ov.as_str());
        }
        heki_settings.clone().with_overrides(all_ov).ok()
    } else {
        None
    };

    let python_files = effective_heki
        .as_ref()
        .and_then(|s| s.python_files())
        .filter(|v| !v.is_empty())
        .or_else(|| {
            effective_ini_list(
                table.as_ref(),
                &cfg_addopts_ov,
                &env_ov,
                cli_override_ini,
                "python_files",
            )
            .filter(|v| !v.is_empty())
        })
        .or_else(|| {
            table
                .as_ref()
                .and_then(|t| read_table_string_list(t, "python_files"))
        })
        .unwrap_or_else(|| vec!["test_*.py".into(), "*_test.py".into()]);

    let norecursedirs_patterns = effective_heki
        .as_ref()
        .and_then(|s| s.norecursedirs())
        .filter(|v| !v.is_empty())
        .or_else(|| {
            effective_ini_list(
                table.as_ref(),
                &cfg_addopts_ov,
                &env_ov,
                cli_override_ini,
                "norecursedirs",
            )
            .filter(|v| !v.is_empty())
        })
        .unwrap_or_else(|| {
            [
                ".*", "build", "dist", "CVS", "_darcs", "{arch}", "*.egg", "venv",
            ]
            .into_iter()
            .map(str::to_string)
            .collect()
        });
    let norecursedirs = crate::collector::build_norecursedirs_globset(&norecursedirs_patterns);

    let raw_testpaths = effective_heki
        .as_ref()
        .map(|s| s.testpaths())
        .filter(|v| !v.is_empty())
        .or_else(|| {
            effective_ini_list(
                table.as_ref(),
                &cfg_addopts_ov,
                &env_ov,
                cli_override_ini,
                "testpaths",
            )
            .filter(|v| !v.is_empty())
        });
    // Match pytest `Config._decide_args`: apply `testpaths` only when invocation dir == rootdir.
    let testpaths = if same_dir(root, &effective_rootdir) {
        raw_testpaths.and_then(|entries| expand_testpaths_for_root(root, &entries))
    } else {
        None
    };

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
    let (doc_flags_any, doctest_modules) = tokens_enable_doctest(&combined_doc_toks);
    let doctest_active = doctest_ini || doc_flags_any;
    let has_selection_filters = tokens_have_selection_filters(&addopts_tokens, cli_override_ini);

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

    let lastfailed_cfg = if let Some(ref cf) = effective_config_file {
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
    let mut portable_hasher = blake3::Hasher::new();
    if let Some(ref p) = active_config_path {
        hasher.update(p.to_string_lossy().as_bytes());
        hasher.update(b"\x1e");
        let p_rel = p
            .strip_prefix(root)
            .map(|r| r.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| p.to_string_lossy().replace('\\', "/"));
        portable_hasher.update(p_rel.as_bytes());
        portable_hasher.update(b"\x1e");
        if let Ok(bytes) = std::fs::read(p) {
            hasher.update(&bytes);
            portable_hasher.update(&bytes);
        }
    }
    hasher.update(b"\0");
    portable_hasher.update(b"\0");
    hasher.update(effective_rootdir.to_string_lossy().as_bytes());
    let rd_rel = effective_rootdir
        .strip_prefix(root)
        .map(|r| r.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| effective_rootdir.to_string_lossy().replace('\\', "/"));
    portable_hasher.update(rd_rel.as_bytes());
    hasher.update(b"\0");
    portable_hasher.update(b"\0");
    let mut tail_hasher = blake3::Hasher::new();
    for pf in &python_files {
        tail_hasher.update(pf.as_bytes());
        tail_hasher.update(b"\n");
    }
    tail_hasher.update(b"\0");
    for nr in &norecursedirs_patterns {
        tail_hasher.update(nr.as_bytes());
        tail_hasher.update(b"\n");
    }
    tail_hasher.update(b"\0");
    if let Some(ref tps) = testpaths {
        for tp in tps {
            tail_hasher.update(tp.as_bytes());
            tail_hasher.update(b"\n");
        }
    }
    tail_hasher.update(b"\0");
    tail_hasher.update(&[u8::from(doctest_active), u8::from(doctest_modules)]);
    tail_hasher.update(b"\0");
    for tok in &addopts_tokens {
        tail_hasher.update(tok.as_bytes());
        tail_hasher.update(b"\x1f");
    }
    tail_hasher.update(b"\0");
    for ov in cli_override_ini {
        tail_hasher.update(ov.as_bytes());
        tail_hasher.update(b"\x1f");
    }
    tail_hasher.update(b"\0");
    let mut ri = 0usize;
    while ri < raw_cli_args.len() {
        let a = raw_cli_args[ri].as_str();
        if matches!(a, "-p" | "--rootdir" | "--import-mode" | "--doctest-glob") {
            tail_hasher.update(a.as_bytes());
            tail_hasher.update(b"\x1f");
            if let Some(v) = raw_cli_args.get(ri + 1) {
                tail_hasher.update(v.as_bytes());
                tail_hasher.update(b"\x1f");
            }
            ri += 2;
            continue;
        }
        if a.starts_with("-p")
            || a.starts_with("--rootdir=")
            || a.starts_with("--import-mode=")
            || a.starts_with("--doctest-")
        {
            tail_hasher.update(a.as_bytes());
            tail_hasher.update(b"\x1f");
        }
        ri += 1;
    }
    tail_hasher.update(b"\0");
    tail_hasher.update(
        std::env::var("PYTEST_PLUGINS")
            .unwrap_or_default()
            .as_bytes(),
    );
    tail_hasher.update(&[u8::from(
        std::env::var_os("PYTEST_DISABLE_PLUGIN_AUTOLOAD").is_some_and(|v| !v.is_empty()),
    )]);
    let tail_digest = tail_hasher.finalize();
    hasher.update(tail_digest.as_bytes());
    portable_hasher.update(tail_digest.as_bytes());
    let scope_key = hasher.finalize().to_hex()[..16].to_string();
    let portable_scope_key = portable_hasher.finalize().to_hex()[..16].to_string();

    ActivePytestSettings {
        active_config_path,
        invalid_explicit_config,
        effective_rootdir,
        addopts_tokens,
        python_files,
        testpaths,
        norecursedirs_patterns,
        norecursedirs,
        configured_ignores,
        configured_ignore_globs,
        default_markexpr,
        doctest_active,
        doctest_modules,
        has_selection_filters,
        has_active_external_plugins,
        report_options,
        lastfailed_cfg,
        scope_key,
        portable_scope_key,
        allow_pytest9,
    }
}

/// Last-failed planner that normalizes explicit targets against `invocation_root`
/// and restricts implicit cached failures to active discovery settings.
#[allow(clippy::too_many_arguments)]
pub fn plan_last_failed_scoped(
    invocation_root: &Path,
    lf_root: &Path,
    targets: &[String],
    prev: &std::collections::BTreeSet<String>,
    lfnf: &str,
    ignores: &[String],
    ignore_globs: &[String],
    python_files: Option<&[String]>,
    testpaths: Option<&[String]>,
    doctest_modules: bool,
) -> lastfailed::LastFailedPlan {
    let fallback = || {
        if lfnf == "none" {
            lastfailed::LastFailedPlan::DeselectAll
        } else {
            lastfailed::LastFailedPlan::RunAll
        }
    };
    if prev.is_empty() {
        return fallback();
    }
    let resolved_targets: Vec<(PathBuf, Option<String>)> = targets
        .iter()
        .map(|raw| {
            let (f_part, suffix) = match raw.split_once("::") {
                Some((a, b)) => (a, Some(format!("::{b}"))),
                None => (raw.as_str(), None),
            };
            let cleaned = if f_part.is_empty() { "." } else { f_part };
            let p = Path::new(cleaned);
            let full = if p.is_absolute() {
                p.to_path_buf()
            } else {
                invocation_root.join(p)
            };
            (std::path::absolute(&full).unwrap_or(full), suffix)
        })
        .collect();
    let inv_abs =
        std::path::absolute(invocation_root).unwrap_or_else(|_| invocation_root.to_path_buf());
    let inv_canon = std::fs::canonicalize(&inv_abs).ok();
    let default_pats = vec!["test_*.py".to_string(), "*_test.py".to_string()];
    let py_pats = python_files.unwrap_or(&default_pats);
    let (mut files, mut nodeids) = (
        std::collections::BTreeSet::new(),
        std::collections::BTreeSet::new(),
    );
    for entry in prev {
        let norm = lastfailed::normalize_nodeid(entry);
        let (rel, entry_suffix) = match norm.split_once("::") {
            Some((f, s)) => (f, format!("::{s}")),
            None => (norm.as_str(), String::new()),
        };
        let mut abs_file =
            std::path::absolute(lf_root.join(rel)).unwrap_or_else(|_| lf_root.join(rel));
        if !abs_file.is_file() && !same_dir(lf_root, invocation_root) {
            let inv_cand = std::path::absolute(invocation_root.join(rel))
                .unwrap_or_else(|_| invocation_root.join(rel));
            if inv_cand.is_file() {
                abs_file = inv_cand;
            }
        }
        if !abs_file.is_file() {
            continue;
        }
        let abs_canon = std::fs::canonicalize(&abs_file).ok();
        let hit = if resolved_targets.is_empty() {
            let inv_rel = abs_file
                .strip_prefix(&inv_abs)
                .ok()
                .or_else(|| {
                    inv_canon
                        .as_deref()
                        .zip(abs_canon.as_deref())
                        .and_then(|(ic, ac)| ac.strip_prefix(ic).ok())
                })
                .map(|r| r.to_string_lossy().replace('\\', "/"));
            let Some(inv_rel) = inv_rel else {
                continue;
            };
            let fname = abs_file.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let exact_testpath_file = testpaths.is_some_and(|tps| {
                tps.iter().any(|raw| {
                    let tp = raw.trim().trim_start_matches("./").trim_end_matches('/');
                    tp == inv_rel
                })
            });
            crate::affected::rel_in_testpaths(&inv_rel, testpaths)
                && (exact_testpath_file
                    || lastfailed::matches_pytest_python_files_path(
                        &abs_file, &inv_rel, fname, py_pats,
                    )
                    || (doctest_modules && fname != "setup.py" && fname != "__main__.py"))
        } else {
            let inv_rel_opt = abs_file
                .strip_prefix(&inv_abs)
                .ok()
                .or_else(|| {
                    inv_canon
                        .as_deref()
                        .zip(abs_canon.as_deref())
                        .and_then(|(ic, ac)| ac.strip_prefix(ic).ok())
                })
                .map(|r| r.to_string_lossy().replace('\\', "/"));
            let fname = abs_file.file_name().and_then(|n| n.to_str()).unwrap_or("");
            resolved_targets.iter().any(|(t_abs, t_suf)| {
                let t_canon = std::fs::canonicalize(t_abs).ok();
                let same_file = abs_file == *t_abs
                    || abs_canon
                        .as_deref()
                        .zip(t_canon.as_deref())
                        .is_some_and(|(a, b)| a == b);
                let inside_dir = t_abs.is_dir()
                    && (abs_file.starts_with(t_abs)
                        || abs_canon
                            .as_deref()
                            .zip(t_canon.as_deref())
                            .is_some_and(|(a, b)| a.starts_with(b)));
                let dir_descendant_ok = inside_dir
                    && inv_rel_opt.as_deref().is_some_and(|inv_rel| {
                        lastfailed::matches_pytest_python_files_path(
                            &abs_file, inv_rel, fname, py_pats,
                        ) || (doctest_modules && fname != "setup.py" && fname != "__main__.py")
                    });
                match t_suf {
                    Some(ts) => {
                        same_file
                            && (entry_suffix == *ts
                                || entry_suffix
                                    .strip_prefix(ts.as_str())
                                    .is_some_and(|r| r.starts_with("::") || r.starts_with('[')))
                    }
                    None => same_file || dir_descendant_ok,
                }
            })
        };
        if hit && !lastfailed::is_rel_ignored(invocation_root, lf_root, rel, ignores, ignore_globs)
        {
            let target_path = if same_dir(lf_root, invocation_root) {
                rel.to_string()
            } else {
                abs_file
                    .strip_prefix(&inv_abs)
                    .map(|r| r.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_else(|_| abs_file.to_string_lossy().replace('\\', "/"))
            };
            files.insert(target_path);
            nodeids.insert(norm);
        }
    }
    if !nodeids.is_empty() {
        lastfailed::LastFailedPlan::Selected {
            target_files: files.into_iter().collect(),
            nodeids: nodeids.into_iter().collect(),
        }
    } else if !targets.is_empty() {
        lastfailed::LastFailedPlan::RunAll
    } else {
        fallback()
    }
}
