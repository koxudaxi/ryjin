//! Drop-in CLI argv normalization, pytest-compatible flag parsing, sharding, and passthrough detection.

use anyhow::Result;
use std::path::PathBuf;

#[path = "cli_addopts.rs"]
pub mod cli_addopts;

use cli_addopts::usage_err;

pub const KNOWN_SUBCOMMANDS: &[&str] = &[
    "collect", "affected", "daemon", "doctor", "plan", "watch", "dev", "attach", "init", "run",
    "help",
];

/// Route `ryjin [pytest_args...]` directly to `Commands::Run` when the first non-`--root`
/// token is not a known subcommand or top-level `--version` / `--help`.
pub fn normalize_argv(args: Vec<String>) -> Vec<String> {
    if args.is_empty() {
        return args;
    }
    if args.len() == 1 {
        return vec![args[0].clone(), "run".to_string()];
    }

    let mut idx = 1usize;
    while idx < args.len() {
        let tok = args[idx].as_str();
        if tok == "--root" {
            idx += 2;
            continue;
        }
        if tok.starts_with("--root=") {
            idx += 1;
            continue;
        }
        break;
    }

    if idx >= args.len() {
        let mut out = args;
        out.push("run".to_string());
        return out;
    }

    let first = args[idx].as_str();
    if first == "--version"
        || first == "-V"
        || first == "--help"
        || first == "-h"
        || KNOWN_SUBCOMMANDS.contains(&first)
    {
        return args;
    }

    let mut out = Vec::with_capacity(args.len() + 1);
    out.extend_from_slice(&args[..idx]);
    out.push("run".to_string());
    out.extend_from_slice(&args[idx..]);
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RandomlySeed {
    Seed(u64),
    Last,
    Default,
}

#[derive(Debug, Clone)]
pub struct RunConfig {
    pub root_override: Option<PathBuf>,
    pub paths: Vec<String>,
    pub keyword: Option<String>,
    pub markexpr: Option<String>,
    pub workers: usize,
    pub workers_auto: bool,
    pub workers_explicit: bool,
    pub io_workers: Option<usize>,
    pub backend: String,
    pub subinterp: bool,
    pub cov: bool,
    pub cov_sources: Vec<String>,
    pub cov_reports: Vec<String>,
    pub cov_fail_under: Option<f64>,
    pub cov_branch: bool,
    pub cov_config: Option<PathBuf>,
    pub no_cov_on_fail: bool,
    pub cov_append: bool,
    pub cov_context: Option<String>,
    pub diff_cov: Option<Option<String>>,
    pub diff_cov_positional_candidate: Option<String>,
    pub diff_cov_fail_under: Option<f64>,
    pub durations: Option<usize>,
    pub durations_min: f64,
    pub cold: bool,
    pub warm: bool,
    pub daemon_ttl_sec: Option<f64>,
    pub require_tests: bool,
    pub no_fast_asgi: bool,
    pub no_subproc_zygote: bool,
    pub no_src_path: bool,
    pub replay_cache: bool,
    pub disable_plugin_autoload: bool,
    pub log_cli_level: Option<String>,
    pub rootdir: Option<PathBuf>,
    pub extra_cli_args: Vec<String>,
    pub pyargs: bool,
    pub requires_process_isolation: bool,
    pub affected: Vec<PathBuf>,
    pub affected_from_git: bool,
    pub inline_snapshot: Option<String>,
    pub snapshot_update: bool,
    pub snapshot_warn_unused: bool,
    pub snapshot_details: bool,
    pub junitxml: Option<PathBuf>,
    pub ctrf: Option<PathBuf>,
    pub reruns: usize,
    pub reruns_delay: f64,
    pub only_rerun: Vec<String>,
    pub timeout_sec: Option<f64>,
    pub maxfail: Option<usize>,
    pub last_failed: bool,
    pub failed_first: bool,
    pub last_failed_no_failures: Option<String>,
    pub cache_clear: bool,
    pub shard: Option<(usize, usize)>,
    pub randomly_seed: Option<RandomlySeed>,
    pub llm: bool,
    pub llm_full_tb: bool,
    pub expect_red: bool,
    pub quiet: bool,
    pub progress: crate::progress::ProgressMode,
    pub locals: bool,
    pub probes: Vec<String>,
    pub probe_vars: Vec<String>,
    pub max_hits: usize,
    pub ignores: Vec<String>,
    pub ignore_globs: Vec<String>,
    pub deselect: Vec<String>,
    pub basetemp: Option<PathBuf>,
    pub config_file: Option<PathBuf>,
    pub disable_warnings: bool,
    pub import_mode: Option<String>,
    pub dist: Option<String>,
    pub plugins: Vec<String>,
    pub override_ini: Vec<String>,
    pub warnings: Vec<String>,
    pub benchmark_disable: bool,
    pub benchmark_skip: bool,
    pub benchmark_only: bool,
    pub python: Option<PathBuf>,
}

impl Default for RunConfig {
    fn default() -> Self {
        Self {
            root_override: None,
            paths: Vec::new(),
            keyword: None,
            markexpr: None,
            workers: std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(2)
                .max(1),
            workers_auto: true,
            workers_explicit: false,
            io_workers: None,
            backend: "auto".to_string(),
            subinterp: false,
            cov: false,
            cov_sources: Vec::new(),
            cov_reports: Vec::new(),
            cov_fail_under: None,
            cov_branch: false,
            cov_config: None,
            no_cov_on_fail: false,
            cov_append: false,
            cov_context: None,
            diff_cov: None,
            diff_cov_positional_candidate: None,
            diff_cov_fail_under: None,
            durations: None,
            durations_min: 0.005,
            cold: false,
            warm: false,
            daemon_ttl_sec: None,
            require_tests: false,
            no_fast_asgi: false,
            no_subproc_zygote: false,
            no_src_path: false,
            replay_cache: false,
            disable_plugin_autoload: false,
            log_cli_level: None,
            rootdir: None,
            extra_cli_args: Vec::new(),
            pyargs: false,
            requires_process_isolation: false,
            affected: Vec::new(),
            affected_from_git: false,
            inline_snapshot: None,
            snapshot_update: false,
            snapshot_warn_unused: false,
            snapshot_details: false,
            junitxml: None,
            ctrf: None,
            reruns: 0,
            reruns_delay: 0.0,
            only_rerun: Vec::new(),
            timeout_sec: None,
            maxfail: None,
            last_failed: false,
            failed_first: false,
            last_failed_no_failures: None,
            cache_clear: false,
            shard: None,
            randomly_seed: None,
            llm: false,
            llm_full_tb: false,
            expect_red: false,
            quiet: false,
            progress: crate::progress::ProgressMode::Auto,
            locals: false,
            probes: Vec::new(),
            probe_vars: Vec::new(),
            max_hits: 1,
            ignores: Vec::new(),
            ignore_globs: Vec::new(),
            deselect: Vec::new(),
            basetemp: None,
            config_file: None,
            disable_warnings: false,
            import_mode: None,
            dist: None,
            plugins: Vec::new(),
            override_ini: Vec::new(),
            warnings: Vec::new(),
            benchmark_disable: false,
            benchmark_skip: false,
            benchmark_only: false,
            python: None,
        }
    }
}

#[derive(Debug, Clone)]
pub enum RunMode {
    Native(Box<RunConfig>),
    Passthrough {
        root_override: Option<PathBuf>,
        python: Option<PathBuf>,
        pytest_args: Vec<String>,
        jb_runner_script: Option<PathBuf>,
        reason: String,
        llm: bool,
        llm_full_tb: bool,
        timeout_sec: Option<f64>,
        require_tests: bool,
    },
    Help,
}

pub fn parse_shard(raw: &str) -> Result<(usize, usize)> {
    let Some((m_s, n_s)) = raw.split_once('/') else {
        return Err(usage_err(format!(
            "invalid --shard `{raw}`: expected M/N (1-indexed)"
        )));
    };
    let m: usize = m_s
        .trim()
        .parse()
        .map_err(|_| usage_err(format!("invalid shard index `{m_s}` in `{raw}`")))?;
    let n: usize = n_s
        .trim()
        .parse()
        .map_err(|_| usage_err(format!("invalid shard count `{n_s}` in `{raw}`")))?;
    if n == 0 || m == 0 || m > n {
        return Err(usage_err(format!(
            "invalid --shard `{raw}`: require 1 <= M <= N and N >= 1"
        )));
    }
    Ok((m, n))
}

fn parse_randomly_seed(raw: &str) -> Result<RandomlySeed> {
    match raw.trim() {
        "last" => Ok(RandomlySeed::Last),
        "default" => Ok(RandomlySeed::Default),
        other => {
            let seed: u64 = other
                .parse()
                .map_err(|_| usage_err(format!("invalid --randomly-seed `{other}`")))?;
            Ok(RandomlySeed::Seed(seed))
        }
    }
}

fn parse_maxfail(raw: &str) -> Result<usize> {
    raw.trim()
        .parse()
        .map_err(|_| usage_err(format!("invalid --maxfail integer `{raw}`")))
}

fn parse_lfnf(raw: &str) -> Result<String> {
    let v = raw.trim();
    if matches!(v, "all" | "none") {
        Ok(v.to_string())
    } else {
        Err(usage_err(format!(
            "invalid --last-failed-no-failures `{v}`: expected all or none"
        )))
    }
}

fn is_passthrough_exact_flag(arg: &str) -> bool {
    matches!(
        arg,
        "--pdb"
            | "--trace"
            | "-s"
            | "--capture=no"
            | "--capture=tee-sys"
            | "--capture=fd"
            | "--capture=sys"
            | "--doctest-modules"
            | "--collect-only"
            | "--co"
            | "--nf"
            | "--new-first"
            | "--sw"
            | "--stepwise"
            | "--fixtures"
            | "--markers"
            | "--setup-show"
            | "--setup-plan"
            | "--setup-only"
            | "--cache-show"
    ) || arg.starts_with("--pdbcls")
        || arg.starts_with("--doctest-")
        || arg.contains("vscode_pytest")
}

pub fn strip_ryjin_flags_for_passthrough(
    raw: &[String],
) -> (
    Option<PathBuf>,
    Option<PathBuf>,
    Option<PathBuf>,
    Vec<String>,
) {
    let mut root_override: Option<PathBuf> = None;
    let mut scan = 0usize;
    while scan < raw.len() {
        let tok = &raw[scan];
        if tok == "--" {
            break;
        }
        if tok == "--root" && scan + 1 < raw.len() {
            root_override = Some(PathBuf::from(&raw[scan + 1]));
            scan += 2;
            continue;
        }
        if let Some(v) = tok.strip_prefix("--root=") {
            root_override = Some(PathBuf::from(v));
        }
        scan += 1;
    }
    let mut python = None;
    let mut jb_runner_script = None;
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0usize;
    while i < raw.len() {
        let arg = &raw[i];
        if arg == "--" {
            out.extend_from_slice(&raw[i..]);
            break;
        }
        if arg == "--root" && i + 1 < raw.len() {
            root_override = Some(PathBuf::from(&raw[i + 1]));
            i += 2;
            continue;
        }
        if let Some(v) = arg.strip_prefix("--root=") {
            root_override = Some(PathBuf::from(v));
            i += 1;
            continue;
        }
        if arg == "--python" && i + 1 < raw.len() {
            python = Some(PathBuf::from(&raw[i + 1]));
            i += 2;
            continue;
        }
        if let Some(v) = arg.strip_prefix("--python=") {
            python = Some(PathBuf::from(v));
            i += 1;
            continue;
        }
        if arg == "--diff-cov" {
            i += 1;
            if i < raw.len() && !raw[i].starts_with('-') {
                let cand = &raw[i];
                let exists_at_root = root_override
                    .as_ref()
                    .is_some_and(|r| r.join(cand).exists());
                let is_path_like = exists_at_root
                    || std::path::Path::new(cand).exists()
                    || cand.ends_with(".py")
                    || cand.contains("::");
                if !is_path_like {
                    i += 1;
                }
            }
            continue;
        }
        if crate::cli_flags::is_ryjin_only_bool_flag(arg) {
            i += 1;
            continue;
        }
        if crate::cli_flags::is_ryjin_only_flag_with_value(arg) {
            i += 2;
            continue;
        }
        if arg.starts_with("--backend=")
            || arg.starts_with("--timeout=")
            || arg.starts_with("--shard=")
            || arg.starts_with("--splits=")
            || arg.starts_with("--group=")
            || arg.starts_with("--probe=")
            || arg.starts_with("--vars=")
            || arg.starts_with("--max-hits=")
            || arg.starts_with("--ctrf=")
            || arg.starts_with("--progress=")
            || arg.starts_with("--diff-cov=")
            || arg.starts_with("--diff-cov-fail-under=")
            || arg.starts_with("--daemon-ttl=")
            || arg.starts_with("--io-workers=")
        {
            i += 1;
            continue;
        }
        if arg == "--affected" {
            i += 1;
            while i < raw.len() && !raw[i].starts_with('-') {
                i += 1;
            }
            continue;
        }
        if arg.starts_with("--affected=") {
            i += 1;
            continue;
        }
        if jb_runner_script.is_none() && arg.ends_with("_jb_pytest_runner.py") {
            jb_runner_script = Some(PathBuf::from(arg));
            i += 1;
            continue;
        }
        out.push(arg.clone());
        i += 1;
    }
    (root_override, python, jb_runner_script, out)
}

fn next_value<'a>(raw: &'a [String], i: &mut usize, flag: &str) -> Result<&'a str> {
    if *i + 1 >= raw.len() {
        return Err(usage_err(format!("flag `{flag}` requires a value")));
    }
    *i += 1;
    Ok(raw[*i].as_str())
}

