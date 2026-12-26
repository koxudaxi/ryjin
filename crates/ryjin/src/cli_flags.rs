//! Extended pytest-compatible CLI flag parsers and passthrough plugin classification.

use crate::cli::RunConfig;
use anyhow::{Result, bail};
use std::path::{Component, Path, PathBuf};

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
        bail!(
            "invalid --dist `{v}`: expected load, loadscope, loadfile, loadgroup, worksteal, or no"
        );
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

/// Return true for plugin arguments that require single-process pytest passthrough
/// (IDE runners, interactive terminal UI formatters, and explicitly requested
/// consolidated plugins whose CLI options conflict with native execution).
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
            | "cov"
            | "pytest_cov"
            | "xdist"
            | "pytest_xdist"
            | "rerunfailures"
            | "pytest_rerunfailures"
            | "flaky"
            | "split"
            | "pytest_split"
            | "randomly"
            | "pytest_randomly"
    ) || norm.contains("teamcity")
        || norm.contains("_jb_")
        || norm.contains("jetbrains")
}

/// Return true when `-p no:cacheprovider` remains active after applying all plugin entries in order.
pub fn plugins_disable_cacheprovider(plugins: &[String], initial: bool) -> bool {
    let mut disabled = initial;
    for raw in plugins {
        let trimmed = raw.trim();
        if let Some(name) = trimmed.strip_prefix("no:") {
            let norm = name.trim().to_ascii_lowercase().replace('-', "_");
            let top = norm.split('.').next().unwrap_or(norm.as_str());
            if matches!(top, "cacheprovider" | "pytest_cacheprovider") {
                disabled = true;
            }
        } else if !trimmed.is_empty() {
            let norm = trimmed.to_ascii_lowercase().replace('-', "_");
            let top = norm.split('.').next().unwrap_or(norm.as_str());
            if matches!(top, "cacheprovider" | "pytest_cacheprovider") {
                disabled = false;
            }
        }
    }
    disabled
}

fn resolve_real_with_tail(path: &Path) -> PathBuf {
    let mut cur = path.to_path_buf();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(real) = std::fs::canonicalize(&cur) {
            let mut out = real;
            for part in tail.into_iter().rev() {
                if part == Component::CurDir.as_os_str() || part.is_empty() {
                    continue;
                }
                if part == Component::ParentDir.as_os_str() {
                    out.pop();
                } else {
                    out.push(part);
                }
            }
            return out;
        }
        match cur.file_name() {
            Some(name) => {
                tail.push(name.to_os_string());
                if !cur.pop() {
                    break;
                }
            }
            None => break,
        }
    }
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Validate `--basetemp` against the project root and current working directory
/// (including symlinked ancestors) before any worker or member subdirectories
/// are appended, then recreate it cleanly.
pub fn validate_and_prepare_basetemp(root: &Path, raw_bt: &Path) -> Result<PathBuf> {
    if raw_bt.as_os_str().is_empty() {
        bail!(
            "basetemp must not be empty, the current working directory or any parent directory of it"
        );
    }
    let joined = if raw_bt.is_absolute() {
        raw_bt.to_path_buf()
    } else {
        root.join(raw_bt)
    };
    let abs_bt = std::path::absolute(&joined).unwrap_or(joined);
    let bt_real = resolve_real_with_tail(&abs_bt);
    let root_real = resolve_real_with_tail(root);
    let cwd_real = std::env::current_dir()
        .ok()
        .map(|c| resolve_real_with_tail(&c));
    if bt_real == root_real
        || root_real.starts_with(&bt_real)
        || cwd_real
            .as_ref()
            .is_some_and(|c| bt_real == *c || c.starts_with(&bt_real))
    {
        bail!(
            "basetemp `{}` must not be empty, the current working directory or any parent directory of it",
            raw_bt.display()
        );
    }
    for anc in abs_bt.ancestors().skip(1) {
        if let Ok(meta) = std::fs::metadata(anc)
            && !meta.is_dir()
        {
            bail!(
                "basetemp ancestor `{}` exists and is not a directory",
                anc.display()
            );
        }
    }
    if let Ok(meta) = std::fs::symlink_metadata(&abs_bt) {
        if !meta.file_type().is_dir() {
            bail!(
                "basetemp `{}` exists and is not a directory",
                raw_bt.display()
            );
        }
        std::fs::remove_dir_all(&abs_bt)?;
    }
    std::fs::create_dir_all(&abs_bt)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&abs_bt, std::fs::Permissions::from_mode(0o700));
    }
    Ok(abs_bt)
}

pub fn try_parse_extended_flag(
    arg: &str,
    raw: &[String],
    i: &mut usize,
    cfg: &mut RunConfig,
) -> Result<ExtendedFlagResult> {
    match arg {
        "--cov-branch" => {
            return Ok(ExtendedFlagResult::Passthrough);
        }
        "--cov-config" => {
            cfg.cov_config = Some(PathBuf::from(next_val(raw, i, arg)?));
            return Ok(ExtendedFlagResult::Matched);
        }
        "--no-cov-on-fail" => {
            cfg.no_cov_on_fail = true;
            return Ok(ExtendedFlagResult::Matched);
        }
        "--cov-append" => {
            cfg.cov_append = true;
            return Ok(ExtendedFlagResult::Matched);
        }
        "--cov-context" => {
            let _ = next_val(raw, i, arg)?;
            return Ok(ExtendedFlagResult::Passthrough);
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
            let val = next_val(raw, i, arg)?;
            if val.trim() == "each" {
                return Ok(ExtendedFlagResult::Passthrough);
            }
            cfg.dist = Some(parse_dist_mode(val)?);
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
        cfg.cov_config = Some(PathBuf::from(v));
    } else if arg.starts_with("--cov-context=") {
        return Ok(ExtendedFlagResult::Passthrough);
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
        if v.trim() == "each" {
            return Ok(ExtendedFlagResult::Passthrough);
        }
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
    const ISOLATED: &[&str] = &[
        "time_machine",
        "_time_machine",
        "django",
        "pytest_django",
        "pytester",
    ];
    ISOLATED
        .iter()
        .any(|p| enabled.contains(*p) && !disabled.contains(*p))
}
