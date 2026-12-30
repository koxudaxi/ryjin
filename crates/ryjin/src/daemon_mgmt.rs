//! Daemon discovery/management (`list`, `stop --all`), CI cold-mode defaults,
//! environment diagnostics, and supervised strict pytest passthrough execution.

use crate::cli::{self, RunConfig, RunMode};
use crate::cov_config;
use crate::daemon::{self, DaemonEndpoint};
use crate::diff_cov;
use crate::doctor;
use crate::durations;
use crate::red_green;
use crate::snapshot;
use crate::uv_workspace;
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Scan `temp_dir()` for active ryjin daemon endpoints (`ryjin_*.sock`, `ryjin_*.endpoint.json`, `ryjin_*.ep`).
pub fn discover_daemon_endpoints() -> Vec<DaemonEndpoint> {
    let dir = std::env::temp_dir();
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut found: Vec<(PathBuf, DaemonEndpoint)> = Vec::new();
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("ryjin_") {
            continue;
        }
        let path = entry.path();
        #[cfg(unix)]
        if name.ends_with(".sock") {
            found.push((path.clone(), DaemonEndpoint::UnixSocket(path)));
            continue;
        }
        if name.ends_with(".endpoint.json") || name.ends_with(".ep") {
            found.push((
                path.clone(),
                DaemonEndpoint::LoopbackTcp {
                    endpoint_file: path,
                },
            ));
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found.into_iter().map(|(_, ep)| ep).collect()
}

/// Probe all discovered ryjin daemon endpoints and return status entries for live daemons.
pub fn list_daemons() -> Vec<Value> {
    let mut active = Vec::new();
    for ep in discover_daemon_endpoints() {
        if let Ok(st) = daemon::send_rpc_endpoint(&ep, &json!({"cmd": "status"}), Some(1.0)) {
            active.push(json!({
                "endpoint": ep.display_path().to_string_lossy(),
                "alive": true,
                "status": st,
            }));
        }
    }
    active
}

/// Stop all discovered ryjin daemons and clean up stale endpoint files.
pub fn stop_all_daemons() -> usize {
    let mut stopped = 0usize;
    for ep in discover_daemon_endpoints() {
        let tcp_pid = match &ep {
            DaemonEndpoint::LoopbackTcp { endpoint_file } => std::fs::read_to_string(endpoint_file)
                .ok()
                .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                .and_then(|v| v["pid"].as_u64().map(|n| n as u32)),
            #[cfg(unix)]
            DaemonEndpoint::UnixSocket(_) => None,
        };
        let stop_ok = daemon::send_rpc_endpoint(&ep, &json!({"cmd": "stop"}), Some(2.0)).is_ok();
        if stop_ok {
            stopped += 1;
        } else if let Some(pid) = tcp_pid {
            daemon::kill_pid(pid);
            stopped += 1;
        }
        let _ = std::fs::remove_file(ep.display_path());
    }
    stopped
}

pub fn is_ci_env() -> bool {
    let is_truthy = |name: &str| {
        std::env::var(name).ok().is_some_and(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "true" | "1" | "yes" | "on"
            )
        })
    };
    is_truthy("CI") || is_truthy("GITHUB_ACTIONS")
}

/// Determine whether a run should execute cold: defaults to cold under CI unless
/// `--warm` or `RYJIN_DAEMON=1` is set or a warm daemon endpoint already exists.
pub fn effective_cold_mode(root: &Path, cfg: &RunConfig) -> bool {
    if cfg.cold {
        return true;
    }
    if cfg.pyargs && crate::runner::has_external_pyargs_targets(root, &cfg.paths) {
        return true;
    }
    if cfg.warm {
        return false;
    }
    let daemon_env_enabled = std::env::var("RYJIN_DAEMON").ok().is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    });
    if daemon_env_enabled {
        return false;
    }
    if is_ci_env() && !daemon::endpoint_for(root, cfg.python.as_deref()).exists() {
        return true;
    }
    false
}

/// Verify that the resolved Python interpreter can `import pytest`, returning a clear
/// actionable diagnostic when missing.
pub fn ensure_pytest_importable(root: &Path, explicit_python: Option<&Path>) -> Result<PathBuf> {
    let (py, source) = daemon::resolve_python_with_source(root, explicit_python);
    if cov_config::python_has_module(root, explicit_python, "pytest") {
        return Ok(py);
    }
    bail!(
        "ryjin: `pytest` is not importable in the resolved Python environment.\n\
         \x20 Python: {} (selected via {})\n\
         Install pytest in this environment or pass `--python <PATH>`:\n\
         \x20 uv add --dev pytest\n\
         \x20 pip install \"ryjin[pytest]\"\n\
         \x20 uvx --with pytest ryjin",
        py.display(),
        source
    );
}

