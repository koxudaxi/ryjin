//! Extended pytest-compatible CLI flag parsers and passthrough plugin classification.

use crate::cli::RunConfig;
use crate::cli::cli_addopts::usage_err;
use anyhow::{Result, bail};
use std::path::{Component, Path, PathBuf};

pub enum ExtendedFlagResult {
    Matched,
    Passthrough(String),
    NotMatched,
}

fn next_val<'a>(raw: &'a [String], i: &mut usize, flag: &str) -> Result<&'a str> {
    if *i + 1 >= raw.len() {
        return Err(usage_err(format!("flag `{flag}` requires a value")));
    }
    *i += 1;
    Ok(raw[*i].as_str())
}

pub fn parse_worker_spec(raw: &str) -> Result<(usize, bool)> {
    match raw.trim() {
        "auto" | "logical" => Ok((
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(2)
                .max(1),
            true,
        )),
        other => {
            let n: usize = other
                .parse()
                .map_err(|_| usage_err(format!("invalid worker count `{other}` for -n")))?;
            Ok((n.max(1), false))
        }
    }
}

pub fn apply_worker_spec(cfg: &mut RunConfig, raw: &str) -> Result<()> {
    (cfg.workers, cfg.workers_auto) = parse_worker_spec(raw)?;
    cfg.workers_explicit = true;
    Ok(())
}

pub fn parse_io_workers_spec(raw: &str) -> Result<Option<usize>> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "auto" => Ok(None),
        "off" | "none" | "false" | "0" => Ok(Some(0)),
        other => {
            let n: usize = other
                .parse()
                .map_err(|_| usage_err(format!("invalid --io-workers `{raw}`")))?;
            Ok(Some(n.min(16)))
        }
    }
}

pub fn parse_import_mode(raw: &str) -> Result<String> {
    let v = raw.trim();
    if matches!(v, "prepend" | "append" | "importlib") {
        Ok(v.to_string())
    } else {
        Err(usage_err(format!(
            "invalid --import-mode `{v}`: expected prepend, append, or importlib"
        )))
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
        Err(usage_err(format!(
            "invalid --dist `{v}`: expected load, loadscope, loadfile, loadgroup, worksteal, or no"
        )))
    }
}

pub fn parse_cov_context(raw: &str) -> Result<String> {
    let v = raw.trim();
    if v == "test" {
        Ok(v.to_string())
    } else {
        Err(usage_err(format!(
            "invalid --cov-context `{v}`: only `test` is supported"
        )))
    }
}

