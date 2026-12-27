//! `notify`-driven file watcher (`ryjin watch`) with debounced semantic early cutoff,
//! `heki_semantic` `--affected` re-execution, and optional `--dap` / `--break-on-fail` server mode.

use crate::affected;
use crate::daemon;
use crate::pure_opt::{self, EarlyCutoffOutcome};
use anyhow::{Context, Result};
use notify::{Event, RecursiveMode, Watcher};
use serde_json::json;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct WatchOptions {
    pub paths: Vec<String>,
    pub keyword: Option<String>,
    pub markexpr: Option<String>,
    pub workers: usize,
    pub cov: bool,
    pub llm: bool,
    pub locals: bool,
    pub python: Option<PathBuf>,
    pub dap_addr: Option<String>,
    pub break_on_fail: bool,
    pub debounce_ms: u64,
    pub max_cycles: Option<usize>,
}

fn is_watched_python_file(root: &Path, path: &Path) -> Option<PathBuf> {
    if path.extension().and_then(|e| e.to_str()) != Some("py") {
        return None;
    }
    let rel = path.strip_prefix(root).ok()?;
    for comp in rel.components() {
        let name = comp.as_os_str().to_string_lossy();
        if matches!(
            name.as_ref(),
            ".git"
                | ".ryjin_cache"
                | "__pycache__"
                | ".venv"
                | "venv"
                | "target"
                | "site"
                | ".cache"
                | "dist"
        ) {
            return None;
        }
    }
    Some(rel.to_path_buf())
}

fn run_dap_watch(root: &Path, opts: &WatchOptions, addr: &str) -> Result<()> {
    let py = daemon::resolve_python(root, opts.python.as_deref());
    let script = daemon::script_path()?;
    let payload = json!({
        "targets": opts.paths,
        "keyword": opts.keyword,
        "markexpr": opts.markexpr,
        "workers": 1,
        "cov": opts.cov,
        "llm": opts.llm,
        "locals": opts.locals,
        "dap_addr": addr,
        "break_on_fail": opts.break_on_fail,
    });
    let payload_str = serde_json::to_string(&payload)?;
    let mut cmd = Command::new(&py);
    daemon::configure_python_child_env(&mut cmd, &py);
    let mut child = cmd
        .arg(&script)
        .arg("--dap")
        .arg(addr)
        .arg(root)
        .env("RYJIN_DAP_REQUEST", payload_str)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .with_context(|| format!("failed to launch DAP watch host with {}", py.display()))?;
    let status = child.wait()?;
    if !status.success() {
        std::process::exit(status.code().unwrap_or(1));
    }
    Ok(())
}