pub fn has_prior_green_marker(root: &Path) -> bool {
    let cache_dir = root.join(".ryjin_cache");
    if cache_dir.join("green_ok_v1").is_file() || cache_dir.join("sem_hashes_v1.json").is_file() {
        return true;
    }
    std::fs::read_dir(&cache_dir).ok().is_some_and(|rd| {
        rd.flatten().any(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            n.starts_with("sem_hashes_v2_") && n.ends_with(".json")
        })
    })
}

pub fn record_green_marker(root: &Path) {
    let cache_dir = root.join(".ryjin_cache");
    if std::fs::create_dir_all(&cache_dir).is_ok() {
        let _ = std::fs::write(cache_dir.join("green_ok_v1"), b"1\n");
    }
}

pub struct PassthroughExecOptions<'a> {
    pub root: &'a Path,
    pub python: Option<&'a Path>,
    pub pytest_args: &'a [String],
    pub jb_runner_script: Option<&'a Path>,
    pub reason: &'a str,
    pub llm: bool,
    pub llm_full_tb: bool,
    pub timeout_sec: Option<f64>,
    pub require_tests: bool,
}

struct SanitizedPassthroughArgs {
    args: Vec<String>,
    stripped_xdist: bool,
    stripped_cov: bool,
    cov_fail_under_unverified: bool,
}

fn is_xdist_flag_with_val(arg: &str) -> bool {
    matches!(
        arg,
        "-n" | "--workers" | "--numprocesses" | "--dist" | "--maxprocesses"
    )
}

fn is_xdist_inline_flag(arg: &str) -> bool {
    arg.starts_with("-n=")
        || arg.starts_with("--workers=")
        || arg.starts_with("--numprocesses=")
        || arg.starts_with("--dist=")
        || arg.starts_with("--maxprocesses=")
        || (arg.starts_with("-n")
            && arg.len() > 2
            && (arg[2..].bytes().all(|b| b.is_ascii_digit())
                || matches!(&arg[2..], "auto" | "logical")))
}

fn is_cov_flag_with_val(arg: &str) -> bool {
    matches!(
        arg,
        "--cov-report" | "--cov-fail-under" | "--cov-config" | "--cov-context"
    )
}

fn is_cov_bool_or_inline_flag(arg: &str) -> bool {
    matches!(
        arg,
        "--cov" | "--no-cov" | "--cov-branch" | "--cov-append" | "--no-cov-on-fail"
    ) || arg.starts_with("--cov=")
        || arg.starts_with("--cov-report=")
        || arg.starts_with("--cov-fail-under=")
        || arg.starts_with("--cov-config=")
        || arg.starts_with("--cov-context=")
}

fn sanitize_passthrough_plugin_args(
    raw_args: &[String],
    has_xdist: bool,
    has_pytest_cov: bool,
) -> SanitizedPassthroughArgs {
    let mut out = Vec::with_capacity(raw_args.len());
    let mut after_dd = false;
    let mut stripped_xdist = false;
    let mut stripped_cov = false;
    let mut cov_fail_under_unverified = false;
    let mut seen_cov_source = false;
    let mut i = 0usize;

    while i < raw_args.len() {
        let arg = raw_args[i].as_str();
        if !after_dd && arg == "--" {
            after_dd = true;
            out.push(raw_args[i].clone());
            i += 1;
            continue;
        }
        if !after_dd {
            if !has_xdist {
                if is_xdist_flag_with_val(arg) {
                    stripped_xdist = true;
                    i += if i + 1 < raw_args.len() { 2 } else { 1 };
                    continue;
                }
                if is_xdist_inline_flag(arg) {
                    stripped_xdist = true;
                    i += 1;
                    continue;
                }
            } else if arg == "--workers" && i + 1 < raw_args.len() {
                out.push("-n".to_string());
                out.push(raw_args[i + 1].clone());
                i += 2;
                continue;
            } else if let Some(v) = arg.strip_prefix("--workers=") {
                out.push(format!("-n={v}"));
                i += 1;
                continue;
            }

            if !has_pytest_cov {
                if arg == "--cov-fail-under" || arg.starts_with("--cov-fail-under=") {
                    cov_fail_under_unverified = true;
                }
                if arg == "--cov" {
                    stripped_cov = true;
                    if crate::cli_flags::cov_next_token_is_source(raw_args, i, seen_cov_source) {
                        seen_cov_source = true;
                        i += 2;
                    } else {
                        i += 1;
                    }
                    continue;
                }
                if let Some(v) = arg.strip_prefix("--cov=") {
                    stripped_cov = true;
                    if !v.is_empty() {
                        seen_cov_source = true;
                    }
                    i += 1;
                    continue;
                }
                if is_cov_flag_with_val(arg) {
                    stripped_cov = true;
                    i += if i + 1 < raw_args.len() { 2 } else { 1 };
                    continue;
                }
                if is_cov_bool_or_inline_flag(arg) {
                    stripped_cov = true;
                    i += 1;
                    continue;
                }
            }
        }
        out.push(raw_args[i].clone());
        i += 1;
    }

    SanitizedPassthroughArgs {
        args: out,
        stripped_xdist,
        stripped_cov,
        cov_fail_under_unverified,
    }
}

