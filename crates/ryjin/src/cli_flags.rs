//! Extended pytest-compatible CLI flag parsers and passthrough plugin classification.

use crate::cli::RunConfig;
use anyhow::{Result, bail};
use std::path::PathBuf;

pub enum ExtendedFlagResult {
    Matched,
    Passthrough,
    NotMatched,
}

fn next_val<'a>(raw: &'a [String], i: &mut usize, flag: &str) -> Result<&'a str> {
    if *i + 1 >= raw.len() {
        bail!("flag `{flag}` requires a value");
    }
    *i += 1;
    Ok(raw[*i].as_str())
}

pub fn parse_import_mode(raw: &str) -> Result<String> {
    let v = raw.trim();
    if matches!(v, "prepend" | "append" | "importlib") {
        Ok(v.to_string())
    } else {
        bail!("invalid --import-mode `{v}`: expected prepend, append, or importlib");
    }
}

pub fn parse_dist_mode(raw: &str) -> Result<String> {
    let v = raw.trim();
    if matches!(
        v,
        "load" | "loadscope" | "loadfile" | "loadgroup" | "worksteal" | "no"
    ) {
        Ok(v.to_string())
    } else {
        bail!("invalid --dist `{v}`: expected load, loadscope, loadfile, loadgroup, worksteal, or no");
    }
}

pub fn parse_cov_context(raw: &str) -> Result<String> {
    let v = raw.trim();
    if v == "test" {
        Ok(v.to_string())
    } else {
        bail!("invalid --cov-context `{v}`: only `test` is supported");
    }
}

/// Return true only for plugin arguments that require single-process pytest passthrough
/// (IDE runners and interactive terminal UI formatters).
pub fn is_passthrough_plugin_arg(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with("no:") {
        return false;
    }
    let norm = trimmed.to_ascii_lowercase().replace('-', "_");
    let top = norm.split('.').next().unwrap_or(norm.as_str());
    matches!(
        top,
        "vscode_pytest"
            | "sugar"
            | "pytest_sugar"
            | "clarity"
            | "pytest_clarity"
            | "instafail"
            | "pytest_instafail"
            | "tldr"
            | "pytest_tldr"
            | "icdiff"
            | "pytest_icdiff"
    ) || norm.contains("teamcity")
        || norm.contains("_jb_")
        || norm.contains("jetbrains")
}

