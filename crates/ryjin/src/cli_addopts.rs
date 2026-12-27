//! Pre-merge resolution of pytest config `addopts` and `PYTEST_ADDOPTS`
//! using POSIX `shlex` tokenization before constructing `RunMode` / `RunConfig`.

use crate::cli::{self, RunMode};
use crate::lastfailed;
use crate::pytest_config;
use anyhow::Result;
use std::fmt;
use std::path::{Path, PathBuf};

/// Structured CLI usage / invalid-flag / passthrough-conflict error (exit code 4).
#[derive(Debug, Clone)]
pub struct CliUsageError(pub String);

impl fmt::Display for CliUsageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CliUsageError {}

pub fn usage_err(msg: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(CliUsageError(msg.into()))
}

pub fn format_usage_error(msg: &str) -> String {
    let trimmed = msg.trim();
    if trimmed.starts_with("ERROR:") {
        trimmed.to_string()
    } else {
        format!("ERROR: {trimmed}")
    }
}

pub fn pytest_usage_err(msg: &str) -> anyhow::Error {
    usage_err(format_usage_error(msg))
}

#[derive(Debug, Clone)]
pub struct MergedRunArgs {
    pub merged_args: Vec<String>,
    pub addopts_prefix_len: usize,
    pub config_addopts: Vec<String>,
    pub env_addopts: Vec<String>,
    pub effective_root: PathBuf,
}

/// Tokenize a shell-like option string using `heki_env::pytest_settings::shell_words`.
pub fn shlex_split(raw: &str) -> Vec<String> {
    heki_env::pytest_settings::shell_words(raw)
}

/// Extract the last `-c` / `--config-file` option value from tokenized arguments (before `--`).
pub fn extract_config_file_from_tokens(tokens: &[String]) -> Option<PathBuf> {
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
            if !v.is_empty() {
                found = Some(PathBuf::from(v));
            }
        } else if let Some(v) = t.strip_prefix("-c")
            && !v.is_empty()
        {
            found = Some(PathBuf::from(v));
        }
        i += 1;
    }
    found
}

/// Tokenize `raw` with POSIX `shlex` rules and extract any explicit `-c` / `--config-file`.
pub fn extract_config_file_from_str(raw: &str) -> Option<PathBuf> {
    let toks = shlex_split(raw);
    extract_config_file_from_tokens(&toks)
}

pub fn extract_root_override(tokens: &[String]) -> Option<PathBuf> {
    let mut found = None;
    let mut i = 0usize;
    while i < tokens.len() {
        let t = tokens[i].as_str();
        if t == "--" {
            break;
        }
        if t == "--root" && i + 1 < tokens.len() {
            found = Some(PathBuf::from(&tokens[i + 1]));
            i += 2;
            continue;
        }
        if let Some(v) = t.strip_prefix("--root=") {
            found = Some(PathBuf::from(v));
        }
        i += 1;
    }
    found
}

pub fn extract_python_override(tokens: &[String]) -> Option<PathBuf> {
    let mut found = None;
    let mut i = 0usize;
    while i < tokens.len() {
        let t = tokens[i].as_str();
        if t == "--" {
            break;
        }
        if t == "--python" && i + 1 < tokens.len() {
            found = Some(PathBuf::from(&tokens[i + 1]));
            i += 2;
            continue;
        }
        if let Some(v) = t.strip_prefix("--python=") {
            found = Some(PathBuf::from(v));
        }
        i += 1;
    }
    found
}

/// Return the tokenized override value if `tokens` passes `-o addopts=...` or `--override-ini=addopts=...`.
pub fn extract_override_addopts(tokens: &[String]) -> Option<Vec<String>> {
    let mut found: Option<String> = None;
    let mut i = 0usize;
    while i < tokens.len() {
        let t = tokens[i].as_str();
        if t == "--" {
            break;
        }
        let kv = if matches!(t, "-o" | "--override-ini") && i + 1 < tokens.len() {
            i += 2;
            Some(tokens[i - 1].as_str())
        } else if let Some(v) = t
            .strip_prefix("--override-ini=")
            .or_else(|| t.strip_prefix("-o="))
        {
            i += 1;
            Some(v)
        } else if let Some(v) = t.strip_prefix("-o")
            && !v.is_empty()
        {
            i += 1;
            Some(v)
        } else {
            i += 1;
            None
        };
        if let Some(raw_kv) = kv
            && let Some((k, v)) = raw_kv.split_once('=')
            && k.trim() == "addopts"
        {
            found = Some(v.to_string());
        }
    }
    found.map(|v| shlex_split(&v))
}

