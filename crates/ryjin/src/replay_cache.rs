//! Opt-in hermetic test-module capsule replay cache (`--replay-cache` / `RYJIN_REPLAY_CACHE=1`).
//! Uses two-stage `(top_level_fp, qualname -> symbol_fp)` fingerprints and AST statement-bijection
//! line/arc remapping so comment-only and dead `if TYPE_CHECKING:` edits replay with exact parity.

use crate::cli::RunConfig;
use crate::pytest_config::ActivePytestSettings;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

#[path = "replay_fingerprint.rs"]
pub mod fingerprint;
#[path = "replay_partial.rs"]
mod partial;

pub use fingerprint::{
    CollectionEnvDeps, EnvAccess, ModuleFp, ModuleLineRemap, SymbolFp, blake2b_256_hex,
    build_line_remap, capture_replay_user_env, fingerprint_module_source,
    fingerprint_module_source_with_profile, is_collection_sensitive, is_runtime_scope_env_key,
    normalize_rel_path, validate_and_collect_test_parts,
};
pub use partial::{
    CollectionReplayMeta, DirReadEntry, compute_dir_listing_hash, data_reads_fresh,
    dir_reads_fresh, emit_replay_diagnostics_stderr, merge_capsule_chunks,
    read_replay_allow_pure_binaries, synthesize_full_replay_response, used_binaries_fresh,
};
use partial::{
    MergedSlice, expand_effective_modules, merge_data_reads, merge_dir_reads, merge_sorted_map,
    parse_arc_map, parse_u32_map,
};

const CACHE_FILE: &str = "replay_v1.json";
const STORE_VERSION: u32 = 8;