pub fn run_watch_cycle(root: &Path, opts: &WatchOptions, changed: &[PathBuf]) -> Result<()> {
    let t0 = Instant::now();
    let mut targets = opts.paths.clone();
    let mut pending_green: Vec<(String, String)> = Vec::new();
    let can_record_green =
        opts.paths.is_empty() && opts.keyword.is_none() && opts.markexpr.is_none();

    if !changed.is_empty() {
        match pure_opt::check_semantic_early_cutoff(root, changed) {
            EarlyCutoffOutcome::CutoffHit { checked_files, .. } => {
                let wall_ms = t0.elapsed().as_secs_f64() * 1000.0;
                if opts.llm {
                    println!(
                        "{}",
                        json!({
                            "t": "summary",
                            "early_cutoff": true,
                            "checked_files": checked_files,
                            "passed": 0,
                            "failed": 0,
                            "skipped": 0,
                            "wall_ms": (wall_ms * 100.0).round() / 100.0,
                        })
                    );
                } else {
                    println!(
                        "ryjin watch: Early Cutoff (0 semantic changes across {checked_files} file(s), {wall_ms:.1} ms)"
                    );
                }
                return Ok(());
            }
            EarlyCutoffOutcome::NeedsExecution {
                semantically_changed,
                computed_hashes,
                ..
            } => {
                pending_green = computed_hashes;
                let aff = affected::compute_affected_tests(root, &semantically_changed)?;
                if aff.affected_test_files.is_empty() {
                    if can_record_green && !aff.fallback_full_suite {
                        pure_opt::record_green_hashes(root, &pending_green);
                    }
                    if opts.llm {
                        println!(
                            "{}",
                            json!({"t": "summary", "passed": 0, "failed": 0, "skipped": 0, "affected_files": 0})
                        );
                    } else {
                        println!("ryjin watch: 0 tests affected");
                    }
                    return Ok(());
                }
                targets = aff.affected_test_files;
            }
        }
    }

    let req = json!({
        "cmd": "run",
        "targets": targets,
        "keyword": opts.keyword,
        "markexpr": opts.markexpr,
        "workers": opts.workers,
        "backend": "auto",
        "cov": opts.cov,
        "llm": opts.llm,
        "locals": opts.locals,
        "ignores": [],
        "override_ini": [],
        "warnings": [],
        "zero_assert_files": [],
    });
    let resp =
        daemon::send_rpc_with_restart(root, opts.python.as_deref(), &req, None, &mut |_| {})?;
    if !resp["ok"].as_bool().unwrap_or(false) {
        if let Some(msg) = resp["usage_error"].as_str() {
            return Err(crate::cli::cli_addopts::pytest_usage_err(msg));
        }
        anyhow::bail!("ryjin watch worker error: {resp}");
    }
    let passed = resp["passed"].as_u64().unwrap_or(0);
    let failed = resp["failed"].as_u64().unwrap_or(0);
    let skipped = resp["skipped"].as_u64().unwrap_or(0);
    let wall_ms = t0.elapsed().as_secs_f64() * 1000.0;

    if failed == 0 && can_record_green && !pending_green.is_empty() {
        pure_opt::record_green_hashes(root, &pending_green);
    }

    if opts.llm {
        if let Some(arr) = resp["failures"].as_array() {
            for f in arr {
                let mut ev = json!({
                    "t": "fail",
                    "id": f["node_id"],
                    "msg": f["longrepr"],
                });
                if let Some(loc) = f.get("locals")
                    && !loc.is_null()
                {
                    ev["locals"] = loc.clone();
                }
                println!("{ev}");
            }
        }
        println!(
            "{}",
            json!({
                "t": "summary",
                "backend": resp["backend_used"].as_str().unwrap_or("auto"),
                "passed": passed,
                "failed": failed,
                "skipped": skipped,
                "wall_ms": (wall_ms * 100.0).round() / 100.0,
            })
        );
    } else {
        println!(
            "ryjin watch: {passed} passed, {failed} failed, {skipped} skipped in {wall_ms:.1} ms"
        );
        if let Some(arr) = resp["failures"].as_array() {
            for f in arr {
                println!(
                    "FAIL {}\n{}",
                    f["node_id"].as_str().unwrap_or(""),
                    f["longrepr"].as_str().unwrap_or("")
                );
            }
        }
    }
    Ok(())
}

pub fn run_watch(root: &Path, opts: &WatchOptions) -> Result<()> {
    if let Some(addr) = &opts.dap_addr {
        return run_dap_watch(root, opts, addr);
    }

    let (tx, rx) = mpsc::channel::<notify::Result<Event>>();
    let mut watcher =
        notify::recommended_watcher(tx).context("failed to initialize filesystem watcher")?;
    watcher.watch(root, RecursiveMode::Recursive)?;

    let mut cycles = 0usize;
    run_watch_cycle(root, opts, &[])?;
    cycles += 1;
    if opts.max_cycles.is_some_and(|max| cycles >= max) {
        return Ok(());
    }

    if !opts.llm {
        println!(
            "ryjin watch: watching {} for Python changes...",
            root.display()
        );
    }

    let debounce = Duration::from_millis(opts.debounce_ms.max(20));
    let mut pending: BTreeSet<PathBuf> = BTreeSet::new();
    let mut last_event: Option<Instant> = None;

    loop {
        match rx.recv_timeout(Duration::from_millis(25)) {
            Ok(Ok(event)) => {
                for p in event.paths {
                    if let Some(rel) = is_watched_python_file(root, &p) {
                        pending.insert(rel);
                        last_event = Some(Instant::now());
                    }
                }
            }
            Ok(Err(err)) => {
                eprintln!("ryjin watch: watcher error: {err}");
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }

        if let Some(t) = last_event
            && t.elapsed() >= debounce
            && !pending.is_empty()
        {
            let batch: Vec<PathBuf> = pending.iter().cloned().collect();
            pending.clear();
            last_event = None;
            if let Err(err) = run_watch_cycle(root, opts, &batch) {
                if opts.llm {
                    println!(
                        "{}",
                        json!({
                            "t": "error",
                            "msg": format!("{err:#}"),
                        })
                    );
                } else {
                    eprintln!("ryjin watch: {err:#}");
                }
            }
            cycles += 1;
            if opts.max_cycles.is_some_and(|max| cycles >= max) {
                break;
            }
        }
    }
    Ok(())
}