fn is_benign_pytest_flag(arg: &str) -> bool {
    matches!(
        arg,
        "-q" | "--quiet"
            | "-v"
            | "-vv"
            | "-vvv"
            | "--verbose"
            | "--strict-markers"
            | "--strict-config"
            | "--no-header"
            | "--no-summary"
    ) || arg.starts_with("--color=")
        || arg.starts_with("--tb=")
        || arg.starts_with("--show-capture=")
        || (arg.starts_with("-r") && arg.len() >= 2 && arg.len() <= 8)
}

fn parse_positive_timeout(raw: &str) -> Result<f64> {
    let v: f64 = raw
        .trim()
        .parse()
        .map_err(|_| usage_err(format!("invalid --timeout `{raw}`")))?;
    if !v.is_finite() || v <= 0.0 {
        return Err(usage_err(
            "--timeout must be a positive finite number of seconds",
        ));
    }
    Ok(v)
}

fn build_passthrough_mode(
    merged_raw: &[String],
    original_cli: Option<&[String]>,
    reason: String,
) -> Result<RunMode> {
    let pre_dd: Vec<&str> = merged_raw
        .iter()
        .take_while(|a| a.as_str() != "--")
        .map(String::as_str)
        .collect();
    if pre_dd.contains(&"--expect-red") {
        return Err(usage_err(format!(
            "--expect-red is not supported with pytest passthrough ({reason})"
        )));
    }
    if pre_dd.iter().any(|a| {
        matches!(*a, "--shard" | "--splits" | "--group")
            || a.starts_with("--shard=")
            || a.starts_with("--splits=")
            || a.starts_with("--group=")
    }) {
        return Err(usage_err(format!(
            "--shard/--splits/--group cannot be combined with pytest passthrough ({reason})"
        )));
    }

    let mut llm = false;
    let mut llm_full_tb = false;
    let mut require_tests = false;
    let mut timeout_sec = None;
    let mut i = 0usize;
    while i < pre_dd.len() {
        match pre_dd[i] {
            "--llm" => llm = true,
            "--llm-full-tb" => {
                llm = true;
                llm_full_tb = true;
            }
            "--require-tests" => require_tests = true,
            "--timeout" => {
                if i + 1 >= pre_dd.len() {
                    return Err(usage_err("flag `--timeout` requires a value"));
                }
                timeout_sec = Some(parse_positive_timeout(pre_dd[i + 1])?);
                i += 1;
            }
            a => {
                if let Some(v) = a.strip_prefix("--timeout=") {
                    timeout_sec = Some(parse_positive_timeout(v)?);
                }
            }
        }
        i += 1;
    }

    let (merged_root, merged_py, merged_jb, _) = strip_ryjin_flags_for_passthrough(merged_raw);
    let (cli_root, cli_py, cli_jb, pytest_args) =
        strip_ryjin_flags_for_passthrough(original_cli.unwrap_or(merged_raw));
    Ok(RunMode::Passthrough {
        root_override: cli_root.or(merged_root),
        python: cli_py.or(merged_py),
        pytest_args,
        jb_runner_script: cli_jb.or(merged_jb),
        reason,
        llm,
        llm_full_tb,
        timeout_sec,
        require_tests,
    })
}

