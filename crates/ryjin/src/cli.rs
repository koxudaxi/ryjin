//! Drop-in CLI argv normalization, pytest-compatible flag parsing, sharding, and passthrough detection.

use anyhow::{Result, bail};
use std::path::PathBuf;

pub const KNOWN_SUBCOMMANDS: &[&str] = &[
    "collect", "affected", "daemon", "doctor", "plan", "watch", "dev", "attach", "run", "help",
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
    pub backend: String,
    pub subinterp: bool,
    pub cov: bool,
    pub cov_sources: Vec<String>,
    pub cov_reports: Vec<String>,
    pub cov_fail_under: Option<f64>,
    pub cold: bool,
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
    pub quiet: bool,
    pub progress: crate::progress::ProgressMode,
    pub locals: bool,
    pub probes: Vec<String>,
    pub probe_vars: Vec<String>,
    pub max_hits: usize,
    pub ignores: Vec<String>,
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
            backend: "auto".to_string(),
            subinterp: false,
            cov: false,
            cov_sources: Vec::new(),
            cov_reports: Vec::new(),
            cov_fail_under: None,
            cold: false,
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
            quiet: false,
            progress: crate::progress::ProgressMode::Auto,
            locals: false,
            probes: Vec::new(),
            probe_vars: Vec::new(),
            max_hits: 1,
            ignores: Vec::new(),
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
    },
    Help,
}

pub fn resolve_worker_count(raw: &str) -> Result<usize> {
    match raw.trim() {
        "auto" | "logical" => Ok(std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2)
            .max(1)),
        other => {
            let n: usize = other
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid worker count `{other}` for -n"))?;
            Ok(n.max(1))
        }
    }
}

pub fn parse_shard(raw: &str) -> Result<(usize, usize)> {
    let Some((m_s, n_s)) = raw.split_once('/') else {
        bail!("invalid --shard `{raw}`: expected M/N (1-indexed)");
    };
    let m: usize = m_s
        .trim()
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid shard index `{m_s}` in `{raw}`"))?;
    let n: usize = n_s
        .trim()
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid shard count `{n_s}` in `{raw}`"))?;
    if n == 0 || m == 0 || m > n {
        bail!("invalid --shard `{raw}`: require 1 <= M <= N and N >= 1");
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
                .map_err(|_| anyhow::anyhow!("invalid --randomly-seed `{other}`"))?;
            Ok(RandomlySeed::Seed(seed))
        }
    }
}

fn parse_maxfail(raw: &str) -> Result<usize> {
    raw.trim()
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid --maxfail integer `{raw}`"))
}