/// Read tokenized `addopts` from the active pytest config file via `heki_env::pytest_settings`.
pub fn find_config_addopts(
    root: &Path,
    explicit_cfg: Option<&Path>,
    allow_pytest9: bool,
) -> Vec<String> {
    let settings = heki_env::pytest_settings::resolve_pytest_settings(root, explicit_cfg);
    if !allow_pytest9 && settings.format == Some(heki_env::pytest_settings::PytestFormat::Toml) {
        let Some(tbl) = lastfailed::read_active_cfg_path_and_table_mode(root, false).1 else {
            return Vec::new();
        };
        let Some(val) = tbl.get("addopts") else {
            return Vec::new();
        };
        return match val {
            toml::Value::Array(arr) => arr
                .iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect(),
            toml::Value::String(s) => shlex_split(s),
            _ => Vec::new(),
        };
    }
    settings.addopts()
}

/// Merge `[config_addopts..., PYTEST_ADDOPTS..., cli_args...]` unless `-o addopts=...`
/// overrides configured `addopts`.
pub fn merge_addopts_with_env(
    default_root: &Path,
    cli_args: &[String],
    pytest_addopts_env: Option<&str>,
) -> MergedRunArgs {
    let effective_root = match extract_root_override(cli_args) {
        Some(r) => {
            let joined = if r.is_absolute() {
                r
            } else {
                default_root.join(r)
            };
            joined.canonicalize().unwrap_or(joined)
        }
        None => default_root.to_path_buf(),
    };

    let env_addopts = pytest_addopts_env.map(shlex_split).unwrap_or_default();
    let effective_cfg = extract_config_file_from_tokens(cli_args)
        .or_else(|| extract_config_file_from_tokens(&env_addopts));
    let effective_py =
        extract_python_override(cli_args).or_else(|| extract_python_override(&env_addopts));

    let config_addopts = if let Some(cli_ov) = extract_override_addopts(cli_args) {
        cli_ov
    } else if let Some(env_ov) = extract_override_addopts(&env_addopts) {
        env_ov
    } else {
        let allow_pytest9 = pytest_config::pytest_major_at_least_9(
            &effective_root,
            effective_cfg.as_deref(),
            effective_py.as_deref(),
        );
        find_config_addopts(&effective_root, effective_cfg.as_deref(), allow_pytest9)
    };

    let addopts_prefix_len = config_addopts.len() + env_addopts.len();
    let mut merged_args = Vec::with_capacity(addopts_prefix_len + cli_args.len());
    merged_args.extend(config_addopts.iter().cloned());
    merged_args.extend(env_addopts.iter().cloned());
    merged_args.extend(cli_args.iter().cloned());

    MergedRunArgs {
        merged_args,
        addopts_prefix_len,
        config_addopts,
        env_addopts,
        effective_root,
    }
}

pub fn parse_run_args_with_addopts_and_env(
    default_root: &Path,
    cli_args: &[String],
    pytest_addopts_env: Option<&str>,
) -> Result<RunMode> {
    if cli::cli_requests_native_help(cli_args) {
        return Ok(RunMode::Help);
    }
    let merged = merge_addopts_with_env(default_root, cli_args, pytest_addopts_env);
    let effective_cfg = extract_config_file_from_tokens(cli_args)
        .or_else(|| extract_config_file_from_tokens(&merged.env_addopts));
    cli::parse_run_args_merged_with_config(
        &merged.merged_args,
        merged.addopts_prefix_len,
        Some(cli_args),
        Some(&merged.effective_root),
        effective_cfg.as_deref(),
    )
}

pub fn parse_run_args_with_addopts(default_root: &Path, cli_args: &[String]) -> Result<RunMode> {
    let env_raw = std::env::var("PYTEST_ADDOPTS").ok();
    parse_run_args_with_addopts_and_env(default_root, cli_args, env_raw.as_deref())
}