fn insert_before_double_dash(args: &mut Vec<String>, extra: &[String]) {
    let pos = args.iter().position(|a| a == "--").unwrap_or(args.len());
    args.splice(pos..pos, extra.iter().cloned());
}

fn prepend_pythonpath(cmd: &mut Command, host_dir: &Path) {
    let mut dirs = vec![host_dir.to_path_buf()];
    if let Some(existing) = std::env::var_os("PYTHONPATH") {
        dirs.extend(std::env::split_paths(&existing));
    }
    if let Ok(joined) = std::env::join_paths(dirs) {
        cmd.env("PYTHONPATH", joined);
    }
}

/// Execute `pytest` passthrough under the strict contract:
/// stderr notice, missing-pytest diagnostic, missing xdist/pytest-cov stripping,
/// pure JSONL plugin on `--llm`, and Rust wall-clock `--timeout` supervision.
pub fn run_passthrough_strict(opts: &PassthroughExecOptions<'_>) -> Result<i32> {
    eprintln!("ryjin: passthrough to pytest (reason: {})", opts.reason);
    let py = ensure_pytest_importable(opts.root, opts.python)?;

    let any_xdist = opts
        .pytest_args
        .iter()
        .take_while(|a| a.as_str() != "--")
        .any(|a| is_xdist_flag_with_val(a) || is_xdist_inline_flag(a));
    let any_cov = opts
        .pytest_args
        .iter()
        .take_while(|a| a.as_str() != "--")
        .any(|a| is_cov_flag_with_val(a) || is_cov_bool_or_inline_flag(a));

    let has_xdist = if any_xdist {
        cov_config::python_has_module(opts.root, opts.python, "xdist")
    } else {
        true
    };
    let has_pytest_cov = if any_cov {
        cov_config::python_has_pytest_cov(opts.root, opts.python)
    } else {
        true
    };

    let mut sanitized =
        sanitize_passthrough_plugin_args(opts.pytest_args, has_xdist, has_pytest_cov);
    if sanitized.stripped_xdist {
        eprintln!(
            "ryjin: warning: stripping xdist flags (-n/--workers/--dist) during passthrough because `pytest-xdist` is not installed"
        );
    }
    if sanitized.stripped_cov {
        eprintln!(
            "ryjin: warning: stripping coverage flags (--cov*) during passthrough because `pytest-cov` is not installed"
        );
    }

    let mut cmd = Command::new(&py);
    daemon::configure_python_child_env(&mut cmd, &py);
    cmd.current_dir(opts.root)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());

    if opts.llm {
        let host_script = daemon::script_path()?;
        if let Some(host_dir) = host_script.parent() {
            prepend_pythonpath(&mut cmd, host_dir);
        }
        cmd.env("RYJIN_PASSTHROUGH_REASON", opts.reason);
        cmd.env("RYJIN_PASSTHROUGH_PYTHON", py.to_string_lossy().as_ref());
        if opts.llm_full_tb {
            cmd.env("RYJIN_PASSTHROUGH_FULL_TB", "1");
        }
        insert_before_double_dash(
            &mut sanitized.args,
            &["-p".to_string(), "ryjin._passthrough_llm".to_string()],
        );
    }

    if let Some(jb) = opts.jb_runner_script {
        cmd.arg(jb).args(&sanitized.args);
    } else {
        cmd.args(["-m", "pytest"]).args(&sanitized.args);
    }

    let t0 = Instant::now();
    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to run passthrough pytest with {}", py.display()))?;

    let exit_code = if let Some(secs) = opts.timeout_sec {
        let deadline = Instant::now() + Duration::from_secs_f64(secs.max(0.05));
        loop {
            if let Some(st) = child.try_wait()? {
                break st.code().unwrap_or(1);
            }
            if Instant::now() >= deadline {
                daemon::kill_pid(child.id());
                let _ = child.kill();
                let _ = child.wait();
                let wall_ms = (t0.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
                if opts.llm {
                    println!(
                        "{}",
                        json!({
                            "t": "fail",
                            "id": "<timeout>",
                            "stage": "call",
                            "exc_type": "TimeoutError",
                            "hit_project_code": false,
                            "msg": format!("Passthrough execution exceeded wall-clock timeout ({secs:.2}s)."),
                        })
                    );
                    println!(
                        "{}",
                        json!({
                            "t": "summary",
                            "status": "failed",
                            "execution_mode": "passthrough",
                            "backend": "pytest-passthrough",
                            "python": py.to_string_lossy(),
                            "collected": 0,
                            "selected": 0,
                            "executed": 0,
                            "passed": 0,
                            "failed": 1,
                            "skipped": 0,
                            "timed_out": true,
                            "fallback_reason": opts.reason,
                            "wall_ms": wall_ms,
                        })
                    );
                } else {
                    eprintln!(
                        "ryjin: passthrough execution exceeded wall-clock timeout ({secs:.2}s); terminated child process."
                    );
                }
                return Ok(1);
            }
            std::thread::sleep(Duration::from_millis(15));
        }
    } else {
        child.wait()?.code().unwrap_or(1)
    };

    if sanitized.cov_fail_under_unverified {
        eprintln!(
            "ryjin: error: --cov-fail-under cannot be verified during passthrough because `pytest-cov` is not installed"
        );
        return Ok(1);
    }

    if opts.require_tests && exit_code == 5 {
        return Ok(5);
    }
    if !opts.llm {
        eprintln!(
            "ryjin: note: completed via pytest passthrough ({})",
            opts.reason
        );
    }

    Ok(exit_code)
}