fn parse_lfnf(raw: &str) -> Result<String> {
    let v = raw.trim();
    if matches!(v, "all" | "none") {
        Ok(v.to_string())
    } else {
        bail!("invalid --last-failed-no-failures `{v}`: expected all or none");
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

fn is_ryjin_only_flag_with_value(arg: &str) -> bool {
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
    )
}

fn is_ryjin_only_bool_flag(arg: &str) -> bool {
    matches!(
        arg,
        "--cold"
            | "--subinterp"
            | "--llm"
            | "--llm-full-tb"
            | "--locals"
            | "--snapshot-update"
            | "--no-progress"
    )
}

pub fn strip_ryjin_flags_for_passthrough(
    raw: &[String],
) -> (
    Option<PathBuf>,
    Option<PathBuf>,
    Option<PathBuf>,
    Vec<String>,
) {
    let mut root_override = None;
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
        if is_ryjin_only_bool_flag(arg) {
            i += 1;
            continue;
        }
        if is_ryjin_only_flag_with_value(arg) {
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
        bail!("flag `{flag}` requires a value");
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
        || arg.starts_with("--durations=")
        || arg.starts_with("--durations-min=")
        || arg.starts_with("--show-capture=")
        || (arg.starts_with("-r") && arg.len() >= 2 && arg.len() <= 8)
}

pub fn parse_run_args(raw: &[String]) -> Result<RunMode> {
    if raw.iter().any(|a| a == "--help" || a == "-h") {
        // Forward `--help` to pytest only if another passthrough flag is also present.
        let has_pt = raw.iter().any(|a| {
            is_passthrough_exact_flag(a) || a.ends_with("_jb_pytest_runner.py") || a == "-p"
        });
        if !has_pt {
            return Ok(RunMode::Help);
        }
    }

    let mut cfg = RunConfig::default();
    let mut splits: Option<usize> = None;
    let mut group: Option<usize> = None;
    let mut after_double_dash = false;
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
        if arg.ends_with("_jb_pytest_runner.py") || is_passthrough_exact_flag(arg) {
            let (root_override, python, jb_runner_script, pytest_args) =
                strip_ryjin_flags_for_passthrough(raw);
            return Ok(RunMode::Passthrough {
                root_override,
                python,
                pytest_args,
                jb_runner_script,
            });
        }
        if arg == "-p" || arg.starts_with("-p=") {
            let (root_override, python, jb_runner_script, pytest_args) =
                strip_ryjin_flags_for_passthrough(raw);
            return Ok(RunMode::Passthrough {
                root_override,
                python,
                pytest_args,
                jb_runner_script,
            });
        }

        match arg {
            "--root" => cfg.root_override = Some(PathBuf::from(next_value(raw, &mut i, arg)?)),
            "-k" | "--keyword" => cfg.keyword = Some(next_value(raw, &mut i, arg)?.to_string()),
            "-m" | "--markexpr" => cfg.markexpr = Some(next_value(raw, &mut i, arg)?.to_string()),
            "-n" | "--workers" | "--numprocesses" => {
                cfg.workers = resolve_worker_count(next_value(raw, &mut i, arg)?)?;
            }
            "--backend" => {
                let v = next_value(raw, &mut i, arg)?;
                if !matches!(v, "auto" | "subinterp" | "fork" | "spawn") {
                    bail!("invalid --backend `{v}`: expected auto, subinterp, fork, or spawn");
                }
                cfg.backend = v.to_string();
            }
            "--inline-snapshot" => {
                let v = next_value(raw, &mut i, arg)?;
                if v.split(',').any(|m| m.trim() == "review") {
                    let (root_override, python, jb_runner_script, pytest_args) =
                        strip_ryjin_flags_for_passthrough(raw);
                    return Ok(RunMode::Passthrough {
                        root_override,
                        python,
                        pytest_args,
                        jb_runner_script,
                    });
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
                    .map_err(|_| anyhow::anyhow!("invalid --reruns integer `{raw_val}`"))?;
            }
            "--reruns-delay" => {
                let raw_val = next_value(raw, &mut i, arg)?;
                let v: f64 = raw_val
                    .parse()
                    .map_err(|_| anyhow::anyhow!("invalid --reruns-delay `{raw_val}`"))?;
                if !v.is_finite() || v < 0.0 {
                    bail!("--reruns-delay must be a non-negative finite number of seconds");
                }
                cfg.reruns_delay = v;
            }
            "--only-rerun" => {
                cfg.only_rerun
                    .push(next_value(raw, &mut i, arg)?.to_string());
            }
            "--subinterp" => cfg.subinterp = true,
            "--cold" => cfg.cold = true,
            "--cov" => cfg.cov = true,
            "--no-cov" => {
                cfg.cov = false;
                cfg.cov_reports.clear();
                cfg.cov_fail_under = None;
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
                    .map_err(|_| anyhow::anyhow!("invalid --cov-fail-under percentage"))?;
                cfg.cov_fail_under = Some(v);
            }
            "--timeout" => {
                let v: f64 = next_value(raw, &mut i, arg)?
                    .parse()
                    .map_err(|_| anyhow::anyhow!("invalid --timeout seconds"))?;
                if v <= 0.0 || !v.is_finite() {
                    bail!("--timeout must be a positive finite number of seconds");
                }
                cfg.timeout_sec = Some(v);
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
                    .map_err(|_| anyhow::anyhow!("invalid --splits integer"))?;
                if n == 0 {
                    bail!("--splits must be >= 1");
                }
                splits = Some(n);
            }
            "--group" => {
                let m: usize = next_value(raw, &mut i, arg)?
                    .parse()
                    .map_err(|_| anyhow::anyhow!("invalid --group integer"))?;
                if m == 0 {
                    bail!("--group must be >= 1");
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
            "-q" | "--quiet" => cfg.quiet = true,
            "--no-progress" => cfg.progress = crate::progress::ProgressMode::Never,
            "--progress" => {
                cfg.progress = crate::progress::ProgressMode::parse(next_value(raw, &mut i, arg)?)?;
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
                    .map_err(|_| anyhow::anyhow!("invalid --max-hits integer"))?;
                if n == 0 {
                    bail!("--max-hits must be >= 1");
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
                    cfg.workers = resolve_worker_count(v)?;
                } else if arg.starts_with("-n") && arg.len() > 2 {
                    cfg.workers = resolve_worker_count(&arg[2..])?;
                } else if let Some(v) = arg.strip_prefix("--workers=") {
                    cfg.workers = resolve_worker_count(v)?;
                } else if let Some(v) = arg.strip_prefix("--numprocesses=") {
                    cfg.workers = resolve_worker_count(v)?;
                } else if let Some(v) = arg.strip_prefix("--backend=") {
                    if !matches!(v, "auto" | "subinterp" | "fork" | "spawn") {
                        bail!("invalid --backend `{v}`: expected auto, subinterp, fork, or spawn");
                    }
                    cfg.backend = v.to_string();
                } else if let Some(v) = arg.strip_prefix("--inline-snapshot=") {
                    if v.split(',').any(|m| m.trim() == "review") {
                        let (root_override, python, jb_runner_script, pytest_args) =
                            strip_ryjin_flags_for_passthrough(raw);
                        return Ok(RunMode::Passthrough {
                            root_override,
                            python,
                            pytest_args,
                            jb_runner_script,
                        });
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
                        .map_err(|_| anyhow::anyhow!("invalid --reruns `{v}`"))?;
                } else if let Some(v) = arg.strip_prefix("--reruns-delay=") {
                    let secs: f64 = v
                        .parse()
                        .map_err(|_| anyhow::anyhow!("invalid --reruns-delay `{v}`"))?;
                    if !secs.is_finite() || secs < 0.0 {
                        bail!("--reruns-delay must be a non-negative finite number of seconds");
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
                        .map_err(|_| anyhow::anyhow!("invalid --cov-fail-under `{v}`"))?;
                    cfg.cov_fail_under = Some(pct);
                } else if let Some(v) = arg.strip_prefix("--timeout=") {
                    let secs: f64 = v
                        .parse()
                        .map_err(|_| anyhow::anyhow!("invalid --timeout `{v}`"))?;
                    if secs <= 0.0 || !secs.is_finite() {
                        bail!("--timeout must be a positive finite number of seconds");
                    }
                    cfg.timeout_sec = Some(secs);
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
                        .map_err(|_| anyhow::anyhow!("invalid --splits `{v}`"))?;
                    if n == 0 {
                        bail!("--splits must be >= 1");
                    }
                    splits = Some(n);
                } else if let Some(v) = arg.strip_prefix("--group=") {
                    let m: usize = v
                        .parse()
                        .map_err(|_| anyhow::anyhow!("invalid --group `{v}`"))?;
                    if m == 0 {
                        bail!("--group must be >= 1");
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
                        .map_err(|_| anyhow::anyhow!("invalid --max-hits `{v}`"))?;
                    if n == 0 {
                        bail!("--max-hits must be >= 1");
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
                    cfg.progress = crate::progress::ProgressMode::parse(v)?;
                } else if let Some(v) = arg.strip_prefix("--python=") {
                    cfg.python = Some(PathBuf::from(v));
                } else if is_benign_pytest_flag(arg) {
                    // Accepted natively without triggering passthrough.
                } else if arg.starts_with('-') {
                    // Unknown third-party pytest flag: forward transparently to single-process pytest.
                    let (root_override, python, jb_runner_script, pytest_args) =
                        strip_ryjin_flags_for_passthrough(raw);
                    return Ok(RunMode::Passthrough {
                        root_override,
                        python,
                        pytest_args,
                        jb_runner_script,
                    });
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
                    bail!("invalid --splits/--group: --group {m} exceeds --splits {n}");
                }
                cfg.shard = Some((m, n));
            }
            (Some(_), None) | (None, Some(_)) => {
                bail!("--splits and --group must be provided together");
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
               --progress <MODE>        Progress output: auto | always | never\n\
               --no-progress            Disable live progress output\n\
               --backend <MODE>         auto | subinterp | fork | spawn\n\
               --subinterp              Shortcut for --backend subinterp\n\
               --cold                   Run without starting the warm daemon\n\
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
               --cov-report <SPEC>      term | term-missing | xml[:PATH] | lcov[:PATH] | json[:PATH]\n\
               --cov-fail-under <PCT>   Fail when total coverage is below PCT\n\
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
               --llm                    Compact JSONL with 1st-party frame elision and redaction\n\
               --llm-full-tb            Include full tracebacks in --llm mode\n\
               --locals                 Capture failure frame locals with zero re-execution\n\
               --probe <TARGET>         One-shot sys.monitoring probe (module:qualname or file.py:line)\n\
               --vars <CSV>             Limit --probe locals to listed variable names\n\
               --max-hits <N>           Maximum --probe hits per target (default: 1)\n\
               --ignore <PATH>          Ignore path during collection\n\
           -o, --override-ini <K=V>     Override pytest ini option\n\
           -W, --pythonwarnings <FILT>  Warning filter\n\
               --benchmark-disable      Use built-in zero-overhead benchmark fixture\n\
               --python <PATH>          Explicit Python interpreter path"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_argv_routes_omitted_run_and_preserves_subcommands() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
        assert_eq!(normalize_argv(s(&["ryjin"])), s(&["ryjin", "run"]));
        assert_eq!(
            normalize_argv(s(&["ryjin", "-k", "foo"])),
            s(&["ryjin", "run", "-k", "foo"])
        );
        assert_eq!(
            normalize_argv(s(&["ryjin", "--root", "/repo", "tests/"])),
            s(&["ryjin", "--root", "/repo", "run", "tests/"])
        );
        assert_eq!(
            normalize_argv(s(&["ryjin", "collect", "tests/"])),
            s(&["ryjin", "collect", "tests/"])
        );
        assert_eq!(
            normalize_argv(s(&["ryjin", "doctor", "--json"])),
            s(&["ryjin", "doctor", "--json"])
        );
        assert_eq!(
            normalize_argv(s(&["ryjin", "--version"])),
            s(&["ryjin", "--version"])
        );
    }

    #[test]
    fn parse_run_args_detects_passthrough_flags_and_ide_runners() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
        for case in [
            vec!["--pdb", "tests/"],
            vec!["-s", "-k", "foo"],
            vec!["--capture=no"],
            vec!["-p", "vscode_pytest", "tests/"],
            vec!["/opt/pycharm/_jb_pytest_runner.py", "tests/test_a.py"],
            vec!["--unknown-plugin-flag", "tests/"],
        ] {
            let mode = parse_run_args(&s(&case)).unwrap();
            assert!(
                matches!(mode, RunMode::Passthrough { .. }),
                "expected passthrough for {case:?}"
            );
        }
    }

    #[test]
    fn parse_run_args_handles_native_v010_flags() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
        let mode = parse_run_args(&s(&[
            "-n",
            "auto",
            "--cov",
            "--cov-report=term-missing",
            "--cov-report=xml:out.xml",
            "--cov-fail-under",
            "80",
            "--timeout",
            "2.5",
            "--splits",
            "4",
            "--group",
            "2",
            "--randomly-seed",
            "42",
            "--llm",
            "--locals",
            "--probe",
            "pkg.mod:fn",
            "--vars",
            "x,y",
            "--max-hits",
            "3",
            "tests/",
        ]))
        .unwrap();
        let RunMode::Native(cfg) = mode else {
            panic!("expected native mode");
        };
        assert!(cfg.workers >= 1);
        assert!(cfg.cov);
        assert_eq!(cfg.cov_reports, vec!["term-missing", "xml:out.xml"]);
        assert_eq!(cfg.cov_fail_under, Some(80.0));
        assert_eq!(cfg.timeout_sec, Some(2.5));
        assert_eq!(cfg.shard, Some((2, 4)));
        assert_eq!(cfg.randomly_seed, Some(RandomlySeed::Seed(42)));
        assert!(cfg.llm && cfg.locals);
        assert_eq!(cfg.probes, vec!["pkg.mod:fn"]);
        assert_eq!(cfg.probe_vars, vec!["x", "y"]);
        assert_eq!(cfg.max_hits, 3);
        assert_eq!(cfg.paths, vec!["tests/"]);
    }

    #[test]
    fn parse_run_args_handles_report_rerun_and_snapshot_flags() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
        let mode = parse_run_args(&s(&[
            "--junitxml",
            "reports/junit.xml",
            "--ctrf=reports/ctrf.json",
            "--reruns",
            "2",
            "--reruns-delay=0.25",
            "--only-rerun",
            "TimeoutError",
            "--only-rerun=ConnectionReset",
            "--snapshot-warn-unused",
            "--snapshot-details",
            "tests/",
        ]))
        .unwrap();
        let RunMode::Native(cfg) = mode else {
            panic!("expected native mode");
        };
        assert_eq!(cfg.junitxml, Some(PathBuf::from("reports/junit.xml")));
        assert_eq!(cfg.ctrf, Some(PathBuf::from("reports/ctrf.json")));
        assert_eq!(cfg.reruns, 2);
        assert_eq!(cfg.reruns_delay, 0.25);
        assert_eq!(cfg.only_rerun, vec!["TimeoutError", "ConnectionReset"]);
        assert!(cfg.snapshot_warn_unused);
        assert!(cfg.snapshot_details);

        let eq_mode = parse_run_args(&s(&[
            "--junit-xml=alt.xml",
            "--ctrf",
            "alt.json",
            "--reruns=3",
            "--reruns-delay",
            "0",
        ]))
        .unwrap();
        let RunMode::Native(eq_cfg) = eq_mode else {
            panic!("expected native mode");
        };
        assert_eq!(eq_cfg.junitxml, Some(PathBuf::from("alt.xml")));
        assert_eq!(eq_cfg.ctrf, Some(PathBuf::from("alt.json")));
        assert_eq!(eq_cfg.reruns, 3);
        assert_eq!(eq_cfg.reruns_delay, 0.0);
    }

    #[test]
    fn parse_run_args_strips_ctrf_and_keeps_junitxml_on_passthrough() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
        let mode = parse_run_args(&s(&[
            "--pdb",
            "--junitxml=out.xml",
            "--ctrf",
            "out.json",
            "--ctrf=other.json",
            "tests/",
        ]))
        .unwrap();
        let RunMode::Passthrough { pytest_args, .. } = mode else {
            panic!("expected passthrough mode");
        };
        assert!(pytest_args.contains(&"--junitxml=out.xml".to_string()));
        assert!(!pytest_args.iter().any(|a| a.starts_with("--ctrf")));
        assert!(!pytest_args.contains(&"out.json".to_string()));
    }

    #[test]
    fn parse_run_args_rejects_invalid_rerun_flags() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
        for bad in [
            vec!["--reruns", "abc"],
            vec!["--reruns=-1"],
            vec!["--reruns-delay", "-0.5"],
            vec!["--reruns-delay=NaN"],
            vec!["--reruns-delay", "inf"],
        ] {
            assert!(
                parse_run_args(&s(&bad)).is_err(),
                "expected error for {bad:?}"
            );
        }
    }

    #[test]
    fn parse_run_args_handles_progress_quiet_and_default_workers() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
        assert!(RunConfig::default().workers >= 1);

        let RunMode::Native(cfg) = parse_run_args(&s(&["-q", "--progress=always"])).unwrap() else {
            panic!("expected native mode");
        };
        assert!(cfg.quiet);
        assert_eq!(cfg.progress, crate::progress::ProgressMode::Always);

        let RunMode::Native(cfg_no) = parse_run_args(&s(&["--no-progress"])).unwrap() else {
            panic!("expected native mode");
        };
        assert_eq!(cfg_no.progress, crate::progress::ProgressMode::Never);

        let RunMode::Native(cfg_sep) = parse_run_args(&s(&["--progress", "never"])).unwrap() else {
            panic!("expected native mode");
        };
        assert_eq!(cfg_sep.progress, crate::progress::ProgressMode::Never);

        assert!(parse_run_args(&s(&["--progress=bogus"])).is_err());

        let RunMode::Passthrough { pytest_args, .. } = parse_run_args(&s(&[
            "--pdb",
            "--progress",
            "always",
            "--progress=never",
            "--no-progress",
            "-q",
            "tests/",
        ]))
        .unwrap() else {
            panic!("expected passthrough mode");
        };
        assert!(pytest_args.contains(&"-q".to_string()));
        assert!(!pytest_args.iter().any(|a| a.starts_with("--progress")));
        assert!(!pytest_args.contains(&"--no-progress".to_string()));
        assert!(!pytest_args.contains(&"always".to_string()));
    }

    #[test]
    fn parse_run_args_handles_maxfail_lastfailed_and_cache_clear() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
        let RunMode::Native(c1) = parse_run_args(&s(&[
            "-x",
            "--lf",
            "--ff",
            "--lfnf=none",
            "--cache-clear",
            "tests/",
        ]))
        .unwrap() else {
            panic!("expected native");
        };
        assert_eq!(c1.maxfail, Some(1));
        assert!(c1.last_failed && c1.failed_first && c1.cache_clear);
        assert_eq!(c1.last_failed_no_failures.as_deref(), Some("none"));

        let RunMode::Native(c2) = parse_run_args(&s(&[
            "--exitfirst",
            "--maxfail=0",
            "--last-failed",
            "--failed-first",
            "--lfnf",
            "all",
        ]))
        .unwrap() else {
            panic!("expected native");
        };
        assert_eq!(c2.maxfail, Some(0));
        assert!(c2.last_failed && c2.failed_first);
        assert_eq!(c2.last_failed_no_failures.as_deref(), Some("all"));

        let RunMode::Native(c3) =
            parse_run_args(&s(&["--maxfail", "2", "--last-failed-no-failures=none"])).unwrap()
        else {
            panic!("expected native");
        };
        assert_eq!(c3.maxfail, Some(2));
        assert_eq!(c3.last_failed_no_failures.as_deref(), Some("none"));

        for bad in [
            vec!["--maxfail", "-1"],
            vec!["--maxfail=abc"],
            vec!["--maxfail=1.5"],
            vec!["--maxfail"],
            vec!["--lfnf=maybe"],
            vec!["--last-failed-no-failures", "skip"],
            vec!["--lfnf"],
        ] {
            assert!(
                parse_run_args(&s(&bad)).is_err(),
                "expected error for {bad:?}"
            );
        }

        let RunMode::Passthrough { pytest_args, .. } = parse_run_args(&s(&[
            "--pdb",
            "-x",
            "--exitfirst",
            "--maxfail=3",
            "--lf",
            "--ff",
            "--lfnf=none",
            "--last-failed-no-failures",
            "all",
            "--cache-clear",
            "tests/",
        ]))
        .unwrap() else {
            panic!("expected passthrough");
        };
        for kept in [
            "-x",
            "--exitfirst",
            "--maxfail=3",
            "--lf",
            "--ff",
            "--lfnf=none",
            "--last-failed-no-failures",
            "all",
            "--cache-clear",
        ] {
            assert!(pytest_args.contains(&kept.to_string()), "missing {kept}");
        }
    }
}