pub fn try_parse_extended_flag(
    arg: &str,
    raw: &[String],
    i: &mut usize,
    cfg: &mut RunConfig,
) -> Result<ExtendedFlagResult> {
    match arg {
        "--cov-branch" => {
            cfg.cov = true;
            cfg.cov_branch = true;
            return Ok(ExtendedFlagResult::Matched);
        }
        "--cov-config" => {
            cfg.cov = true;
            cfg.cov_config = Some(PathBuf::from(next_val(raw, i, arg)?));
            return Ok(ExtendedFlagResult::Matched);
        }
        "--no-cov-on-fail" => {
            cfg.no_cov_on_fail = true;
            return Ok(ExtendedFlagResult::Matched);
        }
        "--cov-append" => {
            cfg.cov = true;
            cfg.cov_append = true;
            return Ok(ExtendedFlagResult::Matched);
        }
        "--cov-context" => {
            cfg.cov = true;
            cfg.cov_context = Some(parse_cov_context(next_val(raw, i, arg)?)?);
            return Ok(ExtendedFlagResult::Matched);
        }
        "--disable-warnings" | "--disable-pytest-warnings" => {
            cfg.disable_warnings = true;
            return Ok(ExtendedFlagResult::Matched);
        }
        "--import-mode" => {
            cfg.import_mode = Some(parse_import_mode(next_val(raw, i, arg)?)?);
            return Ok(ExtendedFlagResult::Matched);
        }
        "--ignore-glob" => {
            cfg.ignore_globs.push(next_val(raw, i, arg)?.to_string());
            return Ok(ExtendedFlagResult::Matched);
        }
        "--deselect" => {
            cfg.deselect.push(next_val(raw, i, arg)?.to_string());
            return Ok(ExtendedFlagResult::Matched);
        }
        "--basetemp" => {
            cfg.basetemp = Some(PathBuf::from(next_val(raw, i, arg)?));
            return Ok(ExtendedFlagResult::Matched);
        }
        "-c" | "--config-file" => {
            cfg.config_file = Some(PathBuf::from(next_val(raw, i, arg)?));
            return Ok(ExtendedFlagResult::Matched);
        }
        "--dist" => {
            cfg.dist = Some(parse_dist_mode(next_val(raw, i, arg)?)?);
            return Ok(ExtendedFlagResult::Matched);
        }
        "-p" => {
            let val = next_val(raw, i, arg)?;
            if is_passthrough_plugin_arg(val) {
                return Ok(ExtendedFlagResult::Passthrough);
            }
            cfg.plugins.push(val.to_string());
            return Ok(ExtendedFlagResult::Matched);
        }
        _ => {}
    }

    if let Some(v) = arg.strip_prefix("--cov-config=") {
        cfg.cov = true;
        cfg.cov_config = Some(PathBuf::from(v));
    } else if let Some(v) = arg.strip_prefix("--cov-context=") {
        cfg.cov = true;
        cfg.cov_context = Some(parse_cov_context(v)?);
    } else if let Some(v) = arg.strip_prefix("--import-mode=") {
        cfg.import_mode = Some(parse_import_mode(v)?);
    } else if let Some(v) = arg.strip_prefix("--ignore-glob=") {
        cfg.ignore_globs.push(v.to_string());
    } else if let Some(v) = arg.strip_prefix("--deselect=") {
        cfg.deselect.push(v.to_string());
    } else if let Some(v) = arg.strip_prefix("--basetemp=") {
        cfg.basetemp = Some(PathBuf::from(v));
    } else if let Some(v) = arg
        .strip_prefix("--config-file=")
        .or_else(|| arg.strip_prefix("-c="))
    {
        cfg.config_file = Some(PathBuf::from(v));
    } else if let Some(v) = arg.strip_prefix("-c")
        && !v.is_empty()
    {
        cfg.config_file = Some(PathBuf::from(v));
    } else if let Some(v) = arg.strip_prefix("--dist=") {
        cfg.dist = Some(parse_dist_mode(v)?);
    } else if let Some(v) = arg.strip_prefix("-p=") {
        if is_passthrough_plugin_arg(v) {
            return Ok(ExtendedFlagResult::Passthrough);
        }
        cfg.plugins.push(v.to_string());
    } else if let Some(v) = arg.strip_prefix("-p")
        && !v.is_empty()
    {
        if is_passthrough_plugin_arg(v) {
            return Ok(ExtendedFlagResult::Passthrough);
        }
        cfg.plugins.push(v.to_string());
    } else {
        return Ok(ExtendedFlagResult::NotMatched);
    }
    Ok(ExtendedFlagResult::Matched)
}

pub fn plugin_requires_process_isolation(plugins: &[String]) -> bool {
    let mut disabled = std::collections::BTreeSet::new();
    let mut enabled = std::collections::BTreeSet::new();
    for raw in plugins {
        let trimmed = raw.trim();
        if let Some(name) = trimmed.strip_prefix("no:") {
            let norm = name.trim().to_ascii_lowercase().replace('-', "_");
            let top = norm.split('.').next().unwrap_or(norm.as_str()).to_string();
            disabled.insert(norm);
            disabled.insert(top);
        } else if !trimmed.is_empty() {
            let norm = trimmed.to_ascii_lowercase().replace('-', "_");
            let top = norm.split('.').next().unwrap_or(norm.as_str()).to_string();
            enabled.insert(norm);
            enabled.insert(top);
        }
    }
    const ISOLATED: &[&str] = &["time_machine", "_time_machine", "django", "pytest_django", "pytester"];
    ISOLATED
        .iter()
        .any(|p| enabled.contains(*p) && !disabled.contains(*p))
}