/// Build an enriched `--llm` summary event for zero-test / early-exit native paths.
#[allow(clippy::too_many_arguments)]
pub fn build_native_zero_llm_summary(
    status: &str,
    backend: &str,
    python: &Path,
    wall_ms: f64,
    extra_kv: Option<(&str, Value)>,
) -> Value {
    let mut s = json!({
        "t": "summary",
        "status": status,
        "execution_mode": "native",
        "backend": backend,
        "python": python.to_string_lossy(),
        "collected": 0,
        "selected": 0,
        "executed": 0,
        "passed": 0,
        "failed": 0,
        "skipped": 0,
        "fallback_reason": Value::Null,
        "wall_ms": (wall_ms * 100.0).round() / 100.0,
    });
    if let Some((k, v)) = extra_kv {
        s[k] = v;
    }
    s
}

pub fn handle_daemon_command(
    default_root: &Path,
    action: &str,
    python: Option<&Path>,
    all: bool,
    json_out: bool,
) -> Result<()> {
    match action {
        "start" => {
            let t0 = Instant::now();
            let (ep, started, status) = daemon::ensure_daemon(default_root, python)?;
            println!(
                "Daemon {} at {} ({:.1} ms): {}",
                if started { "started" } else { "already warm" },
                ep.display_path().display(),
                t0.elapsed().as_secs_f64() * 1000.0,
                status.unwrap_or(json!({}))
            );
        }
        "stop" => {
            if all {
                let count = stop_all_daemons();
                println!("Stopped {count} daemon(s)");
            } else {
                let stopped = daemon::stop_daemon(default_root, python)?;
                let ws_stopped = uv_workspace::stop_workspace_daemons(default_root, python);
                println!("Daemon stopped: {}", stopped || ws_stopped > 0);
            }
        }
        "list" => {
            let daemons = list_daemons();
            if json_out {
                println!("{}", serde_json::to_string_pretty(&daemons)?);
            } else if daemons.is_empty() {
                println!("No active ryjin daemons.");
            } else {
                for d in &daemons {
                    println!(
                        "{} (pid={}, root={})",
                        d["endpoint"].as_str().unwrap_or(""),
                        d["status"]["pid"].as_u64().unwrap_or(0),
                        d["status"]["root"].as_str().unwrap_or(""),
                    );
                }
            }
        }
        "status" => {
            if all {
                println!("{}", serde_json::to_string_pretty(&list_daemons())?);
            } else {
                let ep = daemon::endpoint_for(default_root, python);
                if ep.exists()
                    && let Ok(st) = daemon::send_rpc_endpoint(&ep, &json!({"cmd": "status"}), None)
                {
                    println!("{}", serde_json::to_string_pretty(&st)?);
                } else {
                    println!("Daemon is not running for {}", default_root.display());
                }
            }
        }
        _ => unreachable!(),
    }
    Ok(())
}