pub fn env_replay_enabled() -> bool {
    std::env::var("RYJIN_REPLAY_CACHE").ok().is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

pub fn inline_snapshot_is_readonly_or_none(mode: Option<&str>) -> bool {
    mode.is_none_or(|m| {
        m.split(',')
            .all(|p| p.trim().is_empty() || p.trim() == "disable")
    })
}

pub fn is_replay_enabled(cfg: &RunConfig) -> bool {
    if !(cfg.replay_cache || env_replay_enabled()) {
        return false;
    }
    !cfg.expect_red
        && !cfg.last_failed
        && !cfg.failed_first
        && !cfg.snapshot_update
        && !cfg.snapshot_warn_unused
        && !cfg.snapshot_details
        && cfg.probes.is_empty()
        && cfg.randomly_seed.is_none()
        && cfg.shard.is_none()
        && cfg.reruns == 0
        && inline_snapshot_is_readonly_or_none(cfg.inline_snapshot.as_deref())
        && cfg.maxfail.is_none()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DataReadEntry {
    pub rel_path: String,
    pub size: u64,
    pub mtime_ns: i128,
    pub blake3: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsedBinaryEntry {
    pub path: String,
    pub size: u64,
    pub mtime_ns: i128,
    pub blake3: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CapsuleRecord {
    pub test_file: String,
    pub passed: u64,
    pub failed: u64,
    pub skipped: u64,
    pub reruns: u64,
    pub flaky: u64,
    pub hermetic: bool,
    #[serde(default)]
    pub is_partial_slice: bool,
    #[serde(default)]
    pub live_nodes: Vec<String>,
    #[serde(default)]
    pub file_poisoned: bool,
    #[serde(default)]
    pub non_hermetic_reasons: Vec<String>,
    pub touched_symbols: Vec<(String, String)>,
    pub touched_modules: Vec<String>,
    pub data_reads: Vec<DataReadEntry>,
    #[serde(default)]
    pub dir_reads: Vec<DirReadEntry>,
    #[serde(default)]
    pub used_binaries: Vec<UsedBinaryEntry>,
    #[serde(default)]
    pub runtime_env_keys: Vec<String>,
    #[serde(default)]
    pub runtime_env_all: bool,
    #[serde(default)]
    pub module_import_symbols: BTreeMap<String, Vec<(String, String)>>,
    #[serde(default)]
    pub all_env_hash: String,
    #[serde(default)]
    pub has_recorded_env: bool,
    #[serde(default)]
    pub tracked_env_values: BTreeMap<String, Option<String>>,
    pub cov_lines: BTreeMap<String, Vec<u32>>,
    pub branch_arcs: BTreeMap<String, Vec<[i64; 2]>>,
    pub dyn_reach: BTreeMap<String, Vec<String>>,
    pub test_cases: Vec<Value>,
    pub cleared_lastfailed: Vec<String>,
    pub phase_durations: Vec<Value>,
    pub duration_ms: f64,
    pub collected_test_files: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ScopeEntry {
    config_hashes: BTreeMap<String, String>,
    conftest_hashes: BTreeMap<String, String>,
    collection_symbols: Vec<(String, String)>,
    #[serde(default)]
    global_collection_data_reads: Vec<DataReadEntry>,
    #[serde(default)]
    global_collection_dir_reads: Vec<DirReadEntry>,
    #[serde(default)]
    module_collection_data_reads: BTreeMap<String, Vec<DataReadEntry>>,
    #[serde(default)]
    module_collection_dir_reads: BTreeMap<String, Vec<DirReadEntry>>,
    #[serde(default)]
    collection_env_deps: CollectionEnvDeps,
    #[serde(default)]
    scope_all_env_hash: String,
    #[serde(default)]
    has_scope_env: bool,
    #[serde(default)]
    scope_env_values: BTreeMap<String, Option<String>>,
    #[serde(default)]
    collection_cov_lines: BTreeMap<String, Vec<u32>>,
    #[serde(default)]
    collection_branch_arcs: BTreeMap<String, Vec<[i64; 2]>>,
    module_fps: BTreeMap<String, ModuleFp>,
    capsules: BTreeMap<String, CapsuleRecord>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ReplayStore {
    version: u32,
    scopes: BTreeMap<String, ScopeEntry>,
}

pub struct ReplayPlan {
    pub scope_key: String,
    pub run_cov: bool,
    pub run_cov_branch: bool,
    pub config_hashes: BTreeMap<String, String>,
    pub conftest_hashes: BTreeMap<String, String>,
    pub current_fps: BTreeMap<String, ModuleFp>,
    pub collection_symbols: Vec<(String, String)>,
    pub global_collection_data_reads: Vec<DataReadEntry>,
    pub global_collection_dir_reads: Vec<DirReadEntry>,
    pub module_collection_data_reads: BTreeMap<String, Vec<DataReadEntry>>,
    pub module_collection_dir_reads: BTreeMap<String, Vec<DirReadEntry>>,
    pub collection_env_deps: CollectionEnvDeps,
    pub collection_cov_lines: BTreeMap<String, Vec<u32>>,
    pub collection_branch_arcs: BTreeMap<String, Vec<[i64; 2]>>,
    pub dirty_test_files: Vec<String>,
    pub partial_files: BTreeSet<String>,
    pub replay_split_live_nodes: BTreeMap<String, Vec<String>>,
    dirty_whole_files: Vec<String>,
    whole_candidates: Vec<String>,
    pub replayed_capsules: Vec<CapsuleRecord>,
    pub replay_hits: usize,
    pub replay_misses: usize,
    all_capsules_prev: BTreeMap<String, CapsuleRecord>,
    prev_module_fps: BTreeMap<String, ModuleFp>,
    store: ReplayStore,
}

fn cache_path(root: &Path) -> PathBuf {
    root.join(".ryjin_cache").join(CACHE_FILE)
}

fn load_store(root: &Path) -> ReplayStore {
    std::fs::read(cache_path(root))
        .ok()
        .and_then(|b| serde_json::from_slice::<ReplayStore>(&b).ok())
        .filter(|s| s.version == STORE_VERSION)
        .unwrap_or_else(|| ReplayStore {
            version: STORE_VERSION,
            scopes: BTreeMap::new(),
        })
}

fn save_store(root: &Path, store: &ReplayStore) {
    let dir = crate::cache_dir::ensure_ryjin_cache_dir(root);
    let path = dir.join(CACHE_FILE);
    let tmp = dir.join(format!("{CACHE_FILE}.{}.tmp", std::process::id()));
    if let Ok(bytes) = serde_json::to_vec(store)
        && std::fs::write(&tmp, bytes).is_ok()
    {
        let _ = std::fs::rename(&tmp, &path);
    }
}

#[allow(clippy::too_many_arguments)]
pub fn compute_scope_key(
    cfg: &RunConfig,
    settings: &ActivePytestSettings,
    resolved_py: &Path,
    dist_info_fp: Option<&str>,
    cov_sources: &[String],
    cov_paths: &[Vec<String>],
    emit_test_cases: bool,
    effective_inline_snapshot: Option<&str>,
    allow_pure_binaries: &[String],
    selection_targets: Option<&[String]>,
) -> String {
    let mut h = blake3::Hasher::new();
    let portable_rt = fingerprint::portable_runtime_identity(resolved_py);
    for s in [
        env!("CARGO_PKG_VERSION"),
        portable_rt.as_str(),
        dist_info_fp.unwrap_or(""),
        &settings.portable_scope_key,
        if cfg.cov { "cov=1" } else { "cov=0" },
        if cfg.cov_branch { "br=1" } else { "br=0" },
        if cfg.no_fast_asgi { "fa=0" } else { "fa=1" },
        if cfg.benchmark_only { "bo=1" } else { "bo=0" },
        if cfg.benchmark_skip { "bs=1" } else { "bs=0" },
        if cfg.benchmark_disable {
            "bd=1"
        } else {
            "bd=0"
        },
        if cfg.disable_warnings { "dw=1" } else { "dw=0" },
        if emit_test_cases { "tc=1" } else { "tc=0" },
        cfg.keyword.as_deref().unwrap_or(""),
        cfg.markexpr.as_deref().unwrap_or(""),
        cfg.import_mode.as_deref().unwrap_or(""),
        effective_inline_snapshot.unwrap_or(""),
    ] {
        h.update(s.as_bytes());
        h.update(b"\0");
    }
    let mut sorted_cov = cov_sources.to_vec();
    sorted_cov.sort();
    let eff_extra = if selection_targets.is_some() {
        cfg.extra_cli_args.clone()
    } else {
        partial::strip_test_part_args(&cfg.extra_cli_args)
    };
    let mut sorted_bins = allow_pure_binaries.to_vec();
    sorted_bins.sort();
    sorted_bins.dedup();
    let sel_vec: Vec<String> = selection_targets
        .map(<[String]>::to_vec)
        .unwrap_or_default();
    for list in [
        &sorted_cov,
        &cfg.ignores,
        &cfg.ignore_globs,
        &cfg.deselect,
        &eff_extra,
        &cfg.plugins,
        &cfg.override_ini,
        &cfg.warnings,
        &sorted_bins,
        &sel_vec,
    ] {
        h.update(&(list.len() as u32).to_le_bytes());
        for item in list {
            h.update(item.as_bytes());
            h.update(b"\0");
        }
    }
    for grp in cov_paths {
        h.update(&(grp.len() as u32).to_le_bytes());
        for item in grp {
            h.update(item.as_bytes());
            h.update(b"\0");
        }
    }
    let mut env_pairs: Vec<(String, String)> = std::env::vars()
        .filter(|(k, _)| fingerprint::is_runtime_scope_env_key(k))
        .collect();
    env_pairs.sort();
    h.update(&(env_pairs.len() as u32).to_le_bytes());
    for (k, v) in env_pairs {
        h.update(k.as_bytes());
        h.update(b"=");
        h.update(v.as_bytes());
        h.update(b"\0");
    }
    h.finalize().to_hex()[..24].to_string()
}

#[allow(clippy::too_many_arguments)]
fn try_remap_capsule(
    root: &Path,
    cap: &CapsuleRecord,
    old_fps: &BTreeMap<String, ModuleFp>,
    new_fps: &BTreeMap<String, ModuleFp>,
    old_closures: &rustc_hash::FxHashMap<String, BTreeSet<String>>,
    new_closures: &rustc_hash::FxHashMap<String, BTreeSet<String>>,
    module_data_reads: &BTreeMap<String, Vec<DataReadEntry>>,
    module_dir_reads: &BTreeMap<String, Vec<DirReadEntry>>,
    collection_env_deps: &CollectionEnvDeps,
    conftest_rels: &BTreeMap<String, String>,
    current_user_env: &BTreeMap<String, String>,
    current_all_env_hash: &str,
    run_cov: bool,
    run_cov_branch: bool,
    allow_pure_binaries: &[String],
) -> Option<CapsuleRecord> {
    if !cap.hermetic || cap.failed > 0 {
        return None;
    }
    let ancestors = fingerprint::ancestor_conftest_rels(&cap.test_file, conftest_rels);
    let eff_mods =
        expand_effective_modules(&cap.touched_modules, &ancestors, old_closures, new_closures);
    let env_access = fingerprint::compute_capsule_env_access(
        cap,
        &eff_mods,
        &ancestors,
        old_fps,
        new_fps,
        current_user_env,
        collection_env_deps,
    );
    if !fingerprint::env_values_match(
        &env_access,
        cap.has_recorded_env,
        &cap.all_env_hash,
        &cap.tracked_env_values,
        current_user_env,
        current_all_env_hash,
    ) {
        return None;
    }
    if fingerprint::explain_capsule_nondeterminism(
        &cap.test_file,
        &cap.touched_modules,
        &cap.touched_symbols,
        old_fps,
        new_fps,
        conftest_rels,
    )
    .is_some()
    {
        return None;
    }
    if !data_reads_fresh(root, &cap.data_reads)
        || !dir_reads_fresh(root, &cap.dir_reads)
        || !used_binaries_fresh(&cap.used_binaries, allow_pure_binaries)
    {
        return None;
    }
    let capsule_introspects = eff_mods.iter().any(|m| {
        old_fps.get(m).is_some_and(|fp| fp.unsafe_ast_shift)
            || new_fps.get(m).is_some_and(|fp| fp.unsafe_ast_shift)
    });
    let capsule_dynamic_attr = eff_mods.iter().any(|m| {
        old_fps.get(m).is_some_and(|fp| fp.has_dynamic_attr)
            || new_fps.get(m).is_some_and(|fp| fp.has_dynamic_attr)
    });
    for mrel in &eff_mods {
        let (old_m, new_m) = (old_fps.get(mrel)?, new_fps.get(mrel)?);
        if old_m.top_level_fp != new_m.top_level_fp || old_m.direct_imports != new_m.direct_imports
        {
            return None;
        }
        if capsule_dynamic_attr && old_m.attr_meta_fp != new_m.attr_meta_fp {
            return None;
        }
        if old_m.file_hash != new_m.file_hash
            && (capsule_introspects || old_m.unsafe_ast_shift || new_m.unsafe_ast_shift)
        {
            return None;
        }
        if let Some(md) = module_data_reads.get(mrel)
            && !data_reads_fresh(root, md)
        {
            return None;
        }
        if let Some(mr) = module_dir_reads.get(mrel)
            && !dir_reads_fresh(root, mr)
        {
            return None;
        }
    }
    if !partial::capsule_symbols_fresh(
        cap,
        &eff_mods,
        old_fps,
        new_fps,
        &collection_env_deps.module_import_symbols,
    ) {
        return None;
    }

    let mut remapped = cap.clone();
    if run_cov {
        let (new_cov, new_arcs) = fingerprint::remap_cov_maps(
            &cap.cov_lines,
            &cap.branch_arcs,
            &cap.data_reads,
            old_fps,
            new_fps,
            run_cov_branch,
        )?;
        remapped.cov_lines = new_cov;
        if run_cov_branch {
            remapped.branch_arcs = new_arcs;
        }
    }
    Some(remapped)
}

#[allow(clippy::too_many_arguments)]
fn empty_plan(
    scope_key: String,
    run_cov: bool,
    run_cov_branch: bool,
    config_hashes: BTreeMap<String, String>,
    conftest_hashes: BTreeMap<String, String>,
    current_fps: BTreeMap<String, ModuleFp>,
    whole_candidates: &[String],
    live_partial_targets: &[String],
    partial_files: BTreeSet<String>,
    store: ReplayStore,
) -> ReplayPlan {
    let mut dirty_test_files = whole_candidates.to_vec();
    dirty_test_files.extend(live_partial_targets.iter().cloned());
    let replay_misses = dirty_test_files.len();
    ReplayPlan {
        scope_key,
        run_cov,
        run_cov_branch,
        config_hashes,
        conftest_hashes,
        current_fps,
        collection_symbols: Vec::new(),
        global_collection_data_reads: Vec::new(),
        global_collection_dir_reads: Vec::new(),
        module_collection_data_reads: BTreeMap::new(),
        module_collection_dir_reads: BTreeMap::new(),
        collection_env_deps: CollectionEnvDeps::default(),
        collection_cov_lines: BTreeMap::new(),
        collection_branch_arcs: BTreeMap::new(),
        dirty_test_files,
        partial_files,
        replay_split_live_nodes: BTreeMap::new(),
        dirty_whole_files: whole_candidates.to_vec(),
        whole_candidates: whole_candidates.to_vec(),
        replayed_capsules: Vec::new(),
        replay_hits: 0,
        replay_misses,
        all_capsules_prev: BTreeMap::new(),
        prev_module_fps: BTreeMap::new(),
        store,
    }
}

#[allow(clippy::too_many_arguments)]
pub fn prepare_replay_plan(
    root: &Path,
    scope_key: String,
    explicit_cfg: Option<&Path>,
    whole_candidates: &[String],
    live_partial_targets: &[String],
    partial_files: BTreeSet<String>,
    allow_pure_binaries: &[String],
    run_cov: bool,
    run_cov_branch: bool,
) -> ReplayPlan {
    let (current_fps, conftest_hashes) = fingerprint::scan_repo_module_fps(root);
    prepare_replay_plan_with_fps(
        root,
        scope_key,
        explicit_cfg,
        whole_candidates,
        live_partial_targets,
        partial_files,
        allow_pure_binaries,
        run_cov,
        run_cov_branch,
        current_fps,
        conftest_hashes,
    )
}

#[allow(clippy::too_many_arguments)]
fn prepare_replay_plan_with_fps(
    root: &Path,
    scope_key: String,
    explicit_cfg: Option<&Path>,
    whole_candidates: &[String],
    live_partial_targets: &[String],
    partial_files: BTreeSet<String>,
    allow_pure_binaries: &[String],
    run_cov: bool,
    run_cov_branch: bool,
    current_fps: BTreeMap<String, ModuleFp>,
    conftest_hashes: BTreeMap<String, String>,
) -> ReplayPlan {
    let store = load_store(root);
    let config_hashes = fingerprint::hash_config_files(root, explicit_cfg);
    let (current_user_env, current_all_env_hash) = capture_replay_user_env();
    let mut changed_set: BTreeSet<PathBuf> = BTreeSet::new();
    for scope in store.scopes.values() {
        for (rel, fp) in &current_fps {
            if scope
                .module_fps
                .get(rel)
                .is_some_and(|old| old.file_hash != fp.file_hash)
            {
                changed_set.insert(PathBuf::from(rel));
            }
        }
        for (rel, hash) in &conftest_hashes {
            if scope
                .conftest_hashes
                .get(rel)
                .is_some_and(|old| old != hash)
            {
                changed_set.insert(PathBuf::from(rel));
            }
        }
    }
    if !changed_set.is_empty() {
        let changed_paths: Vec<PathBuf> = changed_set.into_iter().collect();
        crate::affected::unlink_stale_pycs_for_paths(root, &changed_paths);
    }
    let scope_usable = store.scopes.get(&scope_key).is_some_and(|scope| {
        let mut scope_env_access = fingerprint::compute_scope_env_access(
            &conftest_hashes,
            &scope.collection_symbols,
            &scope.module_fps,
            &scope.collection_env_deps,
        );
        scope_env_access.merge(&fingerprint::compute_scope_env_access(
            &conftest_hashes,
            &scope.collection_symbols,
            &current_fps,
            &scope.collection_env_deps,
        ));
        scope.config_hashes == config_hashes
            && fingerprint::conftest_semantically_equal(
                &scope.conftest_hashes,
                &conftest_hashes,
                &scope.module_fps,
                &current_fps,
            )
            && data_reads_fresh(root, &scope.global_collection_data_reads)
            && dir_reads_fresh(root, &scope.global_collection_dir_reads)
            && fingerprint::env_values_match(
                &scope_env_access,
                scope.has_scope_env,
                &scope.scope_all_env_hash,
                &scope.scope_env_values,
                &current_user_env,
                &current_all_env_hash,
            )
            && !scope.collection_symbols.iter().any(|(mrel, qn)| {
                let (Some(old_m), Some(new_m)) =
                    (scope.module_fps.get(mrel), current_fps.get(mrel))
                else {
                    return true;
                };
                if old_m.file_hash == new_m.file_hash {
                    return false;
                }
                if old_m.unsafe_ast_shift
                    || new_m.unsafe_ast_shift
                    || old_m.top_level_fp != new_m.top_level_fp
                {
                    return true;
                }
                if old_m.is_top_level_covered_qualname(qn)
                    && new_m.is_top_level_covered_qualname(qn)
                {
                    return false;
                }
                match (old_m.symbols.get(qn), new_m.symbols.get(qn)) {
                    (Some(o), Some(n)) => o.body_fp != n.body_fp,
                    _ => true,
                }
            })
    });
    if !scope_usable {
        return empty_plan(
            scope_key,
            run_cov,
            run_cov_branch,
            config_hashes,
            conftest_hashes,
            current_fps,
            whole_candidates,
            live_partial_targets,
            partial_files,
            store,
        );
    }
    let scope = &store.scopes[&scope_key];
    let global_mods: BTreeSet<&str> = conftest_hashes
        .keys()
        .map(String::as_str)
        .chain(scope.collection_symbols.iter().map(|(m, _)| m.as_str()))
        .collect();
    let keep_col_mod = |mrel: &str| {
        global_mods.contains(mrel)
            || match (scope.module_fps.get(mrel), current_fps.get(mrel)) {
                (Some(o), Some(n)) => {
                    o.file_hash == n.file_hash
                        || (!o.unsafe_ast_shift
                            && !n.unsafe_ast_shift
                            && o.top_level_fp == n.top_level_fp)
                }
                _ => false,
            }
    };
    let (collection_cov_lines, collection_branch_arcs) = if run_cov {
        let filt_cov: BTreeMap<String, Vec<u32>> = scope
            .collection_cov_lines
            .iter()
            .filter(|(m, _)| keep_col_mod(m))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let filt_br: BTreeMap<String, Vec<[i64; 2]>> = scope
            .collection_branch_arcs
            .iter()
            .filter(|(m, _)| keep_col_mod(m))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let Some(remapped) = fingerprint::remap_cov_maps(
            &filt_cov,
            &filt_br,
            &[],
            &scope.module_fps,
            &current_fps,
            run_cov_branch,
        ) else {
            return empty_plan(
                scope_key,
                run_cov,
                run_cov_branch,
                config_hashes,
                conftest_hashes,
                current_fps,
                whole_candidates,
                live_partial_targets,
                partial_files,
                store,
            );
        };
        remapped
    } else {
        (BTreeMap::new(), BTreeMap::new())
    };
    let old_closures = fingerprint::build_transitive_import_closures(&scope.module_fps);
    let new_closures = fingerprint::build_transitive_import_closures(&current_fps);

    let whole_set: BTreeSet<&str> = whole_candidates.iter().map(String::as_str).collect();
    let mut dirty_whole = Vec::new();
    let mut replayed = Vec::new();
    let mut split_live_nodes: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut extra_live_targets: Vec<String> = Vec::new();
    for tf in whole_candidates {
        if let Some(cap) = scope.capsules.get(tf) {
            if let Some(remapped) = try_remap_capsule(
                root,
                cap,
                &scope.module_fps,
                &current_fps,
                &old_closures,
                &new_closures,
                &scope.module_collection_data_reads,
                &scope.module_collection_dir_reads,
                &scope.collection_env_deps,
                &conftest_hashes,
                &current_user_env,
                &current_all_env_hash,
                run_cov,
                run_cov_branch,
                allow_pure_binaries,
            ) {
                if remapped.is_partial_slice && !remapped.live_nodes.is_empty() {
                    split_live_nodes.insert(tf.clone(), remapped.live_nodes.clone());
                    extra_live_targets.extend(remapped.live_nodes.iter().cloned());
                }
                replayed.push(remapped);
            } else {
                if !cap.file_poisoned && !cap.live_nodes.is_empty() {
                    split_live_nodes.insert(tf.clone(), cap.live_nodes.clone());
                }
                dirty_whole.push(tf.clone());
            }
        } else {
            dirty_whole.push(tf.clone());
        }
    }
    // Preserve untouched shard/partial-file capsules only when still valid for `current_fps`.
    let mut preserved_prev = BTreeMap::new();
    for (tf, cap) in &scope.capsules {
        if whole_set.contains(tf.as_str()) {
            continue;
        }
        if let Some(remapped) = try_remap_capsule(
            root,
            cap,
            &scope.module_fps,
            &current_fps,
            &old_closures,
            &new_closures,
            &scope.module_collection_data_reads,
            &scope.module_collection_dir_reads,
            &scope.collection_env_deps,
            &conftest_hashes,
            &current_user_env,
            &current_all_env_hash,
            run_cov,
            run_cov_branch,
            allow_pure_binaries,
        ) {
            preserved_prev.insert(tf.clone(), remapped);
        }
    }
    let mut dirty_test_files = dirty_whole.clone();
    dirty_test_files.extend(live_partial_targets.iter().cloned());
    dirty_test_files.extend(extra_live_targets);
    let replay_hits = replayed.len();
    let replay_misses = dirty_test_files.len();
    ReplayPlan {
        scope_key,
        run_cov,
        run_cov_branch,
        config_hashes,
        conftest_hashes,
        current_fps,
        collection_symbols: scope.collection_symbols.clone(),
        global_collection_data_reads: scope.global_collection_data_reads.clone(),
        global_collection_dir_reads: scope.global_collection_dir_reads.clone(),
        module_collection_data_reads: scope.module_collection_data_reads.clone(),
        module_collection_dir_reads: scope.module_collection_dir_reads.clone(),
        collection_env_deps: scope.collection_env_deps.clone(),
        collection_cov_lines,
        collection_branch_arcs,
        dirty_test_files,
        partial_files,
        replay_split_live_nodes: split_live_nodes,
        dirty_whole_files: dirty_whole,
        whole_candidates: whole_candidates.to_vec(),
        replayed_capsules: replayed,
        replay_hits,
        replay_misses,
        all_capsules_prev: preserved_prev,
        prev_module_fps: scope.module_fps.clone(),
        store,
    }
}

pub fn merge_and_persist_replay_response(root: &Path, plan: ReplayPlan, resp: &mut Value) {
    let mut new_capsules = plan.all_capsules_prev;
    new_capsules.retain(|tf, _| plan.current_fps.contains_key(tf));
    for dt in &plan.dirty_whole_files {
        new_capsules.remove(dt);
    }
    for rc in &plan.replayed_capsules {
        new_capsules.insert(rc.test_file.clone(), rc.clone());
    }
    let meta: CollectionReplayMeta = resp
        .get("replay_collection_meta")
        .filter(|v| !v.is_null())
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    let mut col_env_deps = plan.collection_env_deps;
    let mod_unchanged = |m: &str| match (plan.prev_module_fps.get(m), plan.current_fps.get(m)) {
        (Some(o), Some(n)) => {
            o.file_hash == n.file_hash
                || (!o.unsafe_ast_shift && !n.unsafe_ast_shift && o.top_level_fp == n.top_level_fp)
        }
        _ => false,
    };
    col_env_deps.retain_unchanged(mod_unchanged);
    col_env_deps.absorb_meta(&meta);
    let mut col_syms: BTreeSet<(String, String)> = plan.collection_symbols.into_iter().collect();
    if !meta.global_symbols.is_empty() {
        col_syms.extend(meta.global_symbols);
    } else if let Some(arr) = resp
        .get("replay_collection_symbols")
        .and_then(Value::as_array)
    {
        for item in arr {
            if let Some(pair) = item.as_array()
                && pair.len() == 2
                && let (Some(a), Some(b)) = (pair[0].as_str(), pair[1].as_str())
            {
                col_syms.insert((a.to_string(), b.to_string()));
            }
        }
    }
    let global_col_data =
        merge_data_reads(plan.global_collection_data_reads, meta.global_data_reads);
    let global_col_dirs = merge_dir_reads(plan.global_collection_dir_reads, meta.global_dir_reads);
    let mut mod_col_data = plan.module_collection_data_reads;
    let mut mod_col_dirs = plan.module_collection_dir_reads;
    mod_col_data.retain(|m, _| mod_unchanged(m));
    mod_col_dirs.retain(|m, _| mod_unchanged(m));
    for (m, reads) in meta.module_data_reads {
        let prev = mod_col_data.remove(&m).unwrap_or_default();
        mod_col_data.insert(m, merge_data_reads(prev, reads));
    }
    for (m, dirs) in meta.module_dir_reads {
        let prev = mod_col_dirs.remove(&m).unwrap_or_default();
        mod_col_dirs.insert(m, merge_dir_reads(prev, dirs));
    }
    let col_cov = merge_sorted_map(
        plan.collection_cov_lines,
        parse_u32_map(resp.get("replay_import_cov")),
    );
    let col_branches = merge_sorted_map(
        plan.collection_branch_arcs,
        parse_arc_map(resp.get("replay_import_branches")),
    );
    let dirty_whole_set: BTreeSet<&str> =
        plan.dirty_whole_files.iter().map(String::as_str).collect();
    let (current_user_env, current_all_env_hash) = capture_replay_user_env();
    let cur_closures = fingerprint::build_transitive_import_closures(&plan.current_fps);
    let mut decode_failed = false;
    let mut incoming_by_file: BTreeMap<String, CapsuleRecord> = BTreeMap::new();
    match resp.get("replay_capsules") {
        Some(v) if !v.is_null() => match v.as_array() {
            Some(caps_val) => {
                for cv in caps_val {
                    let Ok(mut cap) = serde_json::from_value::<CapsuleRecord>(cv.clone()) else {
                        decode_failed = true;
                        break;
                    };
                    if plan.partial_files.contains(&cap.test_file)
                        || !dirty_whole_set.contains(cap.test_file.as_str())
                    {
                        continue;
                    }
                    if let Some(pmods) = meta.per_file_modules.get(&cap.test_file) {
                        let mut ms: BTreeSet<String> = cap.touched_modules.into_iter().collect();
                        ms.extend(pmods.iter().cloned());
                        cap.touched_modules = ms.into_iter().collect();
                    }
                    if let Some(psyms) = meta.per_file_symbols.get(&cap.test_file) {
                        let mut ss: BTreeSet<(String, String)> =
                            cap.touched_symbols.into_iter().collect();
                        ss.extend(psyms.iter().cloned());
                        cap.touched_symbols = ss.into_iter().collect();
                    }
                    match incoming_by_file.entry(cap.test_file.clone()) {
                        std::collections::btree_map::Entry::Vacant(e) => {
                            e.insert(cap);
                        }
                        std::collections::btree_map::Entry::Occupied(mut e) => {
                            let prev = std::mem::take(e.get_mut());
                            *e.get_mut() = merge_capsule_chunks(prev, cap);
                        }
                    }
                }
            }
            None => decode_failed = true,
        },
        _ => {}
    }
    if !decode_failed {
        for (tf, mut cap) in incoming_by_file {
            let ancestors =
                fingerprint::ancestor_conftest_rels(&cap.test_file, &plan.conftest_hashes);
            let eff_mods = expand_effective_modules(
                &cap.touched_modules,
                &ancestors,
                &cur_closures,
                &cur_closures,
            );
            if plan.run_cov {
                for mrel in &eff_mods {
                    if let Some(lines) = col_cov.get(mrel) {
                        let mut s: BTreeSet<u32> = cap
                            .cov_lines
                            .remove(mrel)
                            .unwrap_or_default()
                            .into_iter()
                            .collect();
                        s.extend(lines.iter().copied());
                        if !s.is_empty() {
                            cap.cov_lines.insert(mrel.clone(), s.into_iter().collect());
                        }
                    }
                    if plan.run_cov_branch
                        && let Some(arcs) = col_branches.get(mrel)
                    {
                        let mut s: BTreeSet<[i64; 2]> = cap
                            .branch_arcs
                            .remove(mrel)
                            .unwrap_or_default()
                            .into_iter()
                            .collect();
                        s.extend(arcs.iter().copied());
                        if !s.is_empty() {
                            cap.branch_arcs
                                .insert(mrel.clone(), s.into_iter().collect());
                        }
                    }
                }
            }
            let cap_env_access = fingerprint::compute_capsule_env_access(
                &cap,
                &eff_mods,
                &ancestors,
                &plan.current_fps,
                &plan.current_fps,
                &current_user_env,
                &col_env_deps,
            );
            cap.all_env_hash = current_all_env_hash.clone();
            cap.has_recorded_env = true;
            cap.tracked_env_values =
                fingerprint::snapshot_env_values(&cap_env_access, &current_user_env);
            col_env_deps.absorb_import_symbols(&cap.module_import_symbols);
            new_capsules.insert(tf, cap);
        }
    }
    if !plan.replayed_capsules.is_empty() {
        let mut merged = MergedSlice::default();
        merged.absorb_response(resp);
        for rc in &plan.replayed_capsules {
            merged.absorb_capsule(rc);
        }
        merged.apply_into(resp, resp["failed"].as_u64().unwrap_or(0));
    }
    let unreplayed = partial::build_replay_unreplayed_diagnostics(
        &new_capsules,
        &plan.whole_candidates,
        &plan.current_fps,
        &plan.conftest_hashes,
    );
    resp["replay_unreplayed"] = Value::Array(unreplayed);
    resp["replay_hits"] = json!(plan.replay_hits);
    resp["replay_misses"] = json!(plan.replay_misses);
    resp["replay_full_hit"] = json!(false);
    if decode_failed
        || resp["timed_out"].as_bool().unwrap_or(false)
        || resp["collection_error"].as_bool().unwrap_or(false)
        || resp["maxfail_reached"].as_bool().unwrap_or(false)
        || !resp.get("session_exit_code").is_none_or(Value::is_null)
    {
        return;
    }
    let mut store = plan.store;
    store.version = STORE_VERSION;
    let col_syms_vec: Vec<(String, String)> = col_syms.iter().cloned().collect();
    let scope_env_access = fingerprint::compute_scope_env_access(
        &plan.conftest_hashes,
        &col_syms_vec,
        &plan.current_fps,
        &col_env_deps,
    );
    let scope_env_values = fingerprint::snapshot_env_values(&scope_env_access, &current_user_env);
    let pruned_fps = fingerprint::prune_unused_module_fps(
        &plan.current_fps,
        &plan.conftest_hashes,
        &col_syms,
        &col_cov,
        &col_branches,
        &mod_col_data,
        &mod_col_dirs,
        &new_capsules,
    );
    store.scopes.insert(
        plan.scope_key,
        ScopeEntry {
            config_hashes: plan.config_hashes,
            conftest_hashes: plan.conftest_hashes,
            collection_symbols: col_syms_vec,
            global_collection_data_reads: global_col_data,
            global_collection_dir_reads: global_col_dirs,
            module_collection_data_reads: mod_col_data,
            module_collection_dir_reads: mod_col_dirs,
            collection_env_deps: col_env_deps,
            scope_all_env_hash: current_all_env_hash,
            has_scope_env: true,
            scope_env_values,
            collection_cov_lines: col_cov,
            collection_branch_arcs: col_branches,
            module_fps: pruned_fps,
            capsules: new_capsules,
        },
    );
    save_store(root, &store);
}

#[allow(clippy::too_many_arguments)]
pub fn maybe_prepare_replay_plan(
    root: &Path,
    cfg: &RunConfig,
    settings: &ActivePytestSettings,
    resolved_py: &Path,
    targets: &[String],
    cov_sources: &[String],
    cov_paths: &[Vec<String>],
    emit_test_cases: bool,
    active_py_files: &[String],
    effective_inline_snapshot: Option<&str>,
) -> Option<ReplayPlan> {
    if cfg.pyargs
        || !is_replay_enabled(cfg)
        || !inline_snapshot_is_readonly_or_none(effective_inline_snapshot)
        || settings.doctest_active
        || partial::has_test_shard_flag(&cfg.extra_cli_args)
        || partial::has_test_shard_flag(&settings.addopts_tokens)
    {
        return None;
    }
    if !targets.is_empty()
        && targets
            .iter()
            .any(|t| !crate::runner::target_path_exists(root, t))
    {
        return None;
    }

    let mut partial_files = BTreeSet::new();
    let mut non_node_targets = Vec::new();
    let mut node_targets = Vec::new();
    for t in targets {
        if t.contains("::") {
            if let Some(file_part) = t.split("::").next()
                && let Some(norm) = normalize_rel_path(root, file_part)
            {
                partial_files.insert(norm);
            }
            node_targets.push(t.clone());
        } else {
            non_node_targets.push(PathBuf::from(t));
        }
    }
    if !targets.is_empty() && non_node_targets.is_empty() {
        return None;
    }
    validate_and_collect_test_parts(root, &cfg.extra_cli_args, &mut partial_files)?;
    validate_and_collect_test_parts(root, &settings.addopts_tokens, &mut partial_files)?;

    let discovered = crate::collector::discover_candidate_files_with_config(
        root,
        &non_node_targets,
        Some(active_py_files),
        settings.testpaths.as_deref(),
    );
    let mut eff_ig = cfg.ignores.clone();
    eff_ig.extend(settings.configured_ignores.iter().cloned());
    let mut eff_igg = cfg.ignore_globs.clone();
    eff_igg.extend(settings.configured_ignore_globs.iter().cloned());
    let mut candidates = Vec::new();
    for p in discovered {
        if p.file_name().and_then(|n| n.to_str()) == Some("conftest.py") {
            continue;
        }
        let rel = p
            .strip_prefix(root)
            .unwrap_or(&p)
            .to_string_lossy()
            .replace('\\', "/");
        if crate::lastfailed::is_rel_ignored(root, root, &rel, &eff_ig, &eff_igg) {
            continue;
        }
        candidates.push(rel);
    }
    candidates.sort();
    candidates.dedup();

    let mut whole_candidates = Vec::new();
    let mut live_partial_targets = Vec::new();
    let mut covered_partial_files = BTreeSet::new();
    for c in candidates {
        if partial_files.contains(&c) {
            covered_partial_files.insert(c.clone());
            live_partial_targets.push(c);
        } else {
            whole_candidates.push(c);
        }
    }
    // Keep explicit `file.py::node` targets only when their file was not already selected whole.
    for t in node_targets {
        let covered = t
            .split("::")
            .next()
            .and_then(|f| normalize_rel_path(root, f))
            .is_some_and(|n| covered_partial_files.contains(&n));
        if !covered {
            live_partial_targets.push(t);
        }
    }
    if whole_candidates.is_empty() {
        return None;
    }
    let allow_pure_binaries = read_replay_allow_pure_binaries(root);
    let dist_fp = crate::prefetch::compute_dist_info_fingerprint(root, cfg.python.as_deref());
    let (current_fps, conftest_hashes) = fingerprint::scan_repo_module_fps(root);
    let selection_targets = is_collection_sensitive(settings, &current_fps).then_some(targets);
    let scope_key = compute_scope_key(
        cfg,
        settings,
        resolved_py,
        dist_fp.as_deref(),
        cov_sources,
        cov_paths,
        emit_test_cases,
        effective_inline_snapshot,
        &allow_pure_binaries,
        selection_targets,
    );
    Some(prepare_replay_plan_with_fps(
        root,
        scope_key,
        cfg.config_file.as_deref(),
        &whole_candidates,
        &live_partial_targets,
        partial_files,
        &allow_pure_binaries,
        cfg.cov,
        cfg.cov_branch,
        current_fps,
        conftest_hashes,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bijects_shifted_lines_and_exit_arcs_across_comments_and_type_checking() {
        let old_src = "\
from typing import TYPE_CHECKING

def helper(x):
    if x > 0:
        return x + 1
    return 0
";
        let new_src = "\
from typing import TYPE_CHECKING

# Added explanatory comment
if TYPE_CHECKING:
    from collections.abc import Sequence

def helper(x):
    if x > 0:
        return x + 1
    return 0
";
        let old_fp = fingerprint_module_source(old_src);
        let new_fp = fingerprint_module_source(new_src);
        assert_eq!(old_fp.top_level_fp, new_fp.top_level_fp);
        assert_eq!(
            old_fp.symbols["helper"].body_fp,
            new_fp.symbols["helper"].body_fp
        );
        let rmap = build_line_remap(&old_fp, &new_fp).unwrap();
        assert!(rmap.changed_old_lines.is_empty());
        assert_eq!(rmap.map_line(4), Some(8));
        assert_eq!(rmap.map_line(5), Some(9));
        assert_eq!(rmap.map_arc_endpoint(-3), Some(-7));
    }
}
