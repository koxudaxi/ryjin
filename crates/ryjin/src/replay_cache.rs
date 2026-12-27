//! Opt-in hermetic test-module capsule replay cache (`--replay-cache` / `RYJIN_REPLAY_CACHE=1`).
//! Uses two-stage `(top_level_fp, qualname -> symbol_fp)` fingerprints and AST statement-bijection
//! line/arc remapping so comment-only and dead `if TYPE_CHECKING:` edits replay with exact parity.

use crate::cli::RunConfig;
use crate::pytest_config::ActivePytestSettings;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

#[path = "replay_fingerprint.rs"]
pub mod fingerprint;

pub use fingerprint::{
    EnvAccess, ModuleFp, ModuleLineRemap, SymbolFp, blake2b_256_hex, build_line_remap,
    capture_volatile_replay_env, fingerprint_module_source, fingerprint_module_source_with_profile,
    is_collection_sensitive, is_volatile_replay_env_key, normalize_rel_path,
    read_replay_allow_pure_binaries, validate_and_collect_test_parts,
};

const CACHE_FILE: &str = "replay_v1.json";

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
    pub touched_symbols: Vec<(String, String)>,
    pub touched_modules: Vec<String>,
    pub data_reads: Vec<DataReadEntry>,
    #[serde(default)]
    pub used_binaries: Vec<UsedBinaryEntry>,
    #[serde(default)]
    pub volatile_env: BTreeMap<String, String>,
    #[serde(default)]
    pub has_volatile_env: bool,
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
    pub dirty_test_files: Vec<String>,
    pub partial_files: BTreeSet<String>,
    dirty_whole_files: Vec<String>,
    pub replayed_capsules: Vec<CapsuleRecord>,
    pub replay_hits: usize,
    pub replay_misses: usize,
    all_capsules_prev: BTreeMap<String, CapsuleRecord>,
    store: ReplayStore,
}

fn cache_path(root: &Path) -> PathBuf {
    root.join(".ryjin_cache").join(CACHE_FILE)
}