fn parse_daemon_ttl(raw: &str) -> Result<f64> {
    let v: f64 = raw
        .trim()
        .parse()
        .map_err(|_| usage_err(format!("invalid --daemon-ttl seconds `{raw}`")))?;
    if !v.is_finite() || v <= 0.0 {
        return Err(usage_err(
            "--daemon-ttl must be a positive finite number of seconds",
        ));
    }
    Ok(v)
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
            cfg.cov = true;
            cfg.cov_branch = true;
            return Ok(ExtendedFlagResult::Matched);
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
            cfg.cov_context = Some(parse_cov_context(next_val(raw, i, arg)?)?);
            return Ok(ExtendedFlagResult::Matched);
        }
        "-l" | "--showlocals" => {
            cfg.locals = true;
            return Ok(ExtendedFlagResult::Matched);
        }
        "--log-cli-level" => {
            let v = next_val(raw, i, arg)?;
            cfg.log_cli_level = Some(v.to_string());
            cfg.extra_cli_args.push(format!("--log-cli-level={v}"));
            return Ok(ExtendedFlagResult::Matched);
        }
        "--rootdir" => {
            cfg.rootdir = Some(PathBuf::from(next_val(raw, i, arg)?));
            return Ok(ExtendedFlagResult::Matched);
        }
        "--tb" | "-r" | "--color" | "--show-capture" => {
            let _ = next_val(raw, i, arg)?;
            return Ok(ExtendedFlagResult::Matched);
        }
        "--reuse-db"
        | "--create-db"
        | "--nomigrations"
        | "--no-migrations"
        | "--migrations"
        | "--fail-on-template-vars" => {
            cfg.extra_cli_args.push(arg.to_string());
            cfg.requires_process_isolation = true;
            return Ok(ExtendedFlagResult::Matched);
        }
        "--ds" | "--dc" => {
            let v = next_val(raw, i, arg)?;
            cfg.extra_cli_args.push(format!("{arg}={v}"));
            cfg.requires_process_isolation = true;
            return Ok(ExtendedFlagResult::Matched);
        }
        "--asyncio-mode" => {
            let v = next_val(raw, i, arg)?;
            cfg.extra_cli_args.push(format!("--asyncio-mode={v}"));
            return Ok(ExtendedFlagResult::Matched);
        }
        "--disable-plugin-autoload" => {
            cfg.disable_plugin_autoload = true;
            return Ok(ExtendedFlagResult::Matched);
        }
        "--no-io-workers" => {
            cfg.io_workers = Some(0);
            return Ok(ExtendedFlagResult::Matched);
        }
        "--io-workers" => {
            cfg.io_workers = parse_io_workers_spec(next_val(raw, i, arg)?)?;
            return Ok(ExtendedFlagResult::Matched);
        }
        "--no-fast-asgi" => {
            cfg.no_fast_asgi = true;
            return Ok(ExtendedFlagResult::Matched);
        }
        "--no-subproc-zygote" => {
            cfg.no_subproc_zygote = true;
            return Ok(ExtendedFlagResult::Matched);
        }
        "--no-src-path" => {
            cfg.no_src_path = true;
            return Ok(ExtendedFlagResult::Matched);
        }
        "--replay-cache" => {
            cfg.replay_cache = true;
            return Ok(ExtendedFlagResult::Matched);
        }
        "--warm" => {
            cfg.warm = true;
            cfg.cold = false;
            return Ok(ExtendedFlagResult::Matched);
        }
        "--daemon-ttl" => {
            cfg.daemon_ttl_sec = Some(parse_daemon_ttl(next_val(raw, i, arg)?)?);
            return Ok(ExtendedFlagResult::Matched);
        }
        "--require-tests" => {
            cfg.require_tests = true;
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
        "--pyargs" => {
            cfg.pyargs = true;
            if !cfg.extra_cli_args.iter().any(|a| a == "--pyargs") {
                cfg.extra_cli_args.push("--pyargs".to_string());
            }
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
                return Ok(ExtendedFlagResult::Passthrough(
                    "flag --dist=each".to_string(),
                ));
            }
            cfg.dist = Some(parse_dist_mode(val)?);
            return Ok(ExtendedFlagResult::Matched);
        }
        "-p" => {
            let val = next_val(raw, i, arg)?;
            if is_passthrough_plugin_arg(val) {
                return Ok(ExtendedFlagResult::Passthrough(format!("plugin -p {val}")));
            }
            cfg.plugins.push(val.to_string());
            return Ok(ExtendedFlagResult::Matched);
        }
        _ => {}
    }

    if let Some(v) = arg.strip_prefix("--cov-config=") {
        cfg.cov_config = Some(PathBuf::from(v));
    } else if let Some(v) = arg.strip_prefix("--cov-context=") {
        cfg.cov_context = Some(parse_cov_context(v)?);
    } else if let Some(v) = arg.strip_prefix("--log-cli-level=") {
        cfg.log_cli_level = Some(v.to_string());
        cfg.extra_cli_args.push(arg.to_string());
    } else if let Some(v) = arg.strip_prefix("--rootdir=") {
        cfg.rootdir = Some(PathBuf::from(v));
    } else if arg.starts_with("--ds=") || arg.starts_with("--dc=") {
        cfg.extra_cli_args.push(arg.to_string());
        cfg.requires_process_isolation = true;
    } else if arg.starts_with("--asyncio-mode=") {
        cfg.extra_cli_args.push(arg.to_string());
    } else if let Some(v) = arg.strip_prefix("--daemon-ttl=") {
        cfg.daemon_ttl_sec = Some(parse_daemon_ttl(v)?);
    } else if let Some(v) = arg.strip_prefix("--io-workers=") {
        cfg.io_workers = parse_io_workers_spec(v)?;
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
            return Ok(ExtendedFlagResult::Passthrough(
                "flag --dist=each".to_string(),
            ));
        }
        cfg.dist = Some(parse_dist_mode(v)?);
    } else if let Some(v) = arg.strip_prefix("-p=") {
        if is_passthrough_plugin_arg(v) {
            return Ok(ExtendedFlagResult::Passthrough(format!("plugin -p {v}")));
        }
        cfg.plugins.push(v.to_string());
    } else if let Some(v) = arg.strip_prefix("-p")
        && !v.is_empty()
    {
        if is_passthrough_plugin_arg(v) {
            return Ok(ExtendedFlagResult::Passthrough(format!("plugin -p {v}")));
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

pub fn is_ryjin_only_flag_with_value(arg: &str) -> bool {
    matches!(
        arg,
        "--root"
            | "--python"
            | "--backend"
            | "--timeout"
            | "--shard"
            | "--splits"
            | "--group"
            | "--probe"
            | "--vars"
            | "--max-hits"
            | "--ctrf"
            | "--progress"
            | "--diff-cov-fail-under"
            | "--daemon-ttl"
            | "--io-workers"
    )
}

pub fn is_ryjin_only_bool_flag(arg: &str) -> bool {
    matches!(
        arg,
        "--cold"
            | "--warm"
            | "--subinterp"
            | "--llm"
            | "--llm-full-tb"
            | "--expect-red"
            | "--locals"
            | "--snapshot-update"
            | "--no-progress"
            | "--require-tests"
            | "--no-fast-asgi"
            | "--no-subproc-zygote"
            | "--no-src-path"
            | "--no-io-workers"
            | "--replay-cache"
    )
}

fn is_known_value_taking_flag(arg: &str) -> bool {
    matches!(
        arg,
        "-n" | "--workers"
            | "--numprocesses"
            | "--maxprocesses"
            | "-k"
            | "--keyword"
            | "-m"
            | "--markexpr"
            | "-p"
            | "-o"
            | "--override-ini"
            | "-W"
            | "--pythonwarnings"
            | "-c"
            | "--config-file"
            | "--cov-report"
            | "--cov-config"
            | "--cov-fail-under"
            | "--cov-context"
            | "--junitxml"
            | "--junit-xml"
            | "--ctrf"
            | "--ignore"
            | "--ignore-glob"
            | "--deselect"
            | "--basetemp"
            | "--rootdir"
            | "--root"
            | "--python"
            | "--backend"
            | "--timeout"
            | "--shard"
            | "--splits"
            | "--group"
            | "--dist"
            | "--maxfail"
            | "--lfnf"
            | "--last-failed-no-failures"
            | "--reruns"
            | "--reruns-delay"
            | "--only-rerun"
            | "--durations"
            | "--durations-min"
            | "--inline-snapshot"
            | "--log-cli-level"
            | "--import-mode"
            | "--randomly-seed"
            | "--probe"
            | "--vars"
            | "--max-hits"
            | "--progress"
            | "--diff-cov-fail-under"
            | "--daemon-ttl"
            | "--io-workers"
            | "--ds"
            | "--dc"
            | "--asyncio-mode"
            | "--tb"
            | "-r"
            | "--color"
            | "--show-capture"
            | "--doctest-glob"
            | "--doctest-report"
            | "--test-part"
    )
}

/// Decide whether the token immediately following a bare `--cov` flag should be
/// consumed as a coverage source rather than left as a positional test target.
pub fn cov_next_token_is_source(
    raw: &[String],
    cov_idx: usize,
    has_prior_cov_source: bool,
) -> bool {
    let Some(next) = raw.get(cov_idx + 1) else {
        return false;
    };
    if next.is_empty() || next.starts_with('-') || next.contains("::") {
        return false;
    }
    let mut norm = next.trim_end_matches(['/', '\\']);
    while let Some(rest) = norm.strip_prefix("./").or_else(|| norm.strip_prefix(".\\")) {
        norm = rest;
    }
    let fname = norm.rsplit(['/', '\\']).next().unwrap_or(norm);
    if (fname.starts_with("test_") && fname.ends_with(".py"))
        || fname.ends_with("_test.py")
        || norm.starts_with("tests/")
        || norm.starts_with("tests\\")
        || norm.starts_with("test/")
        || norm.starts_with("test\\")
        || norm.starts_with("testing/")
        || norm.starts_with("testing\\")
    {
        return false;
    }
    if matches!(norm, "tests" | "test" | "testing") {
        if has_prior_cov_source {
            return true;
        }
        let mut j = cov_idx + 2;
        while j < raw.len() {
            let tok = raw[j].as_str();
            if tok == "--" {
                break;
            }
            if tok == "--cov"
                || tok.starts_with("--cov=")
                || tok == "--test-part"
                || tok.starts_with("--test-part=")
            {
                return true;
            }
            if is_known_value_taking_flag(tok) {
                j += 2;
                continue;
            }
            if !tok.is_empty() && !tok.starts_with('-') {
                return true;
            }
            j += 1;
        }
        return false;
    }
    true
}
