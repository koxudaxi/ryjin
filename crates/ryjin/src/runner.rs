//! Shared single-suite execution pipeline used by both single-repository runs
//! and isolated `[tool.uv.workspace]` member runs.

use crate::cli::{RandomlySeed, RunConfig};
use crate::daemon;
use crate::lastfailed;
use crate::prefetch;
use crate::progress::ProgressRenderer;
use crate::pure_opt;
use crate::reports;
use anyhow::{Result, bail};
use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

pub(crate) fn target_path_exists(root: &Path, target: &str) -> bool {
    let file_part = target.split("::").next().unwrap_or(target);
    let p = Path::new(file_part);
    if p.is_absolute() {
        p.exists()
    } else {
        root.join(p).exists()
    }
}

pub(crate) fn resolve_pyargs_audit_targets(root: &Path, targets: &[String]) -> (Vec<String>, bool) {
    let root_canon = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let is_under_root = |p: &Path| {
        p.canonicalize()
            .is_ok_and(|canon| canon.starts_with(&root_canon))
    };
    let mut out = Vec::new();
    let mut has_external = false;
    for raw in targets {
        let base = raw.split("::").next().unwrap_or(raw).trim();
        if base.is_empty() {
            continue;
        }
        let direct = if Path::new(base).is_absolute() {
            PathBuf::from(base)
        } else {
            root.join(base)
        };
        if direct.exists() {
            if is_under_root(&direct) {
                out.push(base.to_string());
            } else {
                has_external = true;
            }
            continue;
        }
        let mut resolved_local = false;
        if !base.contains('/') && !base.contains('\\') {
            let rel_mod = base.replace('.', "/");
            for cand in [
                format!("{rel_mod}.py"),
                rel_mod.clone(),
                format!("src/{rel_mod}.py"),
                format!("src/{rel_mod}"),
            ] {
                let cand_path = root.join(&cand);
                if cand_path.exists() {
                    if is_under_root(&cand_path) {
                        out.push(cand);
                        resolved_local = true;
                    }
                    break;
                }
            }
        }
        if !resolved_local {
            has_external = true;
        }
    }
    (out, has_external)
}

pub(crate) fn has_external_pyargs_targets(root: &Path, targets: &[String]) -> bool {
    resolve_pyargs_audit_targets(root, targets).1
}

pub fn resolve_effective_backend(backend: &str, subinterp_flag: bool) -> &'static str {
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

fn read_available_mem_mib_linux() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let text = std::fs::read_to_string("/proc/meminfo").ok()?;
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("MemAvailable:") {
                let kib: u64 = rest.split_whitespace().next()?.parse().ok()?;
                return Some(kib / 1024);
            }
        }
        None
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

pub fn compute_io_worker_scaling(
    cfg: &RunConfig,
    audit: &pure_opt::PruneAuditSummary,
    avail_mem_mib_override: Option<u64>,
) -> (usize, usize) {
    if cfg.dist.as_deref() == Some("no")
        || (cfg.workers_auto && cfg.plugins.iter().any(|p| p == "no:xdist"))
    {
        return (1, 1);
    }
    let base_cores = cfg.workers.max(1);
    let async_io_concurrency =
        if !audit.hermetic_async_files.is_empty() && (cfg.workers_auto || cfg.workers > 1) {
            8
        } else {
            1
        };
    if !cfg.workers_auto {
        return (base_cores, async_io_concurrency);
    }
    let total_io = audit.async_io_test_count + audit.sync_io_test_count;
    if total_io == 0 {
        return (base_cores, 1);
    }
    if audit.classified_test_count > 0 && total_io.saturating_mul(2) < audit.classified_test_count {
        return (base_cores, async_io_concurrency);
    }
    let mem_cap = if let Some(mib) = avail_mem_mib_override {
        ((mib.saturating_sub(512)) / 96).max(1) as usize
    } else {
        read_available_mem_mib_linux()
            .map(|mib| ((mib.saturating_sub(512)) / 96).max(1) as usize)
            .unwrap_or_else(|| base_cores.saturating_mul(4))
    };
    let lane2_tests = audit.sync_io_test_count + audit.non_hermetic_async_io_test_count;
    if lane2_tests > 0 {
        let cap = base_cores.saturating_mul(4).min(mem_cap).max(1);
        let desired = lane2_tests.max(base_cores);
        (desired.min(cap), async_io_concurrency)
    } else if !audit.hermetic_async_files.is_empty() {
        let cap = base_cores.saturating_mul(2).min(mem_cap).max(1);
        let desired = audit.async_io_test_count.div_ceil(4).max(base_cores);
        (desired.min(cap), async_io_concurrency)
    } else {
        (base_cores, async_io_concurrency)
    }
}