pub fn handle_plan_command(default_root: &Path, json: bool, args: Vec<String>) -> Result<()> {
    let json_flag = json || args.iter().any(|a| a == "--json");
    let filtered_args: Vec<String> = args.into_iter().filter(|a| a != "--json").collect();
    match cli::cli_addopts::parse_run_args_with_addopts(default_root, &filtered_args)? {
        RunMode::Help => {
            cli::print_run_help();
            Ok(())
        }
        RunMode::Passthrough {
            root_override,
            python,
            pytest_args,
            reason,
            ..
        } => {
            let root = match root_override {
                Some(r) => r.canonicalize()?,
                None => default_root.to_path_buf(),
            };
            let py = daemon::resolve_python(&root, python.as_deref());
            if json_flag {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "mode": "passthrough",
                        "reason": reason,
                        "python": py.to_string_lossy(),
                        "pytest_args": pytest_args,
                    }))?
                );
            } else {
                println!("ryjin plan: mode=passthrough (reason: {reason})");
            }
            Ok(())
        }
        RunMode::Native(cfg) => {
            let root = match &cfg.root_override {
                Some(r) => r.canonicalize()?,
                None => default_root.to_path_buf(),
            };
            let rep = doctor::build_plan_report(&root, &cfg)?;
            if json_flag {
                let mut v = serde_json::to_value(&rep)?;
                if let Some(obj) = v.as_object_mut() {
                    obj.insert("mode".to_string(), json!("native"));
                }
                println!("{}", serde_json::to_string_pretty(&v)?);
            } else {
                doctor::print_plan_report(&rep);
            }
            Ok(())
        }
    }
}

pub struct NativeRunOutputCtx<'a> {
    pub root: &'a Path,
    pub cfg: &'a RunConfig,
    pub resp: &'a Value,
    pub resolved_py: &'a Path,
    pub llm_status: &'a str,
    pub backend_used: &'a str,
    pub workers_used: u64,
    pub collected: u64,
    pub selected: u64,
    pub executed: u64,
    pub passed: u64,
    pub failed: u64,
    pub total_failed: u64,
    pub skipped: u64,
    pub reruns_total: u64,
    pub flaky_total: u64,
    pub maxfail_reached: bool,
    pub plan_hit: bool,
    pub graph_ms: f64,
    pub wall_ms: f64,
    pub workspace_mode: bool,
    pub fallback_reason: &'a Value,
    pub snap_outcome: &'a snapshot::SnapshotPatchOutcome,
    pub cov_pct_opt: Option<f64>,
    pub cov_term: &'a str,
    pub eff_cov_fail_under: Option<f64>,
    pub cov_fail_under_failed: bool,
    pub diff_cov_summary: Option<&'a diff_cov::DiffCoverageSummary>,
    pub diff_cov_fail_under_failed: bool,
    pub durations_report: Option<&'a durations::DurationsReport>,
    pub red_outcome: Option<&'a red_green::RedOutcome>,
}

