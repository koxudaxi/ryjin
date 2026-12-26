use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use rustc_hash::FxHashMap;
use ryjin::cli::{self, RandomlySeed, RunConfig, RunMode};
use ryjin::pure_opt::EarlyCutoffOutcome;
use ryjin::{
    affected, collector, coverage, daemon, dev, diff_cov, doctor, durations, lastfailed, prefetch,
    pure_opt, red_green, reports, snapshot, uv_workspace, watch,
};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::Instant;

#[derive(Parser)]
#[command(
    name = "ryjin",
    version,
    about = "Fast Rust + Python drop-in pytest and unittest execution engine"
)]
struct Cli {
    /// Project root directory (defaults to current working directory)
    #[arg(long, global = true)]
    root: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Zero-import parallel static AST test and fixture discovery
    Collect {
        paths: Vec<PathBuf>,
        #[arg(short = 'k', long)]
        keyword: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        list: bool,
    },
    /// Compute affected test files from modified Python modules
    Affected {
        #[arg(long, required = true, num_args = 1..)]
        changed: Vec<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Manage the persistent pre-warmed execution daemon
    Daemon {
        #[arg(value_parser = ["start", "stop", "status"])]
        action: String,
        #[arg(long)]
        python: Option<PathBuf>,
    },
    /// Run static AST diagnostics for global mutations, C-extensions, and zero-assert tests
    Doctor {
        #[arg(long)]
        json: bool,
    },
    /// Preview backend selection, static pruning, and shard assignments without running tests
    Plan {
        #[arg(long)]
        json: bool,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Watch Python files and re-run affected tests (with optional DAP server)
    Watch {
        paths: Vec<String>,
        #[arg(short = 'k', long)]
        keyword: Option<String>,
        #[arg(short = 'm', long)]
        markexpr: Option<String>,
        #[arg(short = 'n', long, default_value_t = 2)]
        workers: usize,
        #[arg(long)]
        cov: bool,
        #[arg(long)]
        llm: bool,
        #[arg(long)]
        locals: bool,
        #[arg(long)]
        python: Option<PathBuf>,
        #[arg(long, num_args = 0..=1, default_missing_value = "127.0.0.1:5678")]
        dap: Option<String>,
        #[arg(long)]
        break_on_fail: bool,
        #[arg(long, default_value_t = 80)]
        debounce_ms: u64,
        #[arg(long)]
        max_cycles: Option<usize>,
    },
    /// Supervise an application command alongside background affected testing
    Dev {
        #[arg(long)]
        cmd: String,
        #[arg(short = 'n', long, default_value_t = 2)]
        workers: usize,
        #[arg(long)]
        llm: bool,
        #[arg(long)]
        python: Option<PathBuf>,
        #[arg(long, default_value_t = 80)]
        debounce_ms: u64,
        #[arg(long)]
        max_cycles: Option<usize>,
    },
    /// Attach a one-shot live probe to a running Python 3.14+ process (PEP 768)
    Attach {
        pid: u32,
        #[arg(long = "probe")]
        probes: Vec<String>,
        #[arg(long = "vars", value_delimiter = ',')]
        vars: Vec<String>,
        #[arg(long, default_value_t = 1)]
        max_hits: usize,
        #[arg(long, default_value_t = 5.0)]
        timeout: f64,
        #[arg(long)]
        python: Option<PathBuf>,
    },
    /// Execute pytest suites (also the default when no subcommand is given)
    Run {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
}

fn resolve_effective_backend(backend: &str, subinterp_flag: bool) -> &'static str {
    if subinterp_flag || backend == "subinterp" {
        "subinterp"
    } else if backend == "spawn" {
        "spawn"
    } else if backend == "fork" {
        "fork"
    } else {
        "auto"
    }
}

fn extract_cov_file_lines(resp: &serde_json::Value) -> FxHashMap<String, Vec<u32>> {
    let mut out = FxHashMap::default();
    if let Some(obj) = resp["cov_file_lines"].as_object() {
        for (k, v) in obj {
            if let Some(arr) = v.as_array() {
                let lines: Vec<u32> = arr
                    .iter()
                    .filter_map(|x| x.as_u64().map(|n| n as u32))
                    .collect();
                out.insert(k.clone(), lines);
            }
        }
    }
    out
}

fn extract_dyn_reach(resp: &serde_json::Value) -> FxHashMap<String, Vec<String>> {
    let mut out = FxHashMap::default();
    if let Some(obj) = resp["dyn_reach"].as_object() {
        for (k, v) in obj {
            if let Some(arr) = v.as_array() {
                let tests: Vec<String> = arr
                    .iter()
                    .filter_map(|x| x.as_str().map(ToOwned::to_owned))
                    .collect();
                if !tests.is_empty() {
                    out.insert(k.clone(), tests);
                }
            }
        }
    }
    out
}

fn persist_unit_durations(root: &Path, resp: &serde_json::Value) {
    let Some(obj) = resp["file_durations_ms"].as_object() else {
        return;
    };
    if obj.is_empty() {
        return;
    }
    let path = root.join(".ryjin_cache").join("durations_v1.json");
    let mut merged: std::collections::BTreeMap<String, f64> = std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    for (k, v) in obj {
        if let Some(ms) = v.as_f64() {
            merged.insert(k.clone(), ms);
        }
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(bytes) = serde_json::to_vec(&merged) {
        let _ = std::fs::write(path, bytes);
    }
}

fn execute_run(root: &Path, cfg: &RunConfig, raw_args: &[String]) -> Result<()> {
    let t_wall = Instant::now();
    let effective_inline_snapshot = cfg
        .inline_snapshot
        .clone()
        .or_else(|| snapshot::read_configured_inline_snapshot_mode(root, &cfg.override_ini));
    if effective_inline_snapshot
        .as_deref()
        .is_some_and(|mode| mode.split(',').any(|m| m.trim() == "review"))
    {
        let (_root_override, python, jb_runner_script, pytest_args) =
            cli::strip_ryjin_flags_for_passthrough(raw_args);
        let py = cfg.python.as_deref().or(python.as_deref());
        let status =
            daemon::run_passthrough_pytest(root, py, &pytest_args, jb_runner_script.as_deref())?;
        if !status.success() {
            std::process::exit(status.code().unwrap_or(1));
        }
        return Ok(());
    }

    let start_epoch_ms = reports::current_epoch_ms();
    let timestamp_iso = reports::format_iso8601_utc(start_epoch_ms);
    let report_opts = reports::read_configured_report_options(root, &cfg.override_ini);
    let resolve_report_path = |p: PathBuf| {
        if p.is_absolute() { p } else { root.join(p) }
    };
    let eff_junitxml = cfg
        .junitxml
        .clone()
        .or(report_opts.junitxml)
        .map(resolve_report_path);
    let eff_ctrf = cfg
        .ctrf
        .clone()
        .or(report_opts.ctrf)
        .map(resolve_report_path);
    let emit_reports = |cases: &[reports::TestCaseRecord], wall_ms: f64| -> Result<()> {
        if let Some(ref junit_path) = eff_junitxml {
            reports::write_junit_xml(
                junit_path,
                &report_opts.junit_suite_name,
                cases,
                wall_ms,
                &timestamp_iso,
            )?;
        }
        if let Some(ref ctrf_path) = eff_ctrf {
            let stop_epoch_ms = reports::current_epoch_ms().max(start_epoch_ms);
            reports::write_ctrf_json(
                ctrf_path,
                env!("CARGO_PKG_VERSION"),
                cases,
                start_epoch_ms,
                stop_epoch_ms,
            )?;
        }
        Ok(())
    };

    let mut cfg_eff = cfg.clone();
    if let Some(cand) = cfg_eff.diff_cov_positional_candidate.take() {
        let is_path_like =
            root.join(&cand).exists() || cand.ends_with(".py") || cand.contains("::");
        if is_path_like {
            cfg_eff.paths.push(cand);
        } else {
            cfg_eff.diff_cov = Some(Some(cand));
        }
    }
    let cfg = &cfg_eff;

    let lf_opts = lastfailed::read_config(root, &cfg.override_ini);
    let eff_maxfail = cfg.maxfail.or(lf_opts.maxfail);
    let eff_lf = cfg.last_failed || lf_opts.last_failed;
    let eff_ff = cfg.failed_first || lf_opts.failed_first;
    let eff_lfnf = cfg
        .last_failed_no_failures
        .clone()
        .unwrap_or(lf_opts.last_failed_no_failures);
    if cfg.cache_clear || lf_opts.cache_clear {
        lastfailed::clear_caches(root, &lf_opts.cache_dir);
    }
    let prev_lastfailed = lastfailed::load_lastfailed(root, &lf_opts.cache_dir);

    let effective_backend = resolve_effective_backend(&cfg.backend, cfg.subinterp);
    let user_paths_was_empty = cfg.paths.is_empty();
    let mut targets = cfg.paths.clone();
    let mut changed_files: Vec<PathBuf> = Vec::new();
    let mut force_full_suite = false;
    let affected_active = cfg.affected_from_git || !cfg.affected.is_empty();
    let emit_zero_tests = |msg: &str, extra_kv: Option<(&str, u64)>| -> Result<()> {
        let wall_ms = t_wall.elapsed().as_secs_f64() * 1000.0;
        emit_reports(&[], wall_ms)?;
        if cfg.expect_red {
            red_green::exit_no_tests_expect_red(cfg.llm, wall_ms, extra_kv);
        }
        if cfg.llm {
            let mut s = json!({
                "t": "summary",
                "passed": 0,
                "failed": 0,
                "skipped": 0,
                "wall_ms": (wall_ms * 100.0).round() / 100.0
            });
            if let Some((k, v)) = extra_kv {
                s[k] = json!(v);
            }
            println!("{s}");
        } else {
            println!("{msg}");
        }
        Ok(())
    };
    if affected_active {
        if cfg.affected_from_git && cfg.affected.is_empty() {
            let gd = affected::collect_git_affected_files(root, None);
            if gd.git_available && !gd.force_full_suite && gd.changed_files.is_empty() {
                return emit_zero_tests(
                    "ryjin: 0 tests affected (no changed Python or config files)",
                    Some(("affected_files", 0)),
                );
            }
            changed_files = gd.changed_files;
            force_full_suite = gd.force_full_suite;
        } else if cfg.affected.len() == 1
            && affected::is_git_revision(root, &cfg.affected[0].to_string_lossy())
        {
            let rev = cfg.affected[0].to_string_lossy();
            let gd = affected::collect_git_affected_files(root, Some(&rev));
            if gd.git_available && !gd.force_full_suite && gd.changed_files.is_empty() {
                return emit_zero_tests(
                    &format!("ryjin: 0 tests affected relative to {rev}"),
                    Some(("affected_files", 0)),
                );
            }
            changed_files = gd.changed_files;
            force_full_suite = gd.force_full_suite;
        } else {
            changed_files = cfg.affected.clone();
            force_full_suite = affected::requires_full_suite_fallback(root, &changed_files);
        }
    }

    let mut workspace_mode = false;
    let mut ws_pending_green: Vec<(PathBuf, Vec<(String, String)>)> = Vec::new();
    let mut graph_ms = 0.0;
    let mut pending_green_hashes: Vec<(String, String)> = Vec::new();
    let can_record_green = user_paths_was_empty
        && cfg.keyword.is_none()
        && cfg.markexpr.is_none()
        && cfg.ignores.is_empty()
        && cfg.shard.is_none()
        && !cfg.snapshot_update
        && !cfg.expect_red
        && eff_maxfail.is_none();

    let (resp, plan_hit) = if let Some(ws_out) = uv_workspace::try_execute_workspace(
        root,
        cfg,
        effective_backend,
        effective_inline_snapshot.as_deref(),
        eff_maxfail,
        eff_lf,
        eff_ff,
        &eff_lfnf,
        eff_junitxml.is_some() || eff_ctrf.is_some(),
        &changed_files,
        affected_active,
        force_full_suite,
        t_wall,
    )? {
        workspace_mode = true;
        match ws_out {
            uv_workspace::WorkspaceOutcome::EarlyExit {
                early_cutoff,
                checked_files,
                affected_files,
                wall_ms,
                message,
            } => {
                emit_reports(&[], wall_ms)?;
                if cfg.expect_red {
                    red_green::exit_no_tests_expect_red(
                        cfg.llm,
                        wall_ms,
                        Some(("affected_files", affected_files as u64)),
                    );
                }
                if cfg.llm {
                    let mut s = json!({
                        "t": "summary",
                        "passed": 0,
                        "failed": 0,
                        "skipped": 0,
                        "wall_ms": (wall_ms * 100.0).round() / 100.0
                    });
                    if early_cutoff {
                        s["early_cutoff"] = json!(true);
                        s["checked_files"] = json!(checked_files);
                    } else {
                        s["affected_files"] = json!(affected_files);
                    }
                    println!("{s}");
                } else {
                    println!("{message}");
                }
                return Ok(());
            }
            uv_workspace::WorkspaceOutcome::Executed {
                resp,
                graph_ms: ws_graph_ms,
                pending_green,
            } => {
                graph_ms = ws_graph_ms;
                ws_pending_green = pending_green;
                let ph = resp["plan_cache_hit"].as_bool().unwrap_or(false);
                (resp, ph)
            }
        }
    } else {
        if !force_full_suite && !changed_files.is_empty() {
            let cutoff = if cfg.expect_red {
                EarlyCutoffOutcome::NeedsExecution {
                    semantically_changed: changed_files.clone(),
                    computed_hashes: Vec::new(),
                    elapsed_ms: 0.0,
                }
            } else {
                pure_opt::check_semantic_early_cutoff(root, &changed_files)
            };
            match cutoff {
                EarlyCutoffOutcome::CutoffHit {
                    elapsed_ms,
                    checked_files,
                } => {
                    let wall_ms = t_wall.elapsed().as_secs_f64() * 1000.0;
                    emit_reports(&[], wall_ms)?;
                    if cfg.llm {
                        println!(
                            "{}",
                            json!({
                                "t": "summary",
                                "early_cutoff": true,
                                "checked_files": checked_files,
                                "passed": 0,
                                "failed": 0,
                                "skipped": 0,
                                "sem_hash_ms": (elapsed_ms * 100.0).round() / 100.0,
                                "wall_ms": (wall_ms * 100.0).round() / 100.0
                            })
                        );
                    } else {
                        println!(
                            "ryjin: Semantic-AST Early Cutoff (0 runtime changes across {checked_files} edited file(s); verified in {wall_ms:.2} ms)"
                        );
                    }
                    return Ok(());
                }
                EarlyCutoffOutcome::NeedsExecution {
                    semantically_changed,
                    computed_hashes,
                    ..
                } => {
                    pending_green_hashes = computed_hashes;
                    let aff = affected::compute_affected_tests(root, &semantically_changed)?;
                    graph_ms = aff.elapsed_ms;
                    if aff.affected_test_files.is_empty() {
                        if can_record_green && !aff.fallback_full_suite {
                            pure_opt::record_green_hashes(root, &pending_green_hashes);
                        }
                        return emit_zero_tests(
                            &format!(
                                "ryjin: 0 tests affected by {:?} (analyzed in {:.2} ms)",
                                semantically_changed,
                                t_wall.elapsed().as_secs_f64() * 1000.0
                            ),
                            Some(("affected_files", 0)),
                        );
                    }
                    targets = aff.affected_test_files;
                }
            }
        }

        let mut lf_active = false;
        let mut lf_nodeids: Vec<String> = Vec::new();
        if eff_lf {
            match lastfailed::plan_last_failed(root, &targets, &prev_lastfailed, &eff_lfnf) {
                lastfailed::LastFailedPlan::DeselectAll => {
                    return emit_zero_tests(
                        "ryjin: 0 tests ran (no previously failed tests; --lfnf=none)",
                        None,
                    );
                }
                lastfailed::LastFailedPlan::Selected {
                    target_files,
                    nodeids,
                } => {
                    targets = target_files;
                    lf_nodeids = nodeids;
                    lf_active = true;
                }
                lastfailed::LastFailedPlan::RunAll => {}
            }
        } else if eff_ff {
            lf_nodeids = prev_lastfailed.iter().cloned().collect();
        }

        let audit = pure_opt::audit_and_prune_test_files_with_ignores(
            root,
            &targets,
            &cfg.ignores,
            cfg.keyword.as_deref(),
            cfg.markexpr.as_deref(),
        );
        if audit.total_test_files > 0 && audit.surviving_test_files.is_empty() {
            return emit_zero_tests(
                &format!(
                    "ryjin: 0 tests matched filter (pruned all {} files in {:.2} ms)",
                    audit.total_test_files,
                    t_wall.elapsed().as_secs_f64() * 1000.0
                ),
                Some(("kleene_pruned_files", audit.pruned_by_kleene as u64)),
            );
        }
        let effective_targets =
            if audit.pruned_by_kleene > 0 && !audit.surviving_test_files.is_empty() {
                audit.surviving_test_files
            } else {
                targets
            };

        let dispatched_backend = if effective_backend == "auto" && audit.requires_process_isolation
        {
            "fork-heki"
        } else {
            effective_backend
        };

        let seed_val = cfg.randomly_seed.as_ref().map(|s| match s {
            RandomlySeed::Seed(v) => json!(v),
            RandomlySeed::Last => json!("last"),
            RandomlySeed::Default => json!("default"),
        });
        let shard_val = cfg.shard.map(|(m, n)| json!([m, n]));
        let track_dyn_reach = cfg.cov || !changed_files.is_empty();
        let progress_enabled = cfg.progress.is_enabled(cfg.llm);

        let mut req_payload = json!({
            "cmd": "run",
            "targets": effective_targets,
            "keyword": cfg.keyword,
            "markexpr": cfg.markexpr,
            "workers": cfg.workers,
            "backend": dispatched_backend,
            "cov": cfg.cov,
            "cov_sources": cfg.cov_sources,
            "stream_progress": progress_enabled,
            "track_dyn_reach": track_dyn_reach,
            "ignores": cfg.ignores,
            "override_ini": cfg.override_ini,
            "warnings": cfg.warnings,
            "zero_assert_files": audit.zero_assert_files,
            "stateful_order_locked_files": audit.stateful_order_locked_files,
            "inline_snapshot_mode": effective_inline_snapshot,
            "has_empty_snapshot_call": audit.has_empty_snapshot_call,
            "uses_inline_snapshot": audit.uses_inline_snapshot,
            "has_async_tests": audit.has_async_tests,
            "snapshot_update": cfg.snapshot_update,
            "snapshot_warn_unused": cfg.snapshot_warn_unused,
            "snapshot_details": cfg.snapshot_details,
            "emit_test_cases": eff_junitxml.is_some() || eff_ctrf.is_some(),
            "reruns": cfg.reruns,
            "reruns_delay": cfg.reruns_delay,
            "only_rerun": cfg.only_rerun,
            "timeout_sec": cfg.timeout_sec,
            "shard": shard_val,
            "randomly_seed": seed_val,
            "llm": cfg.llm,
            "llm_full_tb": cfg.llm_full_tb,
            "locals": cfg.locals,
            "probes": cfg.probes,
            "probe_vars": cfg.probe_vars,
            "max_hits": cfg.max_hits,
            "benchmark_disable": cfg.benchmark_disable,
            "benchmark_skip": cfg.benchmark_skip,
            "benchmark_only": cfg.benchmark_only,
            "capture_durations": cfg.durations.is_some(),
            "durations_n": cfg.durations,
            "durations_min": cfg.durations_min,
        });
        req_payload["maxfail"] = json!(eff_maxfail);
        req_payload["expect_red"] = json!(cfg.expect_red);
        req_payload["lf_active"] = json!(lf_active);
        req_payload["ff_active"] = json!(eff_ff && !lf_active);
        req_payload["lf_nodeids"] = json!(lf_nodeids);
        req_payload["prev_lastfailed"] = json!(prev_lastfailed.iter().cloned().collect::<Vec<_>>());

        let starting_daemon =
            !cfg.cold && !daemon::endpoint_for(root, cfg.python.as_deref()).exists();
        let _prefetch = (cfg.cold || starting_daemon).then(|| {
            prefetch::spawn_cold_page_cache_prefetch(
                root,
                cfg.python.as_deref(),
                &effective_targets,
            )
        });
        let mut progress = ryjin::progress::ProgressRenderer::new(cfg.progress, cfg.llm, cfg.quiet);
        progress.begin_startup(starting_daemon);
        let resp_res = if cfg.cold {
            daemon::run_cold_once_streaming(
                root,
                cfg.python.as_deref(),
                &req_payload,
                cfg.timeout_sec,
                &mut |ev| progress.handle_event(ev),
            )
        } else {
            daemon::ensure_daemon(root, cfg.python.as_deref()).and_then(|(ep, _started, _)| {
                daemon::send_rpc_endpoint_streaming(&ep, &req_payload, cfg.timeout_sec, &mut |ev| {
                    progress.handle_event(ev)
                })
            })
        };
        progress.finish();
        drop(_prefetch);
        let r = resp_res?;
        if !r["ok"].as_bool().unwrap_or(false) {
            bail!("Worker error: {r}");
        }
        if !r["timed_out"].as_bool().unwrap_or(false) {
            lastfailed::save_lastfailed_from_response(
                root,
                &lf_opts.cache_dir,
                &prev_lastfailed,
                &r,
            )?;
        }
        let ph = r["plan_cache_hit"].as_bool().unwrap_or(false);
        (r, ph)
    };

    let wall_ms = t_wall.elapsed().as_secs_f64() * 1000.0;
    let maxfail_reached = resp["maxfail_reached"].as_bool().unwrap_or(false);

    let passed = resp["passed"].as_u64().unwrap_or(0);
    let failed = resp["failed"].as_u64().unwrap_or(0);
    let skipped = resp["skipped"].as_u64().unwrap_or(0);
    let reruns_total = resp["reruns"].as_u64().unwrap_or(0);
    let flaky_total = resp["flaky"].as_u64().unwrap_or(0);
    let workers_used = resp["workers_used"].as_u64().unwrap_or(1);
    let backend_used = resp["backend_used"].as_str().unwrap_or("fork");

    let parsed_cases: Vec<reports::TestCaseRecord> = resp
        .get("test_cases")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    let has_non_empty_failures = resp["failures"]
        .as_array()
        .is_some_and(|arr| !arr.is_empty());
    let report_cases = if parsed_cases.is_empty()
        && (has_non_empty_failures
            || resp["timed_out"].as_bool().unwrap_or(false)
            || resp["collection_error"].as_bool().unwrap_or(false))
    {
        reports::synthesize_fallback_cases(&resp)
    } else if has_non_empty_failures {
        let mut combined = parsed_cases;
        let mut remaining_represented: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        for case in &combined {
            if matches!(case.status.as_str(), "failed" | "error") {
                *remaining_represented
                    .entry(case.node_id.clone())
                    .or_insert(0) += 1;
            }
        }
        for fallback in reports::synthesize_fallback_cases(&resp) {
            if let Some(count) = remaining_represented.get_mut(&fallback.node_id)
                && *count > 0
            {
                *count -= 1;
                continue;
            }
            combined.push(fallback);
        }
        combined
    } else {
        parsed_cases
    };
    emit_reports(&report_cases, wall_ms)?;

    if !workspace_mode && cfg.shard.is_none() {
        persist_unit_durations(root, &resp);
    }
    let dyn_reach = extract_dyn_reach(&resp);
    if !workspace_mode {
        coverage::merge_and_save_dyn_reach(root, &dyn_reach);
    }

    if failed == 0 && !maxfail_reached {
        if workspace_mode {
            for (m_root, hashes) in &ws_pending_green {
                pure_opt::record_green_hashes(m_root, hashes);
            }
        } else if can_record_green && !pending_green_hashes.is_empty() {
            pure_opt::record_green_hashes(root, &pending_green_hashes);
        }
    }

    let mut snap_outcome = snapshot::SnapshotPatchOutcome::default();
    if cfg.snapshot_update {
        let observations: Vec<snapshot::SnapshotObservation> = resp
            .get("snapshot_updates")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        snap_outcome = snapshot::apply_snapshot_updates(root, &observations)?;
    }

    // Rust rayon coverage reporter + `--cov-fail-under` / `--diff-cov` gates
    let mut cov_pct_opt: Option<f64> = None;
    let mut cov_term = String::new();
    let mut cov_fail_under_failed = false;
    let mut diff_cov_summary: Option<diff_cov::DiffCoverageSummary> = None;
    let mut diff_cov_fail_under_failed = false;
    if cfg.cov {
        let raw_cov = extract_cov_file_lines(&resp);
        let summary = coverage::build_coverage_summary(root, &raw_cov, &cfg.cov_sources);
        cov_pct_opt = Some(summary.percent);
        cov_term = coverage::emit_coverage_reports(root, &summary, &cfg.cov_reports, cfg.llm)?;
        if let Some(threshold) = cfg.cov_fail_under
            && summary.percent + f64::EPSILON < threshold
        {
            cov_fail_under_failed = true;
        }
        if let Some(ref base_opt) = cfg.diff_cov {
            let (label, changed_lines) =
                diff_cov::collect_changed_lines(root, base_opt.as_deref())?;
            let dc = diff_cov::build_diff_coverage_summary(&summary, &label, &changed_lines);
            if let Some(th) = cfg.diff_cov_fail_under
                && dc.percent + f64::EPSILON < th
            {
                diff_cov_fail_under_failed = true;
            }
            diff_cov_summary = Some(dc);
        }
    }
    let durations_report = cfg
        .durations
        .map(|limit| durations::build_durations_report(&resp, limit, cfg.durations_min));

    let failures_slice = resp["failures"].as_array().map_or(&[][..], Vec::as_slice);
    let red_outcome = cfg.expect_red.then(|| {
        red_green::evaluate_red_status(
            passed,
            failed,
            failures_slice,
            resp["timed_out"].as_bool().unwrap_or(false),
            snap_outcome.conflicts.len(),
        )
    });
    let probes = resp["probes"].as_array();
    if cfg.llm {
        if let Some(parr) = probes {
            for p in parr {
                println!("{p}");
            }
        }
        if let Some(arr) = resp["failures"].as_array() {
            for fail in arr {
                println!("{}", red_green::build_llm_fail_event(fail));
            }
        }
        for conflict in &snap_outcome.conflicts {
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
            "backend": backend_used,
            "passed": passed,
            "failed": failed + snap_outcome.conflicts.len() as u64,
            "skipped": skipped,
            "cov_lines_hit": resp["cov_lines_hit"],
            "wall_ms": (wall_ms * 100.0).round() / 100.0,
        });
        if cfg.snapshot_update {
            summary["snapshots_updated"] = json!(snap_outcome.snapshots_updated);
        }
        if let Some(pct) = cov_pct_opt {
            summary["cov_pct"] = json!((pct * 100.0).round() / 100.0);
        }
        if cov_fail_under_failed {
            summary["cov_fail_under_failed"] = json!(true);
        }
        if resp["timed_out"].as_bool().unwrap_or(false) {
            summary["timed_out"] = json!(true);
        }
        if maxfail_reached {
            summary["maxfail_reached"] = json!(true);
        }
        if reruns_total > 0 {
            summary["reruns"] = json!(reruns_total);
            if flaky_total > 0 {
                summary["flaky"] = json!(flaky_total);
            }
        }
        if let Some(ref red) = red_outcome {
            summary["red_status"] = json!(red.status);
            if let Some(hint) = red.hint {
                summary["red_hint"] = json!(hint);
            }
        }
        if let Some(ref dc) = diff_cov_summary {
            diff_cov::attach_llm_fields(&mut summary, dc, diff_cov_fail_under_failed);
        }
        if let Some(ref dr) = durations_report {
            durations::attach_llm_durations(&mut summary, dr);
        }
        if workspace_mode && let Some(ws_mems) = resp.get("workspace_members") {
            summary["workspace_members"] = ws_mems.clone();
        }
        println!("{summary}");
    } else {
        if let Some(parr) = probes {
            for p in parr {
                println!("PROBE {p}");
            }
        }
        if let Some(arr) = resp["failures"].as_array() {
            for fail in arr {
                println!(
                    "FAIL {}\n{}",
                    fail["node_id"].as_str().unwrap_or(""),
                    fail["longrepr"].as_str().unwrap_or("")
                );
                if cfg.locals
                    && let Some(loc) = fail.get("locals")
                    && !loc.is_null()
                {
                    println!("  locals: {loc}");
                }
            }
        }
        for conflict in &snap_outcome.conflicts {
            println!("FAIL <snapshot-conflict>\n{conflict}");
        }
        if !cov_term.is_empty() {
            print!("{cov_term}");
        }
        if let Some(ref dc) = diff_cov_summary {
            print!("{}", diff_cov::format_diff_cov_term(dc));
        }
        if let Some(limit) = cfg.durations
            && let Some(ref dr) = durations_report
        {
            print!(
                "{}",
                durations::format_durations_term(dr, limit, cfg.durations_min)
            );
        }
        let cov_note = if let Some(pct) = cov_pct_opt {
            format!(
                " | cov: {pct:.1}% ({} lines, {} files)",
                resp["cov_lines_hit"].as_u64().unwrap_or(0),
                resp["cov_files_hit"].as_u64().unwrap_or(0)
            )
        } else {
            String::new()
        };
        let opt_note = format!(
            " [mode={}, backend={}, workers={}{}]",
            if cfg.cold {
                "cold"
            } else if plan_hit {
                "warm-plan"
            } else {
                "warm"
            },
            backend_used,
            workers_used,
            if graph_ms > 0.0 {
                format!(", graph={graph_ms:.1}ms")
            } else {
                String::new()
            }
        );
        let reruns_note = if reruns_total > 0 {
            format!(", {reruns_total} rerun(s)")
        } else {
            String::new()
        };
        let maxfail_note = if maxfail_reached {
            " (stopped after maxfail)"
        } else {
            ""
        };
        println!(
            "ryjin: {passed} passed, {failed} failed, {skipped} skipped{reruns_note} in {wall_ms:.1} ms{maxfail_note}{opt_note}{cov_note}"
        );
        if let Some(ref red) = red_outcome {
            if let Some(hint) = red.hint {
                println!("ryjin --expect-red: {} ({hint})", red.status);
            } else {
                println!("ryjin --expect-red: {}", red.status);
            }
        }
        if cfg.snapshot_update {
            println!(
                "ryjin: updated {} snapshot(s) across {} file(s)",
                snap_outcome.snapshots_updated,
                snap_outcome.files_updated.len()
            );
        }
        if cov_fail_under_failed && let Some(th) = cfg.cov_fail_under {
            eprintln!(
                "FAIL Required test coverage of {th:.1}% not reached. Total coverage: {:.1}%",
                cov_pct_opt.unwrap_or(0.0)
            );
        }
        if diff_cov_fail_under_failed && let Some(th) = cfg.diff_cov_fail_under {
            eprintln!(
                "FAIL Required diff coverage of {th:.1}% not reached. Diff coverage: {:.1}%",
                diff_cov_summary.as_ref().map(|d| d.percent).unwrap_or(0.0)
            );
        }
    }

    if let Some(red) = red_outcome {
        if red.exit_code != 0 {
            std::process::exit(red.exit_code);
        }
    } else if failed > 0 || !snap_outcome.conflicts.is_empty() {
        std::process::exit(1);
    }
    if cov_fail_under_failed || diff_cov_fail_under_failed {
        std::process::exit(2);
    }
    Ok(())
}

fn main() -> Result<()> {
    let raw_argv: Vec<String> = std::env::args().collect();
    let normalized = cli::normalize_argv(raw_argv);
    let cli = Cli::parse_from(normalized);
    let default_root = match cli.root {
        Some(r) => r.canonicalize()?,
        None => std::env::current_dir()?.canonicalize()?,
    };

    match cli.command {
        Commands::Collect {
            paths,
            keyword,
            json,
            list,
        } => {
            let summary = collector::collect_suite(&default_root, &paths, keyword.as_deref())?;
            if json {
                let mut out = serde_json::to_value(&summary)?;
                if !list && let Some(obj) = out.as_object_mut() {
                    obj.remove("files");
                }
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                if list {
                    for f in &summary.files {
                        for t in &f.tests {
                            println!(
                                "{} (cases={}, {:?}, {:?})",
                                t.node_id, t.static_cases, t.tier, t.isolation
                            );
                        }
                    }
                }
                println!(
                    "ryjin collect: {} test defs ({} static cases) + {} fixtures across {} test files ({} static, {} dynamic; {} thread-safe, {} fork-isolated) & {} conftests in {:.2} ms",
                    summary.test_definitions,
                    summary.expanded_static_cases,
                    summary.fixtures_discovered,
                    summary.test_files,
                    summary.static_files,
                    summary.dynamic_files,
                    summary.thread_safe_files,
                    summary.fork_isolated_files,
                    summary.conftest_files,
                    summary.elapsed_ms,
                );
            }
        }
        Commands::Affected { changed, json } => {
            let res = affected::compute_affected_tests(&default_root, &changed)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else {
                println!(
                    "ryjin affected: {} affected test files (from {} indexed modules, {} transitive modules, {} dynamic edges) in {:.2} ms",
                    res.affected_test_files.len(),
                    res.indexed_python_files,
                    res.transitive_affected_modules,
                    res.dynamic_edges_used,
                    res.elapsed_ms,
                );
                for tf in &res.affected_test_files {
                    println!("  {tf}");
                }
            }
        }
        Commands::Daemon { action, python } => match action.as_str() {
            "start" => {
                let t0 = Instant::now();
                let (ep, started, status) =
                    daemon::ensure_daemon(&default_root, python.as_deref())?;
                println!(
                    "Daemon {} at {} ({:.1} ms): {}",
                    if started { "started" } else { "already warm" },
                    ep.display_path().display(),
                    t0.elapsed().as_secs_f64() * 1000.0,
                    status.unwrap_or(json!({}))
                );
            }
            "stop" => {
                let stopped = daemon::stop_daemon(&default_root, python.as_deref())?;
                let ws_stopped =
                    uv_workspace::stop_workspace_daemons(&default_root, python.as_deref());
                println!("Daemon stopped: {}", stopped || ws_stopped > 0);
            }
            "status" => {
                let ep = daemon::endpoint_for(&default_root, python.as_deref());
                if ep.exists()
                    && let Ok(st) = daemon::send_rpc_endpoint(&ep, &json!({"cmd": "status"}), None)
                {
                    println!("{}", serde_json::to_string_pretty(&st)?);
                } else {
                    println!("Daemon is not running for {}", default_root.display());
                }
            }
            _ => unreachable!(),
        },
        Commands::Doctor { json } => {
            let rep = doctor::run_doctor(&default_root)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&rep)?);
            } else {
                doctor::print_doctor_report(&rep);
            }
        }
        Commands::Plan { json, args } => {
            let json_flag = json || args.iter().any(|a| a == "--json");
            let filtered_args: Vec<String> = args.into_iter().filter(|a| a != "--json").collect();
            let cfg = match cli::parse_run_args(&filtered_args)? {
                RunMode::Native(c) => *c,
                RunMode::Help => {
                    cli::print_run_help();
                    return Ok(());
                }
                RunMode::Passthrough { .. } => RunConfig::default(),
            };
            let root = match &cfg.root_override {
                Some(r) => r.canonicalize()?,
                None => default_root,
            };
            let rep = doctor::build_plan_report(&root, &cfg)?;
            if json_flag {
                println!("{}", serde_json::to_string_pretty(&rep)?);
            } else {
                doctor::print_plan_report(&rep);
            }
        }
        Commands::Watch {
            paths,
            keyword,
            markexpr,
            workers,
            cov,
            llm,
            locals,
            python,
            dap,
            break_on_fail,
            debounce_ms,
            max_cycles,
        } => {
            let opts = watch::WatchOptions {
                paths,
                keyword,
                markexpr,
                workers,
                cov,
                llm,
                locals,
                python,
                dap_addr: dap,
                break_on_fail,
                debounce_ms,
                max_cycles,
            };
            watch::run_watch(&default_root, &opts)?;
        }
        Commands::Dev {
            cmd,
            workers,
            llm,
            python,
            debounce_ms,
            max_cycles,
        } => {
            dev::run_dev(
                &default_root,
                &cmd,
                python.as_deref(),
                workers,
                llm,
                debounce_ms,
                max_cycles,
            )?;
        }
        Commands::Attach {
            pid,
            probes,
            vars,
            max_hits,
            timeout,
            python,
        } => {
            let code = dev::run_attach(
                pid,
                &probes,
                &vars,
                max_hits,
                timeout,
                python.as_deref(),
                &default_root,
            )?;
            if code != 0 {
                std::process::exit(code);
            }
        }
        Commands::Run { args } => match cli::parse_run_args(&args)? {
            RunMode::Help => {
                cli::print_run_help();
            }
            RunMode::Passthrough {
                root_override,
                python,
                pytest_args,
                jb_runner_script,
            } => {
                let root = match root_override {
                    Some(r) => r.canonicalize()?,
                    None => default_root,
                };
                let status = daemon::run_passthrough_pytest(
                    &root,
                    python.as_deref(),
                    &pytest_args,
                    jb_runner_script.as_deref(),
                )?;
                if !status.success() {
                    std::process::exit(status.code().unwrap_or(1));
                }
            }
            RunMode::Native(cfg) => {
                let root = match &cfg.root_override {
                    Some(r) => r.canonicalize()?,
                    None => default_root,
                };
                execute_run(&root, &cfg, &args)?;
            }
        },
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_resolution_prioritizes_subinterp_flag_and_explicit_modes() {
        assert_eq!(resolve_effective_backend("auto", false), "auto");
        assert_eq!(resolve_effective_backend("auto", true), "subinterp");
        assert_eq!(resolve_effective_backend("subinterp", false), "subinterp");
        assert_eq!(resolve_effective_backend("fork", false), "fork");
        assert_eq!(resolve_effective_backend("spawn", false), "spawn");
        assert_eq!(resolve_effective_backend("fork", true), "subinterp");
    }
}
