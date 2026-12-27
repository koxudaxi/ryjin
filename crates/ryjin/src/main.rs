use anyhow::Result;
use clap::{Parser, Subcommand};
use ryjin::cli::{self, RunConfig, RunMode};
use ryjin::pure_opt::EarlyCutoffOutcome;
use ryjin::{
    affected, cli_flags, collector, cov_config, cov_datafile, cov_passthrough, coverage, daemon,
    dev, diff_cov, doctor, durations, init_cmd, lastfailed, pure_opt, pytest_config, red_green,
    replay_cache, reports, runner, snapshot, uv_workspace, watch,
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
        #[arg(value_parser = ["start", "stop", "status", "list"])]
        action: String,
        #[arg(long)]
        python: Option<PathBuf>,
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// Run static AST diagnostics for global mutations, C-extensions, and zero-assert tests
    Doctor {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        compat: bool,
    },
    /// Generate agent instructions and starter configuration for ryjin
    Init {
        #[arg(long)]
        agents: bool,
        #[arg(long)]
        claude: bool,
        #[arg(long)]
        codex: bool,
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
    #[command(disable_help_flag = true)]
    Run {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
}

fn execute_run(root: &Path, cfg: &RunConfig, raw_args: &[String]) -> Result<()> {
    let t_wall = Instant::now();
    let start_epoch_ms = reports::current_epoch_ms();
    let timestamp_iso = reports::format_iso8601_utc(start_epoch_ms);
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
    let resolved_py =
        daemon::daemon_mgmt::ensure_pytest_importable(root, cfg_eff.python.as_deref())?;
    let settings = pytest_config::resolve_active_settings(
        root,
        cfg_eff.config_file.as_deref(),
        &cfg_eff.override_ini,
        cfg_eff.python.as_deref(),
        raw_args,
    );
    if let Some(ref err) = settings.invalid_explicit_config {
        return Err(cli::cli_addopts::pytest_usage_err(err));
    }
    let effective_inline_snapshot = cfg_eff
        .inline_snapshot
        .clone()
        .or_else(|| snapshot::extract_inline_snapshot_from_tokens(&settings.addopts_tokens));
    if effective_inline_snapshot
        .as_deref()
        .is_some_and(|mode| mode.split(',').any(|m| m.trim() == "review"))
    {
        if cfg_eff.expect_red {
            return Err(cli::cli_addopts::usage_err(
                "--expect-red cannot be combined with configured --inline-snapshot=review passthrough",
            ));
        }
        if cfg_eff.shard.is_some() {
            return Err(cli::cli_addopts::usage_err(
                "--shard/--splits/--group cannot be combined with configured --inline-snapshot=review passthrough",
            ));
        }
        let (_root_override, python, jb_runner_script, pytest_args) =
            cli::strip_ryjin_flags_for_passthrough(raw_args);
        let py = cfg_eff.python.as_deref().or(python.as_deref());
        let code = daemon::daemon_mgmt::run_passthrough_strict(
            &daemon::daemon_mgmt::PassthroughExecOptions {
                root,
                python: py,
                pytest_args: &pytest_args,
                jb_runner_script: jb_runner_script.as_deref(),
                reason: "configured --inline-snapshot=review",
                llm: cfg_eff.llm,
                llm_full_tb: cfg_eff.llm_full_tb,
                timeout_sec: cfg_eff.timeout_sec,
                require_tests: cfg_eff.require_tests,
            },
        )?;
        if code != 0 {
            std::process::exit(code);
        }
        return Ok(());
    }

    let mut cov_resolved = coverage::ResolvedCovConfig::default();
    if cfg_eff.cov {
        cov_resolved = cov_config::resolve_cov_config_with_python(
            root,
            cfg_eff.cov_config.as_deref(),
            &cfg_eff.cov_sources,
            cfg_eff.cov_fail_under,
            Some(&resolved_py),
        )?;
        if cov_resolved.branch_enabled {
            if cov_resolved.explicit_branch_config
                && !cfg_eff.cov_branch
                && !cov_resolved.covdefaults_enabled
                && cov_config::python_has_pytest_cov(root, cfg_eff.python.as_deref())
            {
                return cov_passthrough::run_branch_coverage_passthrough(
                    root,
                    &cfg_eff,
                    raw_args,
                    &cov_resolved,
                    t_wall,
                );
            }
            cfg_eff.cov_branch = true;
        }
        for plugin in &cov_resolved.unknown_plugins {
            eprintln!(
                "ryjin: warning: unsupported coverage.py plugin '{plugin}' ignored in native mode"
            );
        }
    }
    let eff_cov_sources_cfg = cov_resolved.sources.clone();
    let eff_cov_fail_under = cov_resolved.fail_under;
    if let Some(ref raw_bt) = cfg_eff.basetemp {
        cfg_eff.basetemp = Some(cli_flags::validate_and_prepare_basetemp(root, raw_bt)?);
    }
    let cfg = &cfg_eff;

    let report_opts = settings.report_options.clone();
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

    let lf_opts = settings.lastfailed_cfg.clone();
    let lf_root = settings.effective_rootdir.as_path();
    let allow_pytest_cache = !lastfailed::is_cacheprovider_disabled(&lf_opts, &cfg.plugins);
    let active_py_files = settings.python_files.clone();
    let eff_maxfail = cfg.maxfail.or(lf_opts.maxfail);
    let eff_lf = cfg.last_failed || lf_opts.last_failed;
    let eff_ff = cfg.failed_first || lf_opts.failed_first;
    let eff_lfnf = cfg
        .last_failed_no_failures
        .clone()
        .unwrap_or(lf_opts.last_failed_no_failures);
    if cfg.cache_clear || lf_opts.cache_clear {
        lastfailed::clear_caches_with_opts(lf_root, &lf_opts.cache_dir, allow_pytest_cache);
    }
    let prev_lastfailed =
        lastfailed::load_lastfailed_with_opts(lf_root, &lf_opts.cache_dir, allow_pytest_cache);

    let effective_backend = runner::resolve_effective_backend(&cfg.backend, cfg.subinterp);
    let user_paths_was_empty = cfg.paths.is_empty();
    let mut targets = cfg.paths.clone();
    let mut changed_files: Vec<PathBuf> = Vec::new();
    let mut force_full_suite = false;
    let affected_active = cfg.affected_from_git || !cfg.affected.is_empty();
    let emit_zero_tests = |status: &str,
                           msg: &str,
                           extra_kv: Option<(&str, serde_json::Value)>,
                           force_no_tests_exit: bool|
     -> Result<()> {
        let wall_ms = t_wall.elapsed().as_secs_f64() * 1000.0;
        emit_reports(&[], wall_ms)?;
        if cfg.expect_red {
            let red = red_green::no_tests_red_outcome();
            if cfg.llm {
                let mut s = daemon::daemon_mgmt::build_native_zero_llm_summary(
                    red.status,
                    effective_backend,
                    &resolved_py,
                    wall_ms,
                    extra_kv,
                );
                s["red_status"] = json!(red.status);
                s["red_hint"] = json!(red.hint);
                println!("{s}");
            } else {
                eprintln!(
                    "ryjin --expect-red: {} ({})",
                    red.status,
                    red.hint.unwrap_or("")
                );
            }
            std::process::exit(red.exit_code);
        }
        if cfg.llm {
            let s = daemon::daemon_mgmt::build_native_zero_llm_summary(
                status,
                effective_backend,
                &resolved_py,
                wall_ms,
                extra_kv,
            );
            println!("{s}");
        } else {
            println!("{msg}");
        }
        if force_no_tests_exit || cfg.require_tests {
            std::process::exit(5);
        }
        Ok(())
    };
    if affected_active {
        if cfg.affected_from_git && cfg.affected.is_empty() {
            let gd = affected::collect_git_affected_files_with_cfg(
                root,
                None,
                cfg.config_file.as_deref(),
            );
            if gd.git_available && !gd.force_full_suite && gd.changed_files.is_empty() {
                return emit_zero_tests(
                    "no_affected_tests",
                    "ryjin: 0 tests affected (no changed Python or config files)",
                    Some(("affected_files", json!(0))),
                    false,
                );
            }
            changed_files = gd.changed_files;
            force_full_suite = gd.force_full_suite;
        } else if cfg.affected.len() == 1
            && affected::is_git_revision(root, &cfg.affected[0].to_string_lossy())
        {
            let rev = cfg.affected[0].to_string_lossy();
            let gd = affected::collect_git_affected_files_with_cfg(
                root,
                Some(&rev),
                cfg.config_file.as_deref(),
            );
            if gd.git_available && !gd.force_full_suite && gd.changed_files.is_empty() {
                return emit_zero_tests(
                    "no_affected_tests",
                    &format!("ryjin: 0 tests affected relative to {rev}"),
                    Some(("affected_files", json!(0))),
                    false,
                );
            }
            changed_files = gd.changed_files;
            force_full_suite = gd.force_full_suite;
        } else {
            changed_files = cfg.affected.clone();
            force_full_suite = affected::requires_full_suite_fallback_with_cfg(
                root,
                &changed_files,
                cfg.config_file.as_deref(),
            );
        }
        affected::unlink_stale_pycs_for_paths(root, &changed_files);
    }

    let mut workspace_mode = false;
    let mut ws_pending_green: Vec<uv_workspace::PendingGreenEntry> = Vec::new();
    let mut graph_ms = 0.0;
    let mut pending_green_hashes: Vec<(String, String)> = Vec::new();
    let can_record_green = user_paths_was_empty
        && cfg.keyword.is_none()
        && cfg.markexpr.is_none()
        && cfg.ignores.is_empty()
        && cfg.ignore_globs.is_empty()
        && cfg.deselect.is_empty()
        && cfg.shard.is_none()
        && !cfg.snapshot_update
        && !cfg.expect_red
        && eff_maxfail.is_none()
        && !eff_lf;

    let (resp, plan_hit) = if let Some(ws_out) =
        uv_workspace::try_execute_workspace(&uv_workspace::WorkspaceExecParams {
            root,
            cfg,
            raw_args,
            effective_backend,
            effective_inline_snapshot: effective_inline_snapshot.as_deref(),
            eff_maxfail,
            eff_lf,
            eff_ff,
            eff_lfnf: &eff_lfnf,
            emit_test_cases: eff_junitxml.is_some() || eff_ctrf.is_some(),
            changed_files: &changed_files,
            affected_active,
            force_full_suite,
            allow_green_hash_record: can_record_green,
            t_wall,
        })? {
        workspace_mode = true;
        match ws_out {
            uv_workspace::WorkspaceOutcome::EarlyExit {
                early_cutoff,
                checked_files,
                affected_files,
                wall_ms,
                message,
            } => {
                let st = if early_cutoff {
                    "semantic_early_cutoff"
                } else if affected_active {
                    "no_affected_tests"
                } else {
                    "no_matching_tests"
                };
                let extra = if early_cutoff {
                    Some(("checked_files", json!(checked_files)))
                } else {
                    Some(("affected_files", json!(affected_files)))
                };
                if cfg.llm && early_cutoff {
                    emit_reports(&[], wall_ms)?;
                    let mut s = daemon::daemon_mgmt::build_native_zero_llm_summary(
                        st,
                        effective_backend,
                        &resolved_py,
                        wall_ms,
                        extra,
                    );
                    s["early_cutoff"] = json!(true);
                    println!("{s}");
                    if cfg.require_tests {
                        std::process::exit(5);
                    }
                    return Ok(());
                }
                return emit_zero_tests(st, &message, extra, !affected_active && !early_cutoff);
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
                pure_opt::check_semantic_early_cutoff_scoped(
                    root,
                    &changed_files,
                    &settings.scope_key,
                    settings.doctest_active,
                )
            };
            match cutoff {
                EarlyCutoffOutcome::CutoffHit {
                    elapsed_ms,
                    checked_files,
                } => {
                    let wall_ms = t_wall.elapsed().as_secs_f64() * 1000.0;
                    emit_reports(&[], wall_ms)?;
                    if cfg.llm {
                        let mut s = daemon::daemon_mgmt::build_native_zero_llm_summary(
                            "semantic_early_cutoff",
                            effective_backend,
                            &resolved_py,
                            wall_ms,
                            Some(("checked_files", json!(checked_files))),
                        );
                        s["early_cutoff"] = json!(true);
                        s["sem_hash_ms"] = json!((elapsed_ms * 100.0).round() / 100.0);
                        println!("{s}");
                    } else {
                        println!(
                            "ryjin: Semantic-AST Early Cutoff (0 runtime changes across {checked_files} edited file(s); verified in {wall_ms:.2} ms)"
                        );
                    }
                    if cfg.require_tests {
                        std::process::exit(5);
                    }
                    return Ok(());
                }
                EarlyCutoffOutcome::NeedsExecution {
                    semantically_changed,
                    computed_hashes,
                    ..
                } => {
                    pending_green_hashes = computed_hashes;
                    let mut aff = affected::compute_affected_tests_scoped(
                        root,
                        &semantically_changed,
                        Some(&active_py_files),
                        settings.testpaths.as_deref(),
                        settings.doctest_modules,
                        Some(&settings.norecursedirs_patterns),
                    )?;
                    let mut eff_ig = cfg.ignores.clone();
                    eff_ig.extend(settings.configured_ignores.iter().cloned());
                    let mut eff_igg = cfg.ignore_globs.clone();
                    eff_igg.extend(settings.configured_ignore_globs.iter().cloned());
                    aff.affected_test_files.retain(|tf| {
                        !lastfailed::is_rel_ignored(root, root, tf, &eff_ig, &eff_igg)
                    });
                    graph_ms = aff.elapsed_ms;
                    if aff.affected_test_files.is_empty() {
                        if can_record_green && !aff.fallback_full_suite {
                            pure_opt::record_green_hashes_scoped(
                                root,
                                &settings.scope_key,
                                &pending_green_hashes,
                            );
                        }
                        return emit_zero_tests(
                            "no_affected_tests",
                            &format!(
                                "ryjin: 0 tests affected by {:?} (analyzed in {:.2} ms)",
                                semantically_changed,
                                t_wall.elapsed().as_secs_f64() * 1000.0
                            ),
                            Some(("affected_files", json!(0))),
                            false,
                        );
                    }
                    targets = aff.affected_test_files;
                }
            }
        }

        let emit_tc = eff_junitxml.is_some() || eff_ctrf.is_some();
        let replay_plan = (!affected_active
            && !eff_lf
            && !eff_ff
            && eff_maxfail.is_none()
            && effective_inline_snapshot.is_none())
        .then(|| {
            replay_cache::maybe_prepare_replay_plan(
                root,
                cfg,
                &settings,
                &resolved_py,
                &targets,
                &eff_cov_sources_cfg,
                &cov_resolved.paths,
                emit_tc,
                &active_py_files,
            )
        })
        .flatten();
        if let Some(ref rp) = replay_plan
            && rp.dirty_test_files.is_empty()
        {
            (replay_cache::synthesize_full_replay_response(rp), true)
        } else {
            let eff_targets_ref: &[String] = replay_plan
                .as_ref()
                .map_or(&targets[..], |rp| &rp.dirty_test_files[..]);
            let eff_explicit = replay_plan.is_some() || (!affected_active && !cfg.paths.is_empty());
            match runner::execute_single_suite(&runner::SuiteRunInput {
                root,
                lf_root,
                cfg,
                targets: eff_targets_ref,
                targets_are_explicit: eff_explicit,
                extra_ignores: &[],
                cov_sources: &eff_cov_sources_cfg,
                cov_paths: &cov_resolved.paths,
                effective_backend,
                effective_inline_snapshot: effective_inline_snapshot.as_deref(),
                eff_maxfail,
                eff_lf,
                eff_ff,
                eff_lfnf: &eff_lfnf,
                emit_test_cases: emit_tc,
                track_dyn_reach: !changed_files.is_empty(),
                replay_record: replay_plan.is_some(),
                cache_dir: &lf_opts.cache_dir,
                allow_pytest_cache,
                python_files: Some(&active_py_files),
                testpaths: settings.testpaths.as_deref(),
                norecursedirs_patterns: Some(&settings.norecursedirs_patterns),
                configured_ignores: &settings.configured_ignores,
                configured_ignore_globs: &settings.configured_ignore_globs,
                doctest_modules: settings.doctest_modules,
                allow_static_pruning: !settings.has_active_external_plugins,
                default_markexpr: settings.default_markexpr.as_deref(),
                force_rootdir: None,
                prev_lastfailed: &prev_lastfailed,
                error_context: "Worker error",
            })? {
                runner::SuiteRunOutcome::DeselectedByLastFailed => {
                    return emit_zero_tests(
                        "no_matching_tests",
                        "ryjin: 0 tests ran (no previously failed tests; --lfnf=none)",
                        None,
                        false,
                    );
                }
                runner::SuiteRunOutcome::PrunedAll {
                    total_test_files,
                    pruned_by_kleene,
                } => {
                    if let Some(rp) = replay_plan
                        && !rp.replayed_capsules.is_empty()
                    {
                        let mut resp = replay_cache::synthesize_full_replay_response(&rp);
                        replay_cache::merge_and_persist_replay_response(root, rp, &mut resp);
                        (resp, true)
                    } else {
                        return emit_zero_tests(
                            "no_matching_tests",
                            &format!(
                                "ryjin: 0 tests matched filter (pruned all {} files in {:.2} ms)",
                                total_test_files,
                                t_wall.elapsed().as_secs_f64() * 1000.0
                            ),
                            Some(("kleene_pruned_files", json!(pruned_by_kleene as u64))),
                            true,
                        );
                    }
                }
                runner::SuiteRunOutcome::Executed {
                    mut resp,
                    plan_cache_hit,
                } => {
                    if let Some(rp) = replay_plan {
                        replay_cache::merge_and_persist_replay_response(root, rp, &mut resp);
                    }
                    (resp, plan_cache_hit)
                }
            }
        }
    };

    let wall_ms = t_wall.elapsed().as_secs_f64() * 1000.0;
    let maxfail_reached = resp["maxfail_reached"].as_bool().unwrap_or(false);
    let session_exit_code = resp["session_exit_code"].as_i64().map(|v| v as i32);

    let passed = resp["passed"].as_u64().unwrap_or(0);
    let failed = resp["failed"].as_u64().unwrap_or(0);
    let skipped = resp["skipped"].as_u64().unwrap_or(0);
    let reruns_total = resp["reruns"].as_u64().unwrap_or(0);
    let flaky_total = resp["flaky"].as_u64().unwrap_or(0);
    let workers_used = resp["workers_used"].as_u64().unwrap_or(1);
    let backend_used = resp["backend_used"].as_str().unwrap_or("fork");

    let report_cases = runner::build_report_cases(&resp);
    emit_reports(&report_cases, wall_ms)?;

    if !workspace_mode && cfg.shard.is_none() {
        runner::persist_unit_durations(root, &resp);
    }
    let dyn_reach = runner::extract_dyn_reach(&resp);
    if !workspace_mode {
        coverage::merge_and_save_dyn_reach(root, &dyn_reach);
    }

    let runtestloop_handled = resp["runtestloop_handled"].as_bool().unwrap_or(false);
    let executed = resp["executed"]
        .as_u64()
        .unwrap_or(passed + failed + skipped);
    if failed == 0
        && !maxfail_reached
        && session_exit_code.is_none()
        && !(runtestloop_handled && executed == 0)
    {
        if workspace_mode {
            for (m_root, sk, hashes) in &ws_pending_green {
                pure_opt::record_green_hashes_scoped(m_root, sk, hashes);
            }
        } else if can_record_green && !pending_green_hashes.is_empty() {
            pure_opt::record_green_hashes_scoped(root, &settings.scope_key, &pending_green_hashes);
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
    let skip_cov_on_fail =
        cfg.no_cov_on_fail && (failed > 0 || !snap_outcome.conflicts.is_empty() || maxfail_reached);
    if cfg.cov && !skip_cov_on_fail {
        let mut raw_cov = runner::extract_cov_file_lines(&resp);
        if cfg.cov_append {
            coverage::load_and_merge_cov_cache(root, &mut raw_cov);
        }
        coverage::save_cov_cache(root, &raw_cov);
        let collected_tests = runner::extract_collected_test_files(&resp);
        let raw_branches = if cfg.cov_branch {
            coverage::extract_branch_arcs_from_response(&resp)
        } else {
            Default::default()
        };
        let mut eff_cov_cfg = cov_resolved.clone();
        eff_cov_cfg.branch_enabled = cfg.cov_branch;
        let branch_rep = coverage::analyze_coverage_with_branches(
            root,
            &raw_cov,
            &raw_branches,
            &eff_cov_cfg,
            &collected_tests,
        );
        let summary = branch_rep.summary.clone();
        let eff_pct = if branch_rep.branch_enabled {
            branch_rep.combined_percent
        } else {
            summary.percent
        };
        cov_pct_opt = Some(eff_pct);
        cov_term = coverage::emit_coverage_reports_with_branches(
            root,
            &branch_rep,
            &cfg.cov_reports,
            cfg.llm,
        )?;
        cov_datafile::write_coverage_datafile(
            root,
            Some(&resolved_py),
            eff_cov_cfg.data_file.as_deref(),
            cfg.cov_append,
            &branch_rep,
            &raw_cov,
            &raw_branches,
        )?;
        if let Some(threshold) = eff_cov_fail_under
            && eff_pct + f64::EPSILON < threshold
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
    let total_failed = failed + snap_outcome.conflicts.len() as u64;
    let timed_out = resp["timed_out"].as_bool().unwrap_or(false);
    let collection_error = resp["collection_error"].as_bool().unwrap_or(false);
    let selected = resp["selected"].as_u64().unwrap_or(executed);
    let collected = resp["collected"].as_u64().unwrap_or(selected);
    let no_tests_executed = executed == 0
        && passed == 0
        && total_failed == 0
        && skipped == 0
        && !maxfail_reached
        && !timed_out
        && !collection_error
        && session_exit_code.is_none();
    let llm_status = if let Some(ref red) = red_outcome {
        red.status
    } else if total_failed > 0
        || cov_fail_under_failed
        || diff_cov_fail_under_failed
        || maxfail_reached
        || timed_out
        || collection_error
        || session_exit_code.is_some_and(|c| c != 0)
    {
        "failed"
    } else if no_tests_executed && (!runtestloop_handled || cfg.require_tests) {
        if affected_active {
            "no_affected_tests"
        } else {
            "no_matching_tests"
        }
    } else {
        "passed"
    };
    let fallback_reason = resp
        .get("fallback_reason")
        .cloned()
        .unwrap_or(serde_json::Value::Null);

    if total_failed == 0
        && passed > 0
        && !maxfail_reached
        && !timed_out
        && session_exit_code.is_none()
    {
        daemon::daemon_mgmt::record_green_marker(root);
    }

    daemon::daemon_mgmt::emit_native_run_output(&daemon::daemon_mgmt::NativeRunOutputCtx {
        root,
        cfg,
        resp: &resp,
        resolved_py: &resolved_py,
        llm_status,
        backend_used,
        workers_used,
        collected,
        selected,
        executed,
        passed,
        failed,
        total_failed,
        skipped,
        reruns_total,
        flaky_total,
        maxfail_reached,
        plan_hit,
        graph_ms,
        wall_ms,
        workspace_mode,
        fallback_reason: &fallback_reason,
        snap_outcome: &snap_outcome,
        cov_pct_opt,
        cov_term: &cov_term,
        eff_cov_fail_under,
        cov_fail_under_failed,
        diff_cov_summary: diff_cov_summary.as_ref(),
        diff_cov_fail_under_failed,
        durations_report: durations_report.as_ref(),
        red_outcome: red_outcome.as_ref(),
    });

    if let Some(code) = session_exit_code {
        if code != 0 {
            std::process::exit(code);
        }
        return Ok(());
    }
    if let Some(red) = red_outcome {
        if red.exit_code != 0 {
            std::process::exit(red.exit_code);
        }
    } else if total_failed > 0 || maxfail_reached || timed_out || collection_error {
        std::process::exit(1);
    }
    if cov_fail_under_failed || diff_cov_fail_under_failed {
        std::process::exit(1);
    }
    if no_tests_executed && ((!affected_active && !runtestloop_handled) || cfg.require_tests) {
        std::process::exit(5);
    }
    Ok(())
}

fn run_doctor_compat_cmd(root: &Path, json_out: bool) -> Result<()> {
    let rep = doctor::run_doctor_compat(root, None)?;
    doctor::print_doctor_compat(&rep, json_out);
    Ok(())
}

fn run_init_cmd(root: &Path, agents: bool, claude: bool, codex: bool) -> Result<()> {
    let written = init_cmd::run_init(root, agents, claude, codex)?;
    for path in written {
        println!("ryjin init: updated {}", path.display());
    }
    Ok(())
}

fn run_main(cli: Cli) -> Result<()> {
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
        Commands::Daemon {
            action,
            python,
            all,
            json: json_out,
        } => {
            daemon::daemon_mgmt::handle_daemon_command(
                &default_root,
                &action,
                python.as_deref(),
                all,
                json_out,
            )?;
        }
        Commands::Doctor { json, compat } => {
            if compat {
                run_doctor_compat_cmd(&default_root, json)?;
            } else {
                let rep = doctor::run_doctor(&default_root)?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&rep)?);
                } else {
                    doctor::print_doctor_report(&rep);
                }
            }
        }
        Commands::Init {
            agents,
            claude,
            codex,
        } => {
            run_init_cmd(&default_root, agents, claude, codex)?;
        }
        Commands::Plan { json, args } => {
            daemon::daemon_mgmt::handle_plan_command(&default_root, json, args)?;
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
        Commands::Run { args } => {
            match cli::cli_addopts::parse_run_args_with_addopts(&default_root, &args)? {
                RunMode::Help => {
                    cli::print_run_help();
                }
                RunMode::Passthrough {
                    root_override,
                    python,
                    pytest_args,
                    jb_runner_script,
                    reason,
                    llm,
                    llm_full_tb,
                    timeout_sec,
                    require_tests,
                } => {
                    let root = match root_override {
                        Some(r) => r.canonicalize()?,
                        None => default_root,
                    };
                    let code = daemon::daemon_mgmt::run_passthrough_strict(
                        &daemon::daemon_mgmt::PassthroughExecOptions {
                            root: &root,
                            python: python.as_deref(),
                            pytest_args: &pytest_args,
                            jb_runner_script: jb_runner_script.as_deref(),
                            reason: &reason,
                            llm,
                            llm_full_tb,
                            timeout_sec,
                            require_tests,
                        },
                    )?;
                    if code != 0 {
                        std::process::exit(code);
                    }
                }
                RunMode::Native(cfg) => {
                    let root = match &cfg.root_override {
                        Some(r) => r.canonicalize()?,
                        None => default_root,
                    };
                    execute_run(&root, &cfg, &args)?;
                }
            }
        }
    }

    Ok(())
}

fn main() {
    let raw_argv: Vec<String> = std::env::args().collect();
    let normalized = cli::normalize_argv(raw_argv);
    let cli = match Cli::try_parse_from(normalized) {
        Ok(c) => c,
        Err(e) => {
            if matches!(
                e.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            ) {
                e.exit();
            }
            let _ = e.print();
            std::process::exit(4);
        }
    };
    if let Err(err) = run_main(cli) {
        if let Some(usage) = err.downcast_ref::<cli::cli_addopts::CliUsageError>() {
            eprintln!("{}", cli::cli_addopts::format_usage_error(&usage.0));
            std::process::exit(4);
        }
        eprintln!("Error: {err:#}");
        std::process::exit(3);
    }
}

#[cfg(test)]
mod tests {
    use ryjin::runner::resolve_effective_backend;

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