pub fn extract_cov_file_lines(resp: &Value) -> FxHashMap<String, Vec<u32>> {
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

pub fn extract_collected_test_files(resp: &Value) -> FxHashSet<String> {
    let mut out = FxHashSet::default();
    if let Some(arr) = resp["collected_test_files"].as_array() {
        for v in arr {
            if let Some(s) = v.as_str() {
                out.insert(s.to_string());
            }
        }
    }
    out
}

pub fn extract_dyn_reach(resp: &Value) -> FxHashMap<String, Vec<String>> {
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

pub fn persist_unit_durations(root: &Path, resp: &Value) {
    let Some(obj) = resp["file_durations_ms"].as_object() else {
        return;
    };
    if obj.is_empty() {
        return;
    }
    let path = root.join(".ryjin_cache").join("durations_v1.json");
    let mut merged: BTreeMap<String, f64> = std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    for (k, v) in obj {
        if let Some(ms) = v.as_f64() {
            if ms.is_finite() && ms > 0.0 {
                merged.insert(k.clone(), ms);
            } else {
                merged.remove(k);
            }
        }
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(bytes) = serde_json::to_vec(&merged) {
        let _ = std::fs::write(path, bytes);
    }
}

pub fn build_report_cases(resp: &Value) -> Vec<reports::TestCaseRecord> {
    let parsed_cases: Vec<reports::TestCaseRecord> = resp
        .get("test_cases")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    let has_non_empty_failures = resp["failures"]
        .as_array()
        .is_some_and(|arr| !arr.is_empty());
    if parsed_cases.is_empty()
        && (has_non_empty_failures
            || resp["timed_out"].as_bool().unwrap_or(false)
            || resp["collection_error"].as_bool().unwrap_or(false))
    {
        return reports::synthesize_fallback_cases(resp);
    }
    if !has_non_empty_failures {
        return parsed_cases;
    }
    let mut combined = parsed_cases;
    let mut remaining_represented: HashMap<String, usize> = HashMap::new();
    for case in &combined {
        if matches!(case.status.as_str(), "failed" | "error") {
            *remaining_represented
                .entry(case.node_id.clone())
                .or_insert(0) += 1;
        }
    }
    for fallback in reports::synthesize_fallback_cases(resp) {
        if let Some(count) = remaining_represented.get_mut(&fallback.node_id)
            && *count > 0
        {
            *count -= 1;
            continue;
        }
        combined.push(fallback);
    }
    combined
}

pub struct SuiteRunInput<'a> {
    pub root: &'a Path,
    pub lf_root: &'a Path,
    pub cfg: &'a RunConfig,
    pub targets: &'a [String],
    pub targets_are_explicit: bool,
    pub extra_ignores: &'a [String],
    pub cov_sources: &'a [String],
    pub cov_paths: &'a [Vec<String>],
    pub effective_backend: &'a str,
    pub effective_inline_snapshot: Option<&'a str>,
    pub eff_maxfail: Option<usize>,
    pub eff_lf: bool,
    pub eff_ff: bool,
    pub eff_lfnf: &'a str,
    pub emit_test_cases: bool,
    pub track_dyn_reach: bool,
    pub replay_record: bool,
    pub replay_split_live_nodes: Option<&'a std::collections::BTreeMap<String, Vec<String>>>,
    pub cache_dir: &'a str,
    pub allow_pytest_cache: bool,
    pub python_files: Option<&'a [String]>,
    pub testpaths: Option<&'a [String]>,
    pub norecursedirs_patterns: Option<&'a [String]>,
    pub configured_ignores: &'a [String],
    pub configured_ignore_globs: &'a [String],
    pub doctest_modules: bool,
    pub allow_static_pruning: bool,
    pub default_markexpr: Option<&'a str>,
    pub force_rootdir: Option<&'a Path>,
    pub prev_lastfailed: &'a BTreeSet<String>,
    pub error_context: &'a str,
}

pub enum SuiteRunOutcome {
    DeselectedByLastFailed,
    PrunedAll {
        total_test_files: usize,
        pruned_by_kleene: usize,
    },
    PostConfigureUsageError(String),
    Executed {
        resp: Value,
        plan_cache_hit: bool,
    },
}

pub fn execute_single_suite(input: &SuiteRunInput<'_>) -> Result<SuiteRunOutcome> {
    let cfg = input.cfg;
    let mut targets = input.targets.to_vec();
    let mut targets_are_explicit = input.targets_are_explicit;
    let mut lf_active = false;
    let mut lf_nodeids: Vec<String> = Vec::new();
    let mut all_ignores = cfg.ignores.clone();
    for ig in input.extra_ignores.iter().chain(input.configured_ignores) {
        if !all_ignores.contains(ig) {
            all_ignores.push(ig.clone());
        }
    }
    let mut all_ignore_globs = cfg.ignore_globs.clone();
    for igg in input.configured_ignore_globs {
        if !all_ignore_globs.contains(igg) {
            all_ignore_globs.push(igg.clone());
        }
    }
    if input.eff_lf && !cfg.pyargs {
        match crate::pytest_config::plan_last_failed_scoped(
            input.root,
            input.lf_root,
            &targets,
            input.prev_lastfailed,
            input.eff_lfnf,
            &all_ignores,
            &all_ignore_globs,
            input.python_files,
            input.testpaths,
            input.doctest_modules,
        ) {
            lastfailed::LastFailedPlan::DeselectAll => {
                return Ok(SuiteRunOutcome::DeselectedByLastFailed);
            }
            lastfailed::LastFailedPlan::Selected {
                target_files,
                nodeids,
            } => {
                targets = target_files;
                lf_nodeids = nodeids;
                lf_active = true;
                targets_are_explicit = false;
            }
            lastfailed::LastFailedPlan::RunAll => {}
        }
    } else if input.eff_lf && cfg.pyargs {
        if input.prev_lastfailed.is_empty() && input.eff_lfnf == "none" {
            return Ok(SuiteRunOutcome::DeselectedByLastFailed);
        }
        if !input.prev_lastfailed.is_empty() {
            lf_nodeids = input.prev_lastfailed.iter().cloned().collect();
            lf_active = true;
        }
    } else if input.eff_ff {
        lf_nodeids = input.prev_lastfailed.iter().cloned().collect();
    }

    let has_missing_target = !cfg.pyargs
        && !targets.is_empty()
        && targets.iter().any(|t| !target_path_exists(input.root, t));
    let allow_pruning = input.allow_static_pruning && !cfg.pyargs && !has_missing_target;
    let (pyargs_audit_targets, has_external_pyargs_target) = if cfg.pyargs {
        resolve_pyargs_audit_targets(input.root, &targets)
    } else {
        (Vec::new(), false)
    };
    let (audit_targets, audit_explicit) = if cfg.pyargs {
        (&pyargs_audit_targets[..], !pyargs_audit_targets.is_empty())
    } else {
        (&targets[..], targets_are_explicit)
    };
    let audit = if cfg.pyargs && audit_targets.is_empty() && !targets.is_empty() {
        pure_opt::PruneAuditSummary::default()
    } else {
        pure_opt::audit_and_prune_test_files_scoped(
            input.root,
            audit_targets,
            &all_ignores,
            &all_ignore_globs,
            cfg.keyword.as_deref(),
            cfg.markexpr.as_deref(),
            input.default_markexpr,
            input.python_files,
            input.testpaths,
            input.norecursedirs_patterns,
            input.doctest_modules,
            allow_pruning,
            audit_explicit,
        )
    };
    if allow_pruning && audit.total_test_files > 0 && audit.surviving_test_files.is_empty() {
        return Ok(SuiteRunOutcome::PrunedAll {
            total_test_files: audit.total_test_files,
            pruned_by_kleene: audit.pruned_by_kleene,
        });
    }
    let (effective_workers, async_io_concurrency) = compute_io_worker_scaling(cfg, &audit, None);
    let effective_targets =
        if allow_pruning && audit.pruned_by_kleene > 0 && !audit.surviving_test_files.is_empty() {
            audit.surviving_test_files.clone()
        } else {
            targets
        };

    let force_proc_isolation = audit.requires_process_isolation
        || has_external_pyargs_target
        || crate::cli_flags::plugin_requires_process_isolation(&cfg.plugins)
        || cfg.requires_process_isolation;
    let dispatched_backend = if input.effective_backend == "auto" && force_proc_isolation {
        "fork-heki"
    } else {
        input.effective_backend
    };
    let resolved_basetemp = cfg.basetemp.as_ref().map(|p| {
        let full = if p.is_absolute() {
            p.clone()
        } else {
            input.root.join(p)
        };
        std::path::absolute(&full)
            .unwrap_or(full)
            .to_string_lossy()
            .into_owned()
    });
    let resolved_config_file = cfg.config_file.as_ref().map(|p| {
        let full = if p.is_absolute() {
            p.clone()
        } else {
            input.root.join(p)
        };
        std::path::absolute(&full)
            .unwrap_or(full)
            .to_string_lossy()
            .into_owned()
    });
    let resolved_rootdir = input
        .force_rootdir
        .map(|p| p.to_string_lossy().into_owned())
        .or_else(|| {
            cfg.rootdir.as_ref().map(|p| {
                let full = if p.is_absolute() {
                    p.clone()
                } else {
                    input.root.join(p)
                };
                std::path::absolute(&full)
                    .unwrap_or(full)
                    .to_string_lossy()
                    .into_owned()
            })
        });
    let seed_val = cfg.randomly_seed.as_ref().map(|s| match s {
        RandomlySeed::Seed(v) => json!(v),
        RandomlySeed::Last => json!("last"),
        RandomlySeed::Default => json!("default"),
    });
    let shard_val = cfg.shard.map(|(m, n)| json!([m, n]));
    let progress_enabled = cfg.progress.is_enabled(cfg.llm);

    let caller_disable_autoload = cfg.disable_plugin_autoload
        || std::env::var_os("PYTEST_DISABLE_PLUGIN_AUTOLOAD").is_some_and(|v| !v.is_empty());
    let no_fast_asgi = cfg.no_fast_asgi
        || std::env::var("RYJIN_NO_FAST_ASGI").ok().is_some_and(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        });
    let mut req_payload = json!({
        "cmd": "run",
        "targets": effective_targets,
        "keyword": cfg.keyword,
        "markexpr": cfg.markexpr,
        "workers": effective_workers,
        "backend": dispatched_backend,
        "cov": cfg.cov,
        "cov_sources": input.cov_sources,
        "cov_paths": input.cov_paths,
        "stream_progress": progress_enabled,
        "track_dyn_reach": input.track_dyn_reach,
        "ignores": all_ignores,
        "ignore_globs": cfg.ignore_globs,
        "deselect": cfg.deselect,
        "basetemp": resolved_basetemp,
        "config_file": resolved_config_file,
        "rootdir": resolved_rootdir,
        "disable_warnings": cfg.disable_warnings,
        "import_mode": cfg.import_mode,
        "dist": cfg.dist,
        "plugins": cfg.plugins,
        "disable_plugin_autoload": caller_disable_autoload,
        "override_ini": cfg.override_ini,
        "warnings": cfg.warnings,
        "zero_assert_files": audit.zero_assert_files,
        "stateful_order_locked_files": audit.stateful_order_locked_files,
        "inline_snapshot_mode": input.effective_inline_snapshot,
        "has_empty_snapshot_call": audit.has_empty_snapshot_call,
        "uses_inline_snapshot": audit.uses_inline_snapshot,
        "has_async_tests": audit.has_async_tests,
        "uses_hypothesis": audit.uses_hypothesis,
        "snapshot_update": cfg.snapshot_update,
        "snapshot_warn_unused": cfg.snapshot_warn_unused,
        "snapshot_details": cfg.snapshot_details,
        "emit_test_cases": input.emit_test_cases,
        "reruns": cfg.reruns,
        "reruns_delay": cfg.reruns_delay,
        "only_rerun": cfg.only_rerun,
        "timeout_sec": cfg.timeout_sec,
        "shard": shard_val,
        "randomly_seed": seed_val,
    });
    req_payload["workers_explicit"] = json!(cfg.workers_explicit);
    req_payload["requested_workers"] = json!(cfg.workers.max(1));
    req_payload["llm"] = json!(cfg.llm);
    req_payload["llm_full_tb"] = json!(cfg.llm_full_tb);
    req_payload["locals"] = json!(cfg.locals);
    req_payload["probes"] = json!(cfg.probes);
    req_payload["probe_vars"] = json!(cfg.probe_vars);
    req_payload["max_hits"] = json!(cfg.max_hits);
    req_payload["benchmark_disable"] = json!(cfg.benchmark_disable);
    req_payload["benchmark_skip"] = json!(cfg.benchmark_skip);
    req_payload["benchmark_only"] = json!(cfg.benchmark_only);
    req_payload["maxfail"] = json!(input.eff_maxfail);
    req_payload["expect_red"] = json!(cfg.expect_red);
    req_payload["lf_active"] = json!(lf_active);
    req_payload["ff_active"] = json!(input.eff_ff && !lf_active);
    req_payload["lf_nodeids"] = json!(lf_nodeids);
    req_payload["prev_lastfailed"] =
        json!(input.prev_lastfailed.iter().cloned().collect::<Vec<_>>());
    req_payload["capture_durations"] = json!(cfg.durations.is_some());
    req_payload["durations_n"] = json!(cfg.durations);
    req_payload["durations_min"] = json!(cfg.durations_min);
    req_payload["cov_branch"] = json!(cfg.cov_branch);
    req_payload["cli_args"] = json!(cfg.extra_cli_args);
    req_payload["log_cli_level"] = json!(cfg.log_cli_level);
    let py_override = cfg.python.as_deref();
    let no_subproc_zygote = cfg.no_subproc_zygote
        || std::env::var("RYJIN_NO_SUBPROC_ZYGOTE")
            .ok()
            .is_some_and(|v| {
                matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                )
            });
    let plugin_mods = prefetch::active_pytest11_plugin_modules(
        input.root,
        py_override,
        &cfg.plugins,
        caller_disable_autoload,
    );
    let run_cold =
        has_external_pyargs_target || daemon::daemon_mgmt::effective_cold_mode(input.root, cfg);
    let need_prewarm_cexts = cfg!(unix)
        && ((dispatched_backend != "spawn" && effective_workers >= 2) || !no_subproc_zygote);
    let installed_single_phase_exts = if dispatched_backend == "auto" && effective_workers >= 2 {
        prefetch::find_single_phase_extensions(input.root, py_override)
    } else {
        Vec::new()
    };
    let need_scoped_imports = need_prewarm_cexts || !installed_single_phase_exts.is_empty();
    let all_project_py = (need_scoped_imports || run_cold)
        .then(|| crate::affected::discover_all_project_python_files(input.root));
    let scoped_ext_fan_in = need_scoped_imports.then(|| {
        prefetch::collect_target_scoped_external_imports_with_files(
            input.root,
            py_override,
            &effective_targets,
            &plugin_mods,
            all_project_py.as_deref().unwrap_or(&[]),
        )
    });
    let prewarm_cexts = if need_prewarm_cexts {
        scoped_ext_fan_in.as_ref().map_or_else(Vec::new, |fan_in| {
            prefetch::compute_prewarm_cexts_from_fan_in(
                input.root,
                py_override,
                input.cov_sources,
                fan_in,
            )
        })
    } else {
        Vec::new()
    };
    let env_no_io_workers = std::env::var("RYJIN_NO_IO_WORKERS").ok().is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    });
    let eff_io_workers: Option<usize> = if env_no_io_workers {
        Some(0)
    } else {
        cfg.io_workers
    };
    let avail_cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let can_spawn_aux_io = effective_workers >= 2
        && input.eff_maxfail.unwrap_or(0) == 0
        && cfg.dist.as_deref() != Some("no")
        && match eff_io_workers {
            Some(0) => false,
            Some(_) => true,
            None => effective_workers < avail_cpus,
        };
    let (blocking_io_files, blocking_io_nodes) = if can_spawn_aux_io {
        let scan_files = if !audit.surviving_test_files.is_empty() {
            &audit.surviving_test_files[..]
        } else {
            &effective_targets[..]
        };
        crate::io_lanes::collect_blocking_io_targets_for_root(input.root, scan_files, py_override)
    } else {
        (Vec::new(), Vec::new())
    };
    req_payload["async_io_concurrency"] = json!(async_io_concurrency);
    req_payload["hermetic_async_files"] = json!(audit.hermetic_async_files);
    req_payload["blocking_io_files"] = json!(blocking_io_files);
    req_payload["blocking_io_nodes"] = json!(blocking_io_nodes);
    req_payload["io_workers"] = json!(eff_io_workers);
    req_payload["subproc_files"] = json!(audit.subproc_files);
    req_payload["prewarm_cexts"] = json!(prewarm_cexts);
    req_payload["cov_context"] = json!(cfg.cov_context);
    req_payload["no_src_path"] = json!(cfg.no_src_path);
    let dist_info_fp = prefetch::compute_dist_info_fingerprint(input.root, py_override);
    let single_phase_exts = if !installed_single_phase_exts.is_empty() {
        let scoped_imports: Vec<String> = scoped_ext_fan_in
            .as_ref()
            .map(|fan_in| fan_in.keys().cloned().collect())
            .unwrap_or_default();
        prefetch::matches_single_phase_import(&scoped_imports, &installed_single_phase_exts)
    } else {
        Vec::new()
    };
    if !single_phase_exts.is_empty() {
        req_payload["backend"] = json!("fork-heki");
    }
    if let Some(ref fp) = dist_info_fp {
        req_payload["dist_info_fingerprint"] = json!(fp);
    }
    req_payload["no_fast_asgi"] = json!(no_fast_asgi);
    req_payload["no_subproc_zygote"] = json!(no_subproc_zygote);
    req_payload["replay_record"] = json!(input.replay_record);
    if let Some(split_map) = input.replay_split_live_nodes
        && !split_map.is_empty()
    {
        req_payload["replay_split_live_nodes"] = json!(split_map);
    }
    req_payload["idle_ttl_sec"] = json!(cfg.daemon_ttl_sec);
    let starting_daemon = !run_cold && !daemon::endpoint_for(input.root, py_override).exists();
    if run_cold {
        prefetch::unlink_subsecond_stale_pycs_in_files(all_project_py.as_deref().unwrap_or(&[]));
    }
    let _prefetch = (run_cold || starting_daemon).then(|| {
        prefetch::spawn_cold_page_cache_prefetch(input.root, py_override, &effective_targets)
    });
    let mut progress = ProgressRenderer::new(cfg.progress, cfg.llm, cfg.quiet);
    progress.begin_startup(starting_daemon);
    let resp_res = if run_cold {
        daemon::run_cold_once_streaming(
            input.root,
            py_override,
            &req_payload,
            cfg.timeout_sec,
            &mut |ev| progress.handle_event(ev),
        )
    } else {
        daemon::send_rpc_with_restart(
            input.root,
            py_override,
            &req_payload,
            cfg.timeout_sec,
            &mut |ev| progress.handle_event(ev),
        )
    };
    progress.finish();
    drop(_prefetch);
    let resp = resp_res?;
    if !resp["ok"].as_bool().unwrap_or(false) {
        if let Some(msg) = resp["usage_error"].as_str() {
            if resp["post_configure"].as_bool().unwrap_or(false) {
                return Ok(SuiteRunOutcome::PostConfigureUsageError(msg.to_string()));
            }
            return Err(crate::cli::cli_addopts::pytest_usage_err(msg));
        }
        bail!("{}: {resp}", input.error_context);
    }
    if !resp["timed_out"].as_bool().unwrap_or(false) {
        lastfailed::save_lastfailed_from_response_with_opts(
            input.lf_root,
            input.cache_dir,
            input.prev_lastfailed,
            &resp,
            input.allow_pytest_cache,
        )?;
    }
    let plan_cache_hit = resp["plan_cache_hit"].as_bool().unwrap_or(false);
    Ok(SuiteRunOutcome::Executed {
        resp,
        plan_cache_hit,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_io_worker_scaling_honors_no_xdist_when_auto() {
        let mut audit = pure_opt::PruneAuditSummary {
            async_io_test_count: 8,
            classified_test_count: 8,
            ..Default::default()
        };
        audit
            .hermetic_async_files
            .push("tests/test_async.py".to_string());

        let mut cfg = RunConfig {
            workers: 4,
            workers_auto: true,
            plugins: vec!["no:xdist".to_string()],
            ..RunConfig::default()
        };
        assert_eq!(compute_io_worker_scaling(&cfg, &audit, Some(8192)), (1, 1));

        cfg.workers_auto = false;
        assert_eq!(compute_io_worker_scaling(&cfg, &audit, Some(8192)), (4, 8));
    }
}