pub fn emit_native_run_output(c: &NativeRunOutputCtx<'_>) {
    if c.resp["timed_out"].as_bool().unwrap_or(false)
        && let Some(msg) = c.resp["timeout_stderr"].as_str().filter(|s| !s.is_empty())
    {
        eprintln!("{msg}");
    }
    let probes = c.resp["probes"].as_array();
    if c.cfg.llm {
        if let Some(parr) = probes {
            for p in parr {
                println!("{p}");
            }
        }
        if let Some(arr) = c.resp["failures"].as_array() {
            for fail in arr {
                println!("{}", red_green::build_llm_fail_event(fail));
            }
        }
        for conflict in &c.snap_outcome.conflicts {
            println!(
                "{}",
                json!({
                    "t": "fail",
                    "id": "<snapshot-conflict>",
                    "stage": "teardown",
                    "exc_type": "SnapshotConflictError",
                    "hit_project_code": false,
                    "msg": conflict,
                })
            );
        }
        let mut summary = json!({
            "t": "summary",
            "status": c.llm_status,
            "execution_mode": "native",
            "backend": c.backend_used,
            "python": c.resolved_py.to_string_lossy(),
            "collected": c.collected,
            "selected": c.selected,
            "executed": c.executed,
            "passed": c.passed,
            "failed": c.total_failed,
            "skipped": c.skipped,
            "fallback_reason": c.fallback_reason,
            "cov_lines_hit": c.resp["cov_lines_hit"],
            "wall_ms": (c.wall_ms * 100.0).round() / 100.0,
        });
        if c.cfg.snapshot_update {
            summary["snapshots_updated"] = json!(c.snap_outcome.snapshots_updated);
        }
        if let Some(pct) = c.cov_pct_opt {
            summary["cov_pct"] = json!((pct * 100.0).round() / 100.0);
        }
        if c.cov_fail_under_failed {
            summary["cov_fail_under_failed"] = json!(true);
        }
        if c.resp["timed_out"].as_bool().unwrap_or(false) {
            summary["timed_out"] = json!(true);
        }
        if c.maxfail_reached {
            summary["maxfail_reached"] = json!(true);
        }
        if let Some(code) = c.resp["session_exit_code"].as_i64() {
            summary["session_exit_code"] = json!(code);
            if let Some(reason) = c.resp["session_exit_reason"].as_str()
                && !reason.is_empty()
            {
                summary["session_exit_reason"] = json!(reason);
            }
        }
        if c.reruns_total > 0 {
            summary["reruns"] = json!(c.reruns_total);
            if c.flaky_total > 0 {
                summary["flaky"] = json!(c.flaky_total);
            }
        }
        if let Some(red) = c.red_outcome {
            summary["red_status"] = json!(red.status);
            if let Some(hint) = red.hint {
                summary["red_hint"] = json!(hint);
            }
        }
        if let Some(dc) = c.diff_cov_summary {
            diff_cov::attach_llm_fields(&mut summary, dc, c.diff_cov_fail_under_failed);
        }
        if let Some(dr) = c.durations_report {
            durations::attach_llm_durations(&mut summary, dr);
        }
        if let Some(hits) = c.resp.get("replay_hits") {
            summary["replay_hits"] = hits.clone();
            if let Some(misses) = c.resp.get("replay_misses") {
                summary["replay_misses"] = misses.clone();
            }
            if let Some(unreplayed) = c.resp.get("replay_unreplayed").and_then(Value::as_array)
                && !unreplayed.is_empty()
            {
                summary["replay_unreplayed"] = Value::Array(unreplayed.clone());
            }
            if let Some(nofork) = c
                .resp
                .get("replay_nofork_reasons")
                .and_then(Value::as_array)
                && !nofork.is_empty()
            {
                summary["replay_nofork_reasons"] = Value::Array(nofork.clone());
            }
        }
        if c.workspace_mode
            && let Some(ws_mems) = c.resp.get("workspace_members")
        {
            summary["workspace_members"] = ws_mems.clone();
        }
        println!("{summary}");
        return;
    }

    if let Some(hdrs) = c.resp["report_header_lines"].as_array() {
        for line in hdrs {
            if let Some(s) = line.as_str() {
                println!("{s}");
            }
        }
    }
    if let Some(parr) = probes {
        for p in parr {
            println!("PROBE {p}");
        }
    }
    if let Some(arr) = c.resp["failures"].as_array() {
        for fail in arr {
            println!(
                "FAIL {}\n{}",
                fail["node_id"].as_str().unwrap_or(""),
                fail["longrepr"].as_str().unwrap_or("")
            );
            if c.cfg.locals
                && let Some(loc) = fail.get("locals")
                && !loc.is_null()
            {
                println!("  locals: {loc}");
            }
        }
    }
    for conflict in &c.snap_outcome.conflicts {
        println!("FAIL <snapshot-conflict>\n{conflict}");
    }
    if let Some(reason) = c.resp["session_exit_reason"].as_str()
        && !reason.is_empty()
    {
        println!("Exit: {reason}");
    }
    if !c.cov_term.is_empty() {
        print!("{}", c.cov_term);
    }
    if let Some(dc) = c.diff_cov_summary {
        print!("{}", diff_cov::format_diff_cov_term(dc));
    }
    if let Some(limit) = c.cfg.durations
        && let Some(dr) = c.durations_report
    {
        print!(
            "{}",
            durations::format_durations_term(dr, limit, c.cfg.durations_min)
        );
    }
    if let Some(summary_lines) = c.resp["terminal_summary_lines"].as_array() {
        for line in summary_lines {
            if let Some(s) = line.as_str() {
                println!("{s}");
            }
        }
    }
    let cov_note = if let Some(pct) = c.cov_pct_opt {
        format!(
            " | cov: {pct:.1}% ({} lines, {} files)",
            c.resp["cov_lines_hit"].as_u64().unwrap_or(0),
            c.resp["cov_files_hit"].as_u64().unwrap_or(0)
        )
    } else {
        String::new()
    };
    let backend_display = if c.backend_used.contains("(pep734-fallback)")
        && let Some(reason) = c
            .fallback_reason
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        let summary_line = reason
            .lines()
            .map(str::trim)
            .find(|l| {
                l.contains("does not support loading in subinterpreters")
                    || l.contains("requires OS process isolation")
            })
            .or_else(|| reason.lines().map(str::trim).find(|l| !l.is_empty()))
            .unwrap_or(reason);
        c.backend_used.replacen(
            "(pep734-fallback)",
            &format!("(pep734-fallback: {summary_line})"),
            1,
        )
    } else {
        c.backend_used.to_string()
    };
    let opt_note = format!(
        " [mode={}, backend={}, workers={}{}, python={}]",
        if effective_cold_mode(c.root, c.cfg) {
            "cold"
        } else if c.plan_hit {
            "warm-plan"
        } else {
            "warm"
        },
        backend_display,
        c.workers_used,
        if c.graph_ms > 0.0 {
            format!(", graph={:.1}ms", c.graph_ms)
        } else {
            String::new()
        },
        c.resolved_py.display(),
    );
    let reruns_note = if c.reruns_total > 0 {
        format!(", {} rerun(s)", c.reruns_total)
    } else {
        String::new()
    };
    let maxfail_note = if c.maxfail_reached {
        " (stopped after maxfail)"
    } else {
        ""
    };
    if !c.cfg.expect_red
        && c.total_failed > 0
        && c.workers_used > 1
        && !has_prior_green_marker(c.root)
    {
        eprintln!(
            "ryjin: hint: parallel run failed on an unverified repo; try `ryjin -n 1` or `ryjin doctor` to diagnose isolation issues."
        );
    }
    if c.workers_used == 1
        && let Some(reason) = c
            .resp
            .get("worker_cap_reason")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        eprintln!("ryjin: note: running with workers=1 ({reason})");
    }
    if !c.cfg.quiet {
        crate::replay_cache::emit_replay_diagnostics_stderr(c.resp);
    }
    println!(
        "ryjin: {} passed, {} failed, {} skipped{reruns_note} in {:.1} ms{maxfail_note}{opt_note}{cov_note}",
        c.passed, c.failed, c.skipped, c.wall_ms
    );
    if let Some(red) = c.red_outcome {
        if let Some(hint) = red.hint {
            println!("ryjin --expect-red: {} ({hint})", red.status);
        } else {
            println!("ryjin --expect-red: {}", red.status);
        }
    }
    if c.cfg.snapshot_update {
        println!(
            "ryjin: updated {} snapshot(s) across {} file(s)",
            c.snap_outcome.snapshots_updated,
            c.snap_outcome.files_updated.len()
        );
    }
    if c.cov_fail_under_failed
        && let Some(th) = c.eff_cov_fail_under
    {
        eprintln!(
            "FAIL Required test coverage of {th:.1}% not reached. Total coverage: {:.1}%",
            c.cov_pct_opt.unwrap_or(0.0)
        );
    }
    if c.diff_cov_fail_under_failed
        && let Some(th) = c.cfg.diff_cov_fail_under
    {
        eprintln!(
            "FAIL Required diff coverage of {th:.1}% not reached. Diff coverage: {:.1}%",
            c.diff_cov_summary.map(|d| d.percent).unwrap_or(0.0)
        );
    }
}