fn load_store(root: &Path) -> ReplayStore {
    std::fs::read(cache_path(root))
        .ok()
        .and_then(|b| serde_json::from_slice::<ReplayStore>(&b).ok())
        .filter(|s| s.version == 1)
        .unwrap_or_else(|| ReplayStore {
            version: 1,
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
    for s in [
        env!("CARGO_PKG_VERSION"),
        &resolved_py.to_string_lossy(),
        dist_info_fp.unwrap_or(""),
        &settings.scope_key,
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
        fingerprint::strip_test_part_args(&cfg.extra_cli_args)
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
        .filter(|(k, _)| !fingerprint::is_volatile_replay_env_key(k))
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

fn file_entry_fresh(p: &Path, size: u64, mtime_ns: i128, digest: &str) -> bool {
    let Ok(meta) = std::fs::metadata(p) else {
        return false;
    };
    let mtime = meta
        .modified()
        .ok()
        .map(|t| match t.duration_since(std::time::UNIX_EPOCH) {
            Ok(d) => d.as_nanos() as i128,
            Err(e) => -(e.duration().as_nanos() as i128),
        })
        .unwrap_or(0);
    if meta.len() == size && mtime == mtime_ns {
        return true;
    }
    std::fs::read(p)
        .ok()
        .is_some_and(|bytes| fingerprint::verify_data_digest(&bytes, digest))
}

pub fn data_reads_fresh(root: &Path, reads: &[DataReadEntry]) -> bool {
    reads
        .iter()
        .all(|e| file_entry_fresh(&root.join(&e.rel_path), e.size, e.mtime_ns, &e.blake3))
}

fn conftest_semantically_equal(
    old_conftests: &BTreeMap<String, String>,
    new_conftests: &BTreeMap<String, String>,
    old_fps: &BTreeMap<String, ModuleFp>,
    new_fps: &BTreeMap<String, ModuleFp>,
) -> bool {
    if old_conftests.len() != new_conftests.len() {
        return false;
    }
    for (rel, new_hash) in new_conftests {
        let Some(old_hash) = old_conftests.get(rel) else {
            return false;
        };
        if old_hash == new_hash {
            continue;
        }
        let (Some(old_fp), Some(new_fp)) = (old_fps.get(rel), new_fps.get(rel)) else {
            return false;
        };
        if old_fp.unsafe_ast_shift
            || new_fp.unsafe_ast_shift
            || old_fp.module_init_fp.is_empty()
            || new_fp.module_init_fp.is_empty()
        {
            return false;
        }
        if old_fp.module_init_fp != new_fp.module_init_fp {
            return false;
        }
        if old_fp.symbols.len() != new_fp.symbols.len() {
            return false;
        }
        for (qn, old_sym) in &old_fp.symbols {
            let Some(new_sym) = new_fp.symbols.get(qn) else {
                return false;
            };
            if old_sym.body_fp != new_sym.body_fp {
                return false;
            }
        }
    }
    true
}

pub fn used_binaries_fresh(entries: &[UsedBinaryEntry], allowed_basenames: &[String]) -> bool {
    entries.iter().all(|entry| {
        let base = entry
            .path
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(&entry.path)
            .trim()
            .to_ascii_lowercase();
        let base_no_exe = base.strip_suffix(".exe").unwrap_or(&base);
        !base.is_empty()
            && allowed_basenames
                .iter()
                .any(|a| a == &base || a == base_no_exe)
            && file_entry_fresh(
                Path::new(&entry.path),
                entry.size,
                entry.mtime_ns,
                &entry.blake3,
            )
    })
}

#[allow(clippy::too_many_arguments)]
fn try_remap_capsule(
    root: &Path,
    cap: &CapsuleRecord,
    old_fps: &BTreeMap<String, ModuleFp>,
    new_fps: &BTreeMap<String, ModuleFp>,
    conftest_rels: &BTreeMap<String, String>,
    current_volatile_env: &BTreeMap<String, String>,
    run_cov: bool,
    run_cov_branch: bool,
    allow_pure_binaries: &[String],
) -> Option<CapsuleRecord> {
    if !cap.hermetic || cap.failed > 0 {
        return None;
    }
    if !fingerprint::volatile_env_fresh(cap, old_fps, new_fps, conftest_rels, current_volatile_env)
    {
        return None;
    }
    let test_new = new_fps.get(&cap.test_file)?;
    if test_new.uses_unmocked_nondeterminism
        || old_fps
            .get(&cap.test_file)
            .is_some_and(|m| m.uses_unmocked_nondeterminism)
    {
        return None;
    }
    if !data_reads_fresh(root, &cap.data_reads)
        || !used_binaries_fresh(&cap.used_binaries, allow_pure_binaries)
    {
        return None;
    }
    for mrel in &cap.touched_modules {
        let (old_m, new_m) = (old_fps.get(mrel)?, new_fps.get(mrel)?);
        if old_m.uses_unmocked_nondeterminism || new_m.uses_unmocked_nondeterminism {
            return None;
        }
        if old_m.top_level_fp != new_m.top_level_fp {
            return None;
        }
        if old_m.file_hash != new_m.file_hash && (old_m.unsafe_ast_shift || new_m.unsafe_ast_shift)
        {
            return None;
        }
    }
    for (mrel, qn) in &cap.touched_symbols {
        let (old_m, new_m) = (old_fps.get(mrel)?, new_fps.get(mrel)?);
        if old_m.file_hash == new_m.file_hash {
            continue;
        }
        if old_m.unsafe_ast_shift || new_m.unsafe_ast_shift {
            return None;
        }
        if old_m.symbols.get(qn)?.body_fp != new_m.symbols.get(qn)?.body_fp {
            return None;
        }
    }

    let mut remapped = cap.clone();
    if run_cov {
        let mut new_cov: BTreeMap<String, Vec<u32>> = BTreeMap::new();
        let mut cache: FxHashMap<String, Option<ModuleLineRemap>> = FxHashMap::default();
        for (mrel, lines) in &cap.cov_lines {
            let (old_m, new_m) = (old_fps.get(mrel)?, new_fps.get(mrel)?);
            if old_m.file_hash == new_m.file_hash {
                new_cov.insert(mrel.clone(), lines.clone());
                continue;
            }
            if old_m.top_level_fp != new_m.top_level_fp {
                return None;
            }
            let rmap = cache
                .entry(mrel.clone())
                .or_insert_with(|| build_line_remap(old_m, new_m))
                .as_ref()?;
            let mut out = BTreeSet::new();
            for &ol in lines {
                out.insert(rmap.map_line(ol)?);
            }
            new_cov.insert(mrel.clone(), out.into_iter().collect());
        }
        remapped.cov_lines = new_cov;

        if run_cov_branch {
            let mut new_arcs: BTreeMap<String, Vec<[i64; 2]>> = BTreeMap::new();
            for (mrel, arcs) in &cap.branch_arcs {
                let (old_m, new_m) = (old_fps.get(mrel)?, new_fps.get(mrel)?);
                if old_m.file_hash == new_m.file_hash {
                    new_arcs.insert(mrel.clone(), arcs.clone());
                    continue;
                }
                let rmap = cache
                    .entry(mrel.clone())
                    .or_insert_with(|| build_line_remap(old_m, new_m))
                    .as_ref()?;
                let mut out = BTreeSet::new();
                for &[a, b] in arcs {
                    let is_module_exit = b == -1
                        && a > 0
                        && old_m.top_level_lines.binary_search(&(a as u32)).is_ok()
                        && !old_m
                            .symbols
                            .values()
                            .any(|s| s.first_lineno == 1 && (a as u32) <= s.end_lineno);
                    let nb = if is_module_exit {
                        -1
                    } else {
                        rmap.map_arc_endpoint(b)?
                    };
                    out.insert([rmap.map_arc_endpoint(a)?, nb]);
                }
                new_arcs.insert(mrel.clone(), out.into_iter().collect());
            }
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
        dirty_test_files,
        partial_files,
        dirty_whole_files: whole_candidates.to_vec(),
        replayed_capsules: Vec::new(),
        replay_hits: 0,
        replay_misses,
        all_capsules_prev: BTreeMap::new(),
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
    let current_volatile_env = capture_volatile_replay_env();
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
        scope.config_hashes == config_hashes
            && conftest_semantically_equal(
                &scope.conftest_hashes,
                &conftest_hashes,
                &scope.module_fps,
                &current_fps,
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
                qn != "<module>"
                    && match (old_m.symbols.get(qn), new_m.symbols.get(qn)) {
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

    let whole_set: BTreeSet<&str> = whole_candidates.iter().map(String::as_str).collect();
    let mut dirty_whole = Vec::new();
    let mut replayed = Vec::new();
    for tf in whole_candidates {
        if let Some(cap) = scope.capsules.get(tf)
            && let Some(remapped) = try_remap_capsule(
                root,
                cap,
                &scope.module_fps,
                &current_fps,
                &conftest_hashes,
                &current_volatile_env,
                run_cov,
                run_cov_branch,
                allow_pure_binaries,
            )
        {
            replayed.push(remapped);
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
            &conftest_hashes,
            &current_volatile_env,
            run_cov,
            run_cov_branch,
            allow_pure_binaries,
        ) {
            preserved_prev.insert(tf.clone(), remapped);
        }
    }
    let mut dirty_test_files = dirty_whole.clone();
    dirty_test_files.extend(live_partial_targets.iter().cloned());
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
        dirty_test_files,
        partial_files,
        dirty_whole_files: dirty_whole,
        replayed_capsules: replayed,
        replay_hits,
        replay_misses,
        all_capsules_prev: preserved_prev,
        store,
    }
}

#[derive(Default)]
struct MergedSlice {
    passed: u64,
    skipped: u64,
    reruns: u64,
    flaky: u64,
    cov: BTreeMap<String, BTreeSet<u32>>,
    branches: BTreeMap<String, BTreeSet<[i64; 2]>>,
    dyn_reach: BTreeMap<String, BTreeSet<String>>,
    collected: BTreeSet<String>,
    test_cases: Vec<Value>,
    phase_durs: Vec<Value>,
}

impl MergedSlice {
    fn absorb_capsule(&mut self, cap: &CapsuleRecord) {
        self.passed += cap.passed;
        self.skipped += cap.skipped;
        self.reruns += cap.reruns;
        self.flaky += cap.flaky;
        for (k, v) in &cap.cov_lines {
            self.cov
                .entry(k.clone())
                .or_default()
                .extend(v.iter().copied());
        }
        for (k, v) in &cap.branch_arcs {
            self.branches
                .entry(k.clone())
                .or_default()
                .extend(v.iter().copied());
        }
        for (k, v) in &cap.dyn_reach {
            self.dyn_reach
                .entry(k.clone())
                .or_default()
                .extend(v.iter().cloned());
        }
        self.test_cases.extend(cap.test_cases.iter().cloned());
        self.phase_durs.extend(cap.phase_durations.iter().cloned());
        self.collected
            .extend(cap.collected_test_files.iter().cloned());
        self.collected.insert(cap.test_file.clone());
    }

    fn absorb_response(&mut self, resp: &Value) {
        self.passed += resp["passed"].as_u64().unwrap_or(0);
        self.skipped += resp["skipped"].as_u64().unwrap_or(0);
        self.reruns += resp["reruns"].as_u64().unwrap_or(0);
        self.flaky += resp["flaky"].as_u64().unwrap_or(0);
        if let Some(obj) = resp["cov_file_lines"].as_object() {
            for (k, v) in obj {
                if let Some(arr) = v.as_array() {
                    self.cov
                        .entry(k.clone())
                        .or_default()
                        .extend(arr.iter().filter_map(|x| x.as_u64().map(|n| n as u32)));
                }
            }
        }
        if let Some(obj) = resp["branch_arcs"].as_object() {
            for (k, v) in obj {
                if let Some(arr) = v.as_array() {
                    for p in arr {
                        if let Some(pa) = p.as_array()
                            && pa.len() == 2
                            && let (Some(a), Some(b)) = (pa[0].as_i64(), pa[1].as_i64())
                        {
                            self.branches.entry(k.clone()).or_default().insert([a, b]);
                        }
                    }
                }
            }
        }
        if let Some(obj) = resp["dyn_reach"].as_object() {
            for (k, v) in obj {
                if let Some(arr) = v.as_array() {
                    self.dyn_reach
                        .entry(k.clone())
                        .or_default()
                        .extend(arr.iter().filter_map(|x| x.as_str().map(str::to_string)));
                }
            }
        }
        if let Some(arr) = resp["collected_test_files"].as_array() {
            self.collected
                .extend(arr.iter().filter_map(|x| x.as_str().map(str::to_string)));
        }
        if let Some(arr) = resp["test_cases"].as_array() {
            self.test_cases.extend(arr.iter().cloned());
        }
        if let Some(arr) = resp["phase_durations"].as_array() {
            self.phase_durs.extend(arr.iter().cloned());
        }
    }

    fn apply_into(self, target: &mut Value, failed: u64) {
        let cov_json: serde_json::Map<String, Value> = self
            .cov
            .into_iter()
            .map(|(k, v)| (k, json!(v.into_iter().collect::<Vec<_>>())))
            .collect();
        let lines_hit: u64 = cov_json
            .values()
            .filter_map(|v| v.as_array().map(|a| a.len() as u64))
            .sum();
        let br_json: serde_json::Map<String, Value> = self
            .branches
            .into_iter()
            .map(|(k, v)| (k, json!(v.into_iter().collect::<Vec<_>>())))
            .collect();
        let dyn_json: serde_json::Map<String, Value> = self
            .dyn_reach
            .into_iter()
            .map(|(k, v)| (k, json!(v.into_iter().collect::<Vec<_>>())))
            .collect();
        target["passed"] = json!(self.passed);
        target["skipped"] = json!(self.skipped);
        target["executed"] = json!(self.passed + failed + self.skipped);
        target["selected"] = json!(self.passed + failed + self.skipped);
        target["collected"] = json!(self.passed + failed + self.skipped);
        target["reruns"] = json!(self.reruns);
        target["flaky"] = json!(self.flaky);
        target["cov_files_hit"] = json!(cov_json.len());
        target["cov_lines_hit"] = json!(lines_hit);
        target["cov_file_lines"] = Value::Object(cov_json);
        target["branch_arcs"] = Value::Object(br_json);
        target["dyn_reach"] = Value::Object(dyn_json);
        target["test_cases"] = Value::Array(self.test_cases);
        target["phase_durations"] = Value::Array(self.phase_durs);
        target["collected_test_files"] = json!(self.collected.into_iter().collect::<Vec<_>>());
    }
}

pub fn synthesize_full_replay_response(plan: &ReplayPlan) -> Value {
    let mut merged = MergedSlice::default();
    for cap in &plan.replayed_capsules {
        merged.absorb_capsule(cap);
    }
    let mut resp = json!({
        "ok": true,
        "backend_used": "replay-cache",
        "workers_used": 1,
        "failed": 0,
        "failures": [],
        "probes": [],
        "snapshot_updates": [],
        "file_durations_ms": {},
        "plan_cache_hit": true,
        "timed_out": false,
        "maxfail_reached": false,
        "cleared_lastfailed": [],
        "hidden_durations": 0,
        "replay_hits": plan.replay_hits,
        "replay_misses": 0,
        "replay_full_hit": true,
    });
    merged.apply_into(&mut resp, 0);
    resp
}

fn merge_sorted_vec<T: Ord>(a: Vec<T>, b: Vec<T>) -> Vec<T> {
    a.into_iter()
        .chain(b)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn merge_sorted_map<T: Ord>(
    a: BTreeMap<String, Vec<T>>,
    b: BTreeMap<String, Vec<T>>,
) -> BTreeMap<String, Vec<T>> {
    let mut sets: BTreeMap<String, BTreeSet<T>> = BTreeMap::new();
    for (k, v) in a.into_iter().chain(b) {
        sets.entry(k).or_default().extend(v);
    }
    sets.into_iter()
        .map(|(k, v)| (k, v.into_iter().collect()))
        .collect()
}

pub fn merge_capsule_chunks(a: CapsuleRecord, b: CapsuleRecord) -> CapsuleRecord {
    let mut hermetic = a.hermetic && b.hermetic;
    let mut reads_map: BTreeMap<String, DataReadEntry> = BTreeMap::new();
    for entry in a.data_reads.into_iter().chain(b.data_reads) {
        if let Some(prev) = reads_map.get(&entry.rel_path) {
            if prev.blake3 != entry.blake3 {
                hermetic = false;
            }
        } else {
            reads_map.insert(entry.rel_path.clone(), entry);
        }
    }
    let mut bins_map: BTreeMap<String, UsedBinaryEntry> = BTreeMap::new();
    for entry in a.used_binaries.into_iter().chain(b.used_binaries) {
        if let Some(prev) = bins_map.get(&entry.path) {
            if prev.blake3 != entry.blake3 {
                hermetic = false;
            }
        } else {
            bins_map.insert(entry.path.clone(), entry);
        }
    }
    let (volatile_env, has_volatile_env) = match (a.has_volatile_env, b.has_volatile_env) {
        (true, true) if a.volatile_env == b.volatile_env => (a.volatile_env, true),
        (true, true) => {
            hermetic = false;
            (BTreeMap::new(), false)
        }
        (true, false) => (a.volatile_env, true),
        (false, true) => (b.volatile_env, true),
        (false, false) => (BTreeMap::new(), false),
    };
    let mut test_cases = a.test_cases;
    test_cases.extend(b.test_cases);
    let mut phase_durations = a.phase_durations;
    phase_durations.extend(b.phase_durations);
    CapsuleRecord {
        test_file: a.test_file,
        passed: a.passed + b.passed,
        failed: a.failed + b.failed,
        skipped: a.skipped + b.skipped,
        reruns: a.reruns + b.reruns,
        flaky: a.flaky + b.flaky,
        hermetic,
        touched_symbols: merge_sorted_vec(a.touched_symbols, b.touched_symbols),
        touched_modules: merge_sorted_vec(a.touched_modules, b.touched_modules),
        data_reads: reads_map.into_values().collect(),
        used_binaries: bins_map.into_values().collect(),
        volatile_env,
        has_volatile_env,
        cov_lines: merge_sorted_map(a.cov_lines, b.cov_lines),
        branch_arcs: merge_sorted_map(a.branch_arcs, b.branch_arcs),
        dyn_reach: merge_sorted_map(a.dyn_reach, b.dyn_reach),
        test_cases,
        cleared_lastfailed: merge_sorted_vec(a.cleared_lastfailed, b.cleared_lastfailed),
        phase_durations,
        duration_ms: a.duration_ms + b.duration_ms,
        collected_test_files: merge_sorted_vec(a.collected_test_files, b.collected_test_files),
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
    let mut col_syms: BTreeSet<(String, String)> = plan.collection_symbols.into_iter().collect();
    if let Some(arr) = resp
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
    let dirty_whole_set: BTreeSet<&str> =
        plan.dirty_whole_files.iter().map(String::as_str).collect();
    let current_volatile_env = capture_volatile_replay_env();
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
                    if !cap.has_volatile_env {
                        cap.volatile_env = current_volatile_env.clone();
                        cap.has_volatile_env = true;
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
        for (tf, cap) in incoming_by_file {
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
    store.version = 1;
    store.scopes.insert(
        plan.scope_key,
        ScopeEntry {
            config_hashes: plan.config_hashes,
            conftest_hashes: plan.conftest_hashes,
            collection_symbols: col_syms.into_iter().collect(),
            module_fps: plan.current_fps,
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
        || fingerprint::has_test_shard_flag(&cfg.extra_cli_args)
        || fingerprint::has_test_shard_flag(&settings.addopts_tokens)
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
    let allow_pure_binaries = fingerprint::read_replay_allow_pure_binaries(root);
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