pub fn cli_requests_native_help(raw: &[String]) -> bool {
    if !raw.iter().any(|a| a == "--help" || a == "-h") {
        return false;
    }
    !raw.iter()
        .any(|a| is_passthrough_exact_flag(a) || a.ends_with("_jb_pytest_runner.py") || a == "-p")
}

pub fn parse_run_args(raw: &[String]) -> Result<RunMode> {
    parse_run_args_merged_with_config(raw, 0, None, None, None)
}

pub fn parse_run_args_merged(
    raw: &[String],
    addopts_prefix_len: usize,
    original_cli: Option<&[String]>,
) -> Result<RunMode> {
    parse_run_args_merged_with_config(raw, addopts_prefix_len, original_cli, None, None)
}

pub fn parse_run_args_merged_with_root(
    raw: &[String],
    addopts_prefix_len: usize,
    original_cli: Option<&[String]>,
    default_root: Option<&std::path::Path>,
) -> Result<RunMode> {
    parse_run_args_merged_with_config(raw, addopts_prefix_len, original_cli, default_root, None)
}

pub fn parse_run_args_merged_with_config(
    raw: &[String],
    addopts_prefix_len: usize,
    original_cli: Option<&[String]>,
    default_root: Option<&std::path::Path>,
    effective_cfg: Option<&std::path::Path>,
) -> Result<RunMode> {
    if original_cli.is_none() && cli_requests_native_help(raw) {
        return Ok(RunMode::Help);
    }

    let mut cfg = RunConfig::default();
    let custom_opts_cell: std::cell::OnceCell<crate::cli_custom_opts::CustomPytestOptions> =
        std::cell::OnceCell::new();
    let mut splits: Option<usize> = None;
    let mut group: Option<usize> = None;
    let mut after_double_dash = false;
    let mut affected_awaiting_files = false;
    let mut i = 0usize;

    while i < raw.len() {
        let arg = raw[i].as_str();
        if after_double_dash {
            cfg.paths.push(arg.to_string());
            i += 1;
            continue;
        }
        if arg == "--" {
            after_double_dash = true;
            i += 1;
            continue;
        }
        if arg.ends_with("_jb_pytest_runner.py") {
            return build_passthrough_mode(
                raw,
                original_cli,
                "JetBrains runner script".to_string(),
            );
        }
        // Configured `addopts` doctest flags are executed natively by pytest inside the host.
        if i < addopts_prefix_len && arg.starts_with("--doctest-") {
            if matches!(arg, "--doctest-glob" | "--doctest-report") && i + 1 < addopts_prefix_len {
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if is_passthrough_exact_flag(arg) {
            return build_passthrough_mode(raw, original_cli, format!("flag {arg}"));
        }
        match crate::cli_flags::try_parse_extended_flag(arg, raw, &mut i, &mut cfg)? {
            crate::cli_flags::ExtendedFlagResult::Matched => {
                i += 1;
                continue;
            }
            crate::cli_flags::ExtendedFlagResult::Passthrough(reason) => {
                return build_passthrough_mode(raw, original_cli, reason);
            }
            crate::cli_flags::ExtendedFlagResult::NotMatched => {}
        }

        match arg {
            "--root" => cfg.root_override = Some(PathBuf::from(next_value(raw, &mut i, arg)?)),
            "-k" | "--keyword" => cfg.keyword = Some(next_value(raw, &mut i, arg)?.to_string()),
            "-m" | "--markexpr" => cfg.markexpr = Some(next_value(raw, &mut i, arg)?.to_string()),
            "-n" | "--workers" | "--numprocesses" => {
                crate::cli_flags::apply_worker_spec(&mut cfg, next_value(raw, &mut i, arg)?)?;
            }
            "--backend" => {
                let v = next_value(raw, &mut i, arg)?;
                if !matches!(v, "auto" | "subinterp" | "fork" | "spawn") {
                    return Err(usage_err(format!(
                        "invalid --backend `{v}`: expected auto, subinterp, fork, or spawn"
                    )));
                }
                cfg.backend = v.to_string();
            }
            "--inline-snapshot" => {
                let v = next_value(raw, &mut i, arg)?;
                if v.split(',').any(|m| m.trim() == "review") {
                    return build_passthrough_mode(
                        raw,
                        original_cli,
                        "flag --inline-snapshot=review".to_string(),
                    );
                }
                cfg.inline_snapshot = Some(v.to_string());
            }
            "--snapshot-update" => cfg.snapshot_update = true,
            "--snapshot-warn-unused" => cfg.snapshot_warn_unused = true,
            "--snapshot-details" => cfg.snapshot_details = true,
            "--junitxml" | "--junit-xml" => {
                cfg.junitxml = Some(PathBuf::from(next_value(raw, &mut i, arg)?));
            }
            "--ctrf" => {
                cfg.ctrf = Some(PathBuf::from(next_value(raw, &mut i, arg)?));
            }
            "--reruns" => {
                let raw_val = next_value(raw, &mut i, arg)?;
                cfg.reruns = raw_val
                    .parse()
                    .map_err(|_| usage_err(format!("invalid --reruns integer `{raw_val}`")))?;
            }
            "--reruns-delay" => {
                let raw_val = next_value(raw, &mut i, arg)?;
                let v: f64 = raw_val
                    .parse()
                    .map_err(|_| usage_err(format!("invalid --reruns-delay `{raw_val}`")))?;
                if !v.is_finite() || v < 0.0 {
                    return Err(usage_err(
                        "--reruns-delay must be a non-negative finite number of seconds",
                    ));
                }
                cfg.reruns_delay = v;
            }
            "--only-rerun" => {
                cfg.only_rerun
                    .push(next_value(raw, &mut i, arg)?.to_string());
            }
            "--subinterp" => cfg.subinterp = true,
            "--cold" => {
                cfg.cold = true;
                cfg.warm = false;
            }
            "--cov" => {
                cfg.cov = true;
                if crate::cli_flags::cov_next_token_is_source(raw, i, !cfg.cov_sources.is_empty()) {
                    i += 1;
                    cfg.cov_sources.push(raw[i].clone());
                }
            }
            "--no-cov" => {
                cfg.cov = false;
                cfg.cov_sources.clear();
                cfg.cov_branch = false;
                cfg.cov_reports.clear();
                cfg.cov_fail_under = None;
                cfg.diff_cov = None;
                cfg.diff_cov_fail_under = None;
            }
            "--cov-report" => {
                cfg.cov = true;
                cfg.cov_reports
                    .push(next_value(raw, &mut i, arg)?.to_string());
            }
            "--cov-fail-under" => {
                cfg.cov = true;
                let v: f64 = next_value(raw, &mut i, arg)?
                    .parse()
                    .map_err(|_| usage_err("invalid --cov-fail-under percentage"))?;
                cfg.cov_fail_under = Some(v);
            }
            "--diff-cov" => {
                cfg.cov = true;
                if cfg.diff_cov.is_none() {
                    cfg.diff_cov = Some(None);
                }
                if i + 1 < raw.len() && !raw[i + 1].starts_with('-') {
                    i += 1;
                    cfg.diff_cov_positional_candidate = Some(raw[i].clone());
                }
            }
            "--diff-cov-fail-under" => {
                cfg.cov = true;
                if cfg.diff_cov.is_none() {
                    cfg.diff_cov = Some(None);
                }
                let v: f64 = next_value(raw, &mut i, arg)?
                    .parse()
                    .map_err(|_| usage_err("invalid --diff-cov-fail-under percentage"))?;
                if !v.is_finite() || !(0.0..=100.0).contains(&v) {
                    return Err(usage_err(
                        "--diff-cov-fail-under must be a finite percentage in [0, 100]",
                    ));
                }
                cfg.diff_cov_fail_under = Some(v);
            }
            "--durations" => {
                let raw_val = next_value(raw, &mut i, arg)?;
                cfg.durations =
                    Some(raw_val.parse().map_err(|_| {
                        usage_err(format!("invalid --durations integer `{raw_val}`"))
                    })?);
            }
            "--durations-min" => {
                let raw_val = next_value(raw, &mut i, arg)?;
                let v: f64 = raw_val
                    .parse()
                    .map_err(|_| usage_err(format!("invalid --durations-min `{raw_val}`")))?;
                if !v.is_finite() || v < 0.0 {
                    return Err(usage_err(
                        "--durations-min must be a non-negative finite number of seconds",
                    ));
                }
                cfg.durations_min = v;
            }
            "--timeout" => {
                cfg.timeout_sec = Some(parse_positive_timeout(next_value(raw, &mut i, arg)?)?);
            }
            "-x" | "--exitfirst" => cfg.maxfail = Some(1),
            "--maxfail" => cfg.maxfail = Some(parse_maxfail(next_value(raw, &mut i, arg)?)?),
            "--lf" | "--last-failed" => cfg.last_failed = true,
            "--ff" | "--failed-first" => cfg.failed_first = true,
            "--lfnf" | "--last-failed-no-failures" => {
                cfg.last_failed_no_failures = Some(parse_lfnf(next_value(raw, &mut i, arg)?)?);
            }
            "--cache-clear" => cfg.cache_clear = true,
            "--shard" => cfg.shard = Some(parse_shard(next_value(raw, &mut i, arg)?)?),
            "--splits" => {
                let n: usize = next_value(raw, &mut i, arg)?
                    .parse()
                    .map_err(|_| usage_err("invalid --splits integer"))?;
                if n == 0 {
                    return Err(usage_err("--splits must be >= 1"));
                }
                splits = Some(n);
            }
            "--group" => {
                let m: usize = next_value(raw, &mut i, arg)?
                    .parse()
                    .map_err(|_| usage_err("invalid --group integer"))?;
                if m == 0 {
                    return Err(usage_err("--group must be >= 1"));
                }
                group = Some(m);
            }
            "--randomly-seed" => {
                cfg.randomly_seed = Some(parse_randomly_seed(next_value(raw, &mut i, arg)?)?);
            }
            "--llm" => cfg.llm = true,
            "--llm-full-tb" => {
                cfg.llm = true;
                cfg.llm_full_tb = true;
            }
            "--expect-red" => cfg.expect_red = true,
            "-q" | "--quiet" => cfg.quiet = true,
            "--no-progress" => cfg.progress = crate::progress::ProgressMode::Never,
            "--progress" => {
                cfg.progress = crate::progress::ProgressMode::parse(next_value(raw, &mut i, arg)?)
                    .map_err(|e| usage_err(e.to_string()))?;
            }
            "--locals" => cfg.locals = true,
            "--probe" => cfg.probes.push(next_value(raw, &mut i, arg)?.to_string()),
            "--vars" => {
                for name in next_value(raw, &mut i, arg)?.split(',') {
                    let trimmed = name.trim();
                    if !trimmed.is_empty() {
                        cfg.probe_vars.push(trimmed.to_string());
                    }
                }
            }
            "--max-hits" => {
                let n: usize = next_value(raw, &mut i, arg)?
                    .parse()
                    .map_err(|_| usage_err("invalid --max-hits integer"))?;
                if n == 0 {
                    return Err(usage_err("--max-hits must be >= 1"));
                }
                cfg.max_hits = n;
            }
            "--ignore" => cfg.ignores.push(next_value(raw, &mut i, arg)?.to_string()),
            "-o" | "--override-ini" => {
                cfg.override_ini
                    .push(next_value(raw, &mut i, arg)?.to_string());
            }
            "-W" | "--pythonwarnings" => {
                cfg.warnings.push(next_value(raw, &mut i, arg)?.to_string());
            }
            "--benchmark-disable" => cfg.benchmark_disable = true,
            "--benchmark-skip" => cfg.benchmark_skip = true,
            "--benchmark-only" => cfg.benchmark_only = true,
            "--python" => cfg.python = Some(PathBuf::from(next_value(raw, &mut i, arg)?)),
            "--affected" => {
                let start = cfg.affected.len();
                while i + 1 < raw.len() && !raw[i + 1].starts_with('-') {
                    i += 1;
                    cfg.affected.push(PathBuf::from(&raw[i]));
                }
                if cfg.affected.len() == start {
                    cfg.affected_from_git = true;
                    affected_awaiting_files = true;
                } else {
                    affected_awaiting_files = false;
                }
            }
            _ => {
                if let Some(v) = arg.strip_prefix("--root=") {
                    cfg.root_override = Some(PathBuf::from(v));
                } else if let Some(v) = arg.strip_prefix("-k=") {
                    cfg.keyword = Some(v.to_string());
                } else if let Some(v) = arg.strip_prefix("--keyword=") {
                    cfg.keyword = Some(v.to_string());
                } else if let Some(v) = arg.strip_prefix("-m=") {
                    cfg.markexpr = Some(v.to_string());
                } else if let Some(v) = arg.strip_prefix("--markexpr=") {
                    cfg.markexpr = Some(v.to_string());
                } else if let Some(v) = arg.strip_prefix("-n=") {
                    crate::cli_flags::apply_worker_spec(&mut cfg, v)?;
                } else if arg.starts_with("-n") && arg.len() > 2 {
                    crate::cli_flags::apply_worker_spec(&mut cfg, &arg[2..])?;
                } else if let Some(v) = arg.strip_prefix("--workers=") {
                    crate::cli_flags::apply_worker_spec(&mut cfg, v)?;
                } else if let Some(v) = arg.strip_prefix("--numprocesses=") {
                    crate::cli_flags::apply_worker_spec(&mut cfg, v)?;
                } else if let Some(v) = arg.strip_prefix("--backend=") {
                    if !matches!(v, "auto" | "subinterp" | "fork" | "spawn") {
                        return Err(usage_err(format!(
                            "invalid --backend `{v}`: expected auto, subinterp, fork, or spawn"
                        )));
                    }
                    cfg.backend = v.to_string();
                } else if let Some(v) = arg.strip_prefix("--inline-snapshot=") {
                    if v.split(',').any(|m| m.trim() == "review") {
                        return build_passthrough_mode(
                            raw,
                            original_cli,
                            "flag --inline-snapshot=review".to_string(),
                        );
                    }
                    cfg.inline_snapshot = Some(v.to_string());
                } else if let Some(v) = arg
                    .strip_prefix("--junitxml=")
                    .or_else(|| arg.strip_prefix("--junit-xml="))
                {
                    cfg.junitxml = Some(PathBuf::from(v));
                } else if let Some(v) = arg.strip_prefix("--ctrf=") {
                    cfg.ctrf = Some(PathBuf::from(v));
                } else if let Some(v) = arg.strip_prefix("--reruns=") {
                    cfg.reruns = v
                        .parse()
                        .map_err(|_| usage_err(format!("invalid --reruns `{v}`")))?;
                } else if let Some(v) = arg.strip_prefix("--reruns-delay=") {
                    let secs: f64 = v
                        .parse()
                        .map_err(|_| usage_err(format!("invalid --reruns-delay `{v}`")))?;
                    if !secs.is_finite() || secs < 0.0 {
                        return Err(usage_err(
                            "--reruns-delay must be a non-negative finite number of seconds",
                        ));
                    }
                    cfg.reruns_delay = secs;
                } else if let Some(v) = arg.strip_prefix("--only-rerun=") {
                    cfg.only_rerun.push(v.to_string());
                } else if let Some(v) = arg.strip_prefix("--cov=") {
                    cfg.cov = true;
                    if !v.is_empty() {
                        cfg.cov_sources.push(v.to_string());
                    }
                } else if let Some(v) = arg.strip_prefix("--cov-report=") {
                    cfg.cov = true;
                    cfg.cov_reports.push(v.to_string());
                } else if let Some(v) = arg.strip_prefix("--cov-fail-under=") {
                    cfg.cov = true;
                    let pct: f64 = v
                        .parse()
                        .map_err(|_| usage_err(format!("invalid --cov-fail-under `{v}`")))?;
                    cfg.cov_fail_under = Some(pct);
                } else if let Some(v) = arg.strip_prefix("--diff-cov=") {
                    cfg.cov = true;
                    cfg.diff_cov = Some((!v.trim().is_empty()).then(|| v.trim().to_string()));
                } else if let Some(v) = arg.strip_prefix("--diff-cov-fail-under=") {
                    cfg.cov = true;
                    if cfg.diff_cov.is_none() {
                        cfg.diff_cov = Some(None);
                    }
                    let pct: f64 = v
                        .parse()
                        .map_err(|_| usage_err(format!("invalid --diff-cov-fail-under `{v}`")))?;
                    if !pct.is_finite() || !(0.0..=100.0).contains(&pct) {
                        return Err(usage_err(
                            "--diff-cov-fail-under must be a finite percentage in [0, 100]",
                        ));
                    }
                    cfg.diff_cov_fail_under = Some(pct);
                } else if let Some(v) = arg.strip_prefix("--durations=") {
                    cfg.durations = Some(
                        v.parse()
                            .map_err(|_| usage_err(format!("invalid --durations `{v}`")))?,
                    );
                } else if let Some(v) = arg.strip_prefix("--durations-min=") {
                    let secs: f64 = v
                        .parse()
                        .map_err(|_| usage_err(format!("invalid --durations-min `{v}`")))?;
                    if !secs.is_finite() || secs < 0.0 {
                        return Err(usage_err(
                            "--durations-min must be a non-negative finite number of seconds",
                        ));
                    }
                    cfg.durations_min = secs;
                } else if let Some(v) = arg.strip_prefix("--timeout=") {
                    cfg.timeout_sec = Some(parse_positive_timeout(v)?);
                } else if let Some(v) = arg.strip_prefix("--maxfail=") {
                    cfg.maxfail = Some(parse_maxfail(v)?);
                } else if let Some(v) = arg
                    .strip_prefix("--lfnf=")
                    .or_else(|| arg.strip_prefix("--last-failed-no-failures="))
                {
                    cfg.last_failed_no_failures = Some(parse_lfnf(v)?);
                } else if let Some(v) = arg.strip_prefix("--shard=") {
                    cfg.shard = Some(parse_shard(v)?);
                } else if let Some(v) = arg.strip_prefix("--splits=") {
                    let n: usize = v
                        .parse()
                        .map_err(|_| usage_err(format!("invalid --splits `{v}`")))?;
                    if n == 0 {
                        return Err(usage_err("--splits must be >= 1"));
                    }
                    splits = Some(n);
                } else if let Some(v) = arg.strip_prefix("--group=") {
                    let m: usize = v
                        .parse()
                        .map_err(|_| usage_err(format!("invalid --group `{v}`")))?;
                    if m == 0 {
                        return Err(usage_err("--group must be >= 1"));
                    }
                    group = Some(m);
                } else if let Some(v) = arg.strip_prefix("--randomly-seed=") {
                    cfg.randomly_seed = Some(parse_randomly_seed(v)?);
                } else if let Some(v) = arg.strip_prefix("--probe=") {
                    cfg.probes.push(v.to_string());
                } else if let Some(v) = arg.strip_prefix("--vars=") {
                    for name in v.split(',') {
                        let trimmed = name.trim();
                        if !trimmed.is_empty() {
                            cfg.probe_vars.push(trimmed.to_string());
                        }
                    }
                } else if let Some(v) = arg.strip_prefix("--max-hits=") {
                    let n: usize = v
                        .parse()
                        .map_err(|_| usage_err(format!("invalid --max-hits `{v}`")))?;
                    if n == 0 {
                        return Err(usage_err("--max-hits must be >= 1"));
                    }
                    cfg.max_hits = n;
                } else if let Some(v) = arg.strip_prefix("--ignore=") {
                    cfg.ignores.push(v.to_string());
                } else if let Some(v) = arg.strip_prefix("-o=") {
                    cfg.override_ini.push(v.to_string());
                } else if let Some(v) = arg.strip_prefix("--override-ini=") {
                    cfg.override_ini.push(v.to_string());
                } else if let Some(v) = arg.strip_prefix("-W=") {
                    cfg.warnings.push(v.to_string());
                } else if let Some(v) = arg.strip_prefix("--pythonwarnings=") {
                    cfg.warnings.push(v.to_string());
                } else if let Some(v) = arg.strip_prefix("--affected=") {
                    if !v.is_empty() {
                        cfg.affected.push(PathBuf::from(v));
                    }
                } else if let Some(v) = arg.strip_prefix("--progress=") {
                    cfg.progress = crate::progress::ProgressMode::parse(v)
                        .map_err(|e| usage_err(e.to_string()))?;
                } else if let Some(v) = arg.strip_prefix("--python=") {
                    cfg.python = Some(PathBuf::from(v));
                } else if is_benign_pytest_flag(arg) {
                    // Accepted natively without triggering passthrough.
                } else if arg.starts_with('-') {
                    if let Some(base_root) = cfg.root_override.as_deref().or(default_root) {
                        let c_opts = custom_opts_cell.get_or_init(|| {
                            crate::cli_custom_opts::discover_custom_pytest_options(
                                base_root,
                                cfg.config_file.as_deref().or(effective_cfg),
                            )
                        });
                        if c_opts.try_consume_arg(raw, &mut i, &mut cfg.extra_cli_args) {
                            i += 1;
                            continue;
                        }
                    }
                    // Unknown third-party pytest flag: forward transparently to single-process pytest.
                    return build_passthrough_mode(
                        raw,
                        original_cli,
                        format!("unsupported flag {arg}"),
                    );
                } else if affected_awaiting_files {
                    cfg.affected.push(PathBuf::from(arg));
                    cfg.affected_from_git = false;
                } else {
                    cfg.paths.push(arg.to_string());
                }
            }
        }
        i += 1;
    }

    if cfg.shard.is_none() {
        match (splits, group) {
            (Some(n), Some(m)) => {
                if m > n {
                    return Err(usage_err(format!(
                        "invalid --splits/--group: --group {m} exceeds --splits {n}"
                    )));
                }
                cfg.shard = Some((m, n));
            }
            (Some(_), None) | (None, Some(_)) => {
                return Err(usage_err("--splits and --group must be provided together"));
            }
            (None, None) => {}
        }
    }

    Ok(RunMode::Native(Box::new(cfg)))
}

pub fn print_run_help() {
    println!(
        "Execute pytest suites (default command when `run` is omitted)\n\n\
         Usage: ryjin [OPTIONS] [PATHS]...\n\
                ryjin run [OPTIONS] [PATHS]...\n\n\
         Options:\n\
           -k, --keyword <EXPR>         Filter tests by keyword expression\n\
           -m, --markexpr <EXPR>        Filter tests by marker expression\n\
           -n, --workers <N|auto>       Parallel workers (default: auto)\n\
               --io-workers <N|auto|off> Auxiliary blocking-I/O workers (default: spare CPUs)\n\
               --no-io-workers          Disable auxiliary blocking-I/O workers\n\
               --progress <MODE>        Progress output: auto | always | never\n\
               --no-progress            Disable live progress output\n\
               --backend <MODE>         auto | subinterp | fork | spawn\n\
               --subinterp              Shortcut for --backend subinterp\n\
               --cold                   Run without starting the warm daemon\n\
               --warm                   Enable warm daemon even in CI environments\n\
               --daemon-ttl <SEC>       Override daemon idle timeout in seconds\n\
               --require-tests          Exit 5 if zero tests execute (even with --affected)\n\
               --no-fast-asgi           Disable fast ASGI transport optimization\n\
               --no-subproc-zygote      Disable POSIX Python subprocess fork-server\n\
               --replay-cache           Replay unchanged hermetic test-file capsules\n\
               --affected [REF|PATH...] Run tests affected by Git diff or changed files\n\
               --snapshot-update        Update built-in ryjin.snapshot() expectations\n\
               --snapshot-warn-unused   Warn about unused snapshots\n\
               --snapshot-details       Show detailed snapshot diff summary\n\
               --inline-snapshot <MODE> Forward inline-snapshot mode (review uses passthrough)\n\
               --junitxml <PATH>        Write xunit2-compatible JUnit XML report\n\
               --ctrf <PATH>            Write CTRF JSON report\n\
               --reruns <N>             Retry failing tests up to N times\n\
               --reruns-delay <SEC>     Delay between test retries in seconds\n\
               --only-rerun <EXPR>      Only retry failures matching EXPR (repeatable)\n\
               --cov[=SRC]              Enable sys.monitoring coverage\n\
               --cov-branch             Accept pytest-cov branch flag\n\
               --cov-config <PATH>      Read coverage source/fail_under defaults from file\n\
               --cov-append             Merge line hits with previous .ryjin_cache coverage\n\
               --no-cov-on-fail         Skip coverage report and threshold gates on failure\n\
               --cov-context <test>     Accept pytest-cov context mode\n\
               --cov-report <SPEC>      term | term-missing | xml[:PATH] | lcov[:PATH] | json[:PATH]\n\
               --cov-fail-under <PCT>   Fail when total coverage is below PCT\n\
               --diff-cov [REF]         Report coverage of changed executable lines (git diff)\n\
               --diff-cov-fail-under <P> Fail when diff coverage is below P%\n\
               --durations <N>          Show N slowest setup/call/teardown durations (0=all)\n\
               --durations-min <SEC>    Minimal duration in seconds for --durations (default: 0.005)\n\
               --timeout <SEC>          Hard wall-clock execution timeout\n\
           -x, --exitfirst              Exit instantly on first error or failed test\n\
               --maxfail <N>            Exit after first N failures or errors (0 disables)\n\
               --lf, --last-failed      Rerun only the tests that failed at the last run\n\
               --ff, --failed-first     Run failed tests first, then the remaining tests\n\
               --lfnf <all|none>        Action when no tests failed previously (alias: --last-failed-no-failures)\n\
               --cache-clear            Remove all cache contents at start of test run\n\
               --shard <M/N>            Run 1-indexed shard M of N (duration-weighted)\n\
               --splits <N> --group <M> pytest-split compatible alias for --shard M/N\n\
               --randomly-seed <SEED>   Deterministic shuffle preserving stateful module order\n\
               --dist <MODE>            Scheduler hint: load | loadscope | loadfile | loadgroup | worksteal | no\n\
               --llm                    Compact JSONL with 1st-party frame elision and redaction\n\
               --llm-full-tb            Include full tracebacks in --llm mode\n\
               --expect-red             Validate failing TDD test (exit 0 only on valid_red)\n\
               --locals                 Capture failure frame locals with zero re-execution\n\
               --probe <TARGET>         One-shot sys.monitoring probe (module:qualname or file.py:line)\n\
               --vars <CSV>             Limit --probe locals to listed variable names\n\
               --max-hits <N>           Maximum --probe hits per target (default: 1)\n\
               --ignore <PATH>          Ignore path during collection\n\
               --ignore-glob <GLOB>     Ignore path glob during collection (repeatable)\n\
               --deselect <NODEID>      Deselect nodeid prefix during collection (repeatable)\n\
               --basetemp <DIR>         Root temporary directory for pytest tmp_path\n\
           -c, --config-file <PATH>     Load pytest configuration from PATH\n\
               --import-mode <MODE>     prepend | append | importlib\n\
               --pyargs                 Interpret positional arguments as Python package/module names\n\
               --disable-warnings       Disable warning summaries and reporting\n\
           -p <PLUGIN>                  Enable or disable (no:<PLUGIN>) pytest plugins\n\
           -o, --override-ini <K=V>     Override pytest ini option\n\
           -W, --pythonwarnings <FILT>  Warning filter\n\
               --benchmark-disable      Use built-in zero-overhead benchmark fixture\n\
               --python <PATH>          Explicit Python interpreter path"
    );
}

#[cfg(test)]
#[path = "cli_tests.rs"]
mod tests;