pub(super) fn venv_has_pytest_installed(venv_dir: &Path) -> bool {
    let pytest_bin = if cfg!(windows) {
        venv_dir.join("Scripts").join("pytest.exe")
    } else {
        venv_dir.join("bin").join("pytest")
    };
    if super::is_executable_file(&pytest_bin) {
        return true;
    }
    if cfg!(windows) {
        return venv_dir
            .join("Lib")
            .join("site-packages")
            .join("pytest")
            .join("__init__.py")
            .is_file();
    }
    for lib_name in ["lib", "lib64"] {
        let Ok(entries) = std::fs::read_dir(venv_dir.join(lib_name)) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name.to_string_lossy().starts_with("python")
                && entry
                    .path()
                    .join("site-packages")
                    .join("pytest")
                    .join("__init__.py")
                    .is_file()
            {
                return true;
            }
        }
    }
    false
}

pub(super) fn exe_colocated_venv_python(exe_override: Option<&Path>) -> Option<PathBuf> {
    let exe_cand = if let Some(p) = exe_override {
        p.to_path_buf()
    } else if let Some(arg0) = std::env::args_os().next().map(PathBuf::from) {
        if super::has_path_component(&arg0) && super::is_executable_file(&arg0) {
            arg0
        } else if !arg0.as_os_str().is_empty()
            && let Some(found) = super::find_exe_in_path(&arg0, false)
        {
            found
        } else {
            std::env::current_exe().ok()?
        }
    } else {
        std::env::current_exe().ok()?
    };
    let exe_abs = std::path::absolute(&exe_cand).unwrap_or(exe_cand);
    let bin_dir = exe_abs.parent()?;
    let venv_dir = bin_dir.parent()?;
    if super::is_pre_commit_env_path(venv_dir) || !venv_dir.join("pyvenv.cfg").is_file() {
        return None;
    }
    let co_py = bin_dir.join(if cfg!(windows) {
        "python.exe"
    } else {
        "python"
    });
    super::is_executable_file(&co_py).then(|| std::path::absolute(&co_py).unwrap_or(co_py))
}

pub(super) fn dirs_match_canonical(a: &Path, b: &Path) -> bool {
    a == b
        || std::fs::canonicalize(a)
            .ok()
            .zip(std::fs::canonicalize(b).ok())
            .is_some_and(|(ca, cb)| ca == cb)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_passthrough_strips_space_separated_cov_sources_without_dropping_targets() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();

        let dcg = sanitize_passthrough_plugin_args(
            &s(&[
                "--cov",
                "datamodel_code_generator",
                "--cov",
                "tests",
                "--cov",
                "scripts.ci_coverage",
                "--cov",
                "scripts.select_ci_test_shard",
                "tests/test_a.py",
            ]),
            true,
            false,
        );
        assert!(dcg.stripped_cov);
        assert_eq!(dcg.args, vec!["tests/test_a.py"]);

        let bare = sanitize_passthrough_plugin_args(&s(&["--cov", "tests/"]), true, false);
        assert!(bare.stripped_cov);
        assert_eq!(bare.args, vec!["tests/"]);

        let eq_then_tests = sanitize_passthrough_plugin_args(
            &s(&["--cov=pkg", "--cov", "tests", "-q"]),
            true,
            false,
        );
        assert!(eq_then_tests.stripped_cov);
        assert_eq!(eq_then_tests.args, vec!["-q"]);
    }

    #[cfg(unix)]
    #[test]
    fn resolve_python_handles_symlinked_checkout_and_colocated_exe_venv() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!(
            "ryjin_resolve_py_symlinks_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let real_root = base.join("real_repo");
        let link_root = base.join("link_repo");
        let make_venv = |dir: &Path, with_pytest: bool| {
            let bin = dir.join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            std::fs::write(dir.join("pyvenv.cfg"), "home = /usr/bin\n").unwrap();
            let py = bin.join("python");
            std::fs::write(&py, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&py, std::fs::Permissions::from_mode(0o755)).unwrap();
            let rj = bin.join("ryjin");
            std::fs::write(&rj, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&rj, std::fs::Permissions::from_mode(0o755)).unwrap();
            if with_pytest {
                let pt = bin.join("pytest");
                std::fs::write(&pt, "#!/bin/sh\n").unwrap();
                std::fs::set_permissions(&pt, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            (py, rj)
        };
        let (root_py, _) = make_venv(&real_root.join(".venv"), true);
        let (tox_py, tox_rj) = make_venv(&real_root.join(".tox/env"), true);
        let (out_py, out_rj) = make_venv(&base.join("outside"), true);
        let (_tool_py, tool_rj) = make_venv(&base.join("isolated_tool"), false);
        std::os::unix::fs::symlink(&real_root, &link_root).unwrap();

        // Symlinked checkout with VIRTUAL_ENV pointing to real path selects `.tox/env`.
        let (got, src) = crate::daemon::resolve_python_with_source_inner(
            &link_root,
            None,
            Some(real_root.join(".tox/env").into_os_string()),
            Some(Path::new("/usr/local/bin/ryjin")),
        );
        assert_eq!(src, "VIRTUAL_ENV");
        assert_eq!(got, std::path::absolute(&tox_py).unwrap());

        // Co-located executable venv with pytest wins over `<root>/.venv` even without VIRTUAL_ENV.
        let (got_out, src_out) =
            crate::daemon::resolve_python_with_source_inner(&real_root, None, None, Some(&out_rj));
        assert_eq!(src_out, "exe-venv");
        assert_eq!(got_out, std::path::absolute(&out_py).unwrap());

        let (got_tox, src_tox) =
            crate::daemon::resolve_python_with_source_inner(&real_root, None, None, Some(&tox_rj));
        assert_eq!(src_tox, "exe-venv");
        assert_eq!(got_tox, std::path::absolute(&tox_py).unwrap());

        // Isolated tool venv without pytest falls back to `<root>/.venv`.
        let (got_tool, src_tool) =
            crate::daemon::resolve_python_with_source_inner(&real_root, None, None, Some(&tool_rj));
        assert_eq!(src_tool, ".venv");
        assert_eq!(got_tool, std::path::absolute(&root_py).unwrap());

        // Sanity: `<root>/.venv` is still selected when neither VIRTUAL_ENV nor exe-venv applies.
        let (got_root, src_root) = crate::daemon::resolve_python_with_source_inner(
            &real_root,
            None,
            None,
            Some(Path::new("/usr/local/bin/ryjin")),
        );
        assert_eq!(src_root, ".venv");
        assert_eq!(got_root, std::path::absolute(&root_py).unwrap());

        let _ = std::fs::remove_dir_all(&base);
    }
}
