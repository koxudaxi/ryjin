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
    ModuleFp, ModuleLineRemap, SymbolFp, build_line_remap, fingerprint_module_source,
    fingerprint_module_source_with_profile,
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
        && cfg.inline_snapshot.is_none()
        && cfg.maxfail.is_none()
        && !cfg.paths.iter().any(|p| p.contains("::"))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DataReadEntry {
    pub rel_path: String,
    pub size: u64,
    pub mtime_ns: u128,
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
    targets: &[String],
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
    ] {
        h.update(s.as_bytes());
        h.update(b"\0");
    }
    let mut sorted_cov = cov_sources.to_vec();
    sorted_cov.sort();
    for list in [
        &sorted_cov,
        &cfg.ignores,
        &cfg.ignore_globs,
        &cfg.deselect,
        &cfg.extra_cli_args,
        &cfg.plugins,
        &cfg.override_ini,
        &cfg.warnings,
        &targets.to_vec(),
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
        .filter(|(k, _)| {
            !matches!(
                k.as_str(),
                "_" | "SHLVL" | "PWD" | "OLDPWD" | "RYJIN_RPC_TOKEN"
            )
        })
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

const BLAKE2B_IV: [u64; 8] = [
    0x6a09_e667_f3bc_c908,
    0xbb67_ae85_84ca_a73b,
    0x3c6e_f372_fe94_f82b,
    0xa54f_f53a_5f1d_36f1,
    0x510e_527f_ade6_82d1,
    0x9b05_688c_2b3e_6c1f,
    0x1f83_d9ab_fb41_bd6b,
    0x5be0_cd19_137e_2179,
];

const BLAKE2B_SIGMA: [[usize; 16]; 10] = [
    [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
    [14, 10, 4, 8, 9, 15, 13, 6, 1, 12, 0, 2, 11, 7, 5, 3],
    [11, 8, 12, 0, 5, 2, 15, 13, 10, 14, 3, 6, 7, 1, 9, 4],
    [7, 9, 3, 1, 13, 12, 11, 14, 2, 6, 5, 10, 4, 0, 15, 8],
    [9, 0, 5, 7, 2, 4, 10, 15, 14, 1, 11, 12, 6, 8, 3, 13],
    [2, 12, 6, 10, 0, 11, 8, 3, 4, 13, 7, 5, 15, 14, 1, 9],
    [12, 5, 1, 15, 14, 13, 4, 10, 0, 7, 6, 3, 9, 2, 8, 11],
    [13, 11, 7, 14, 12, 1, 3, 9, 5, 0, 15, 4, 8, 6, 2, 10],
    [6, 15, 14, 9, 11, 3, 0, 8, 12, 2, 13, 7, 1, 4, 10, 5],
    [10, 2, 8, 4, 7, 6, 1, 5, 15, 11, 9, 14, 3, 12, 13, 0],
];

fn blake2b_g(v: &mut [u64; 16], a: usize, b: usize, c: usize, d: usize, x: u64, y: u64) {
    v[a] = v[a].wrapping_add(v[b]).wrapping_add(x);
    v[d] = (v[d] ^ v[a]).rotate_right(32);
    v[c] = v[c].wrapping_add(v[d]);
    v[b] = (v[b] ^ v[c]).rotate_right(24);
    v[a] = v[a].wrapping_add(v[b]).wrapping_add(y);
    v[d] = (v[d] ^ v[a]).rotate_right(16);
    v[c] = v[c].wrapping_add(v[d]);
    v[b] = (v[b] ^ v[c]).rotate_right(63);
}

fn blake2b_compress(h: &mut [u64; 8], block: &[u8; 128], t: u128, last: bool) {
    let mut m = [0u64; 16];
    for (i, chunk) in block.as_chunks::<8>().0.iter().enumerate() {
        m[i] = u64::from_le_bytes(*chunk);
    }
    let mut v = [0u64; 16];
    v[..8].copy_from_slice(h);
    v[8..].copy_from_slice(&BLAKE2B_IV);
    v[12] ^= t as u64;
    v[13] ^= (t >> 64) as u64;
    if last {
        v[14] = !v[14];
    }
    for r in 0..12 {
        let s = &BLAKE2B_SIGMA[r % 10];
        blake2b_g(&mut v, 0, 4, 8, 12, m[s[0]], m[s[1]]);
        blake2b_g(&mut v, 1, 5, 9, 13, m[s[2]], m[s[3]]);
        blake2b_g(&mut v, 2, 6, 10, 14, m[s[4]], m[s[5]]);
        blake2b_g(&mut v, 3, 7, 11, 15, m[s[6]], m[s[7]]);
        blake2b_g(&mut v, 0, 5, 10, 15, m[s[8]], m[s[9]]);
        blake2b_g(&mut v, 1, 6, 11, 12, m[s[10]], m[s[11]]);
        blake2b_g(&mut v, 2, 7, 8, 13, m[s[12]], m[s[13]]);
        blake2b_g(&mut v, 3, 4, 9, 14, m[s[14]], m[s[15]]);
    }
    for i in 0..8 {
        h[i] ^= v[i] ^ v[i + 8];
    }
}

/// Compute unkeyed BLAKE2b-256 (32-byte digest) lowercase hex string.
pub fn blake2b_256_hex(data: &[u8]) -> String {
    let mut h = BLAKE2B_IV;
    h[0] ^= 0x0101_0020;
    let mut offset = 0usize;
    while offset + 128 < data.len() {
        let mut block = [0u8; 128];
        block.copy_from_slice(&data[offset..offset + 128]);
        offset += 128;
        blake2b_compress(&mut h, &block, offset as u128, false);
    }
    let mut last_block = [0u8; 128];
    let rem = &data[offset..];
    last_block[..rem.len()].copy_from_slice(rem);
    blake2b_compress(&mut h, &last_block, data.len() as u128, true);
    let mut out = String::with_capacity(64);
    for word in &h[..4] {
        for b in word.to_le_bytes() {
            use std::fmt::Write;
            let _ = write!(&mut out, "{b:02x}");
        }
    }
    out
}

fn verify_data_digest(bytes: &[u8], expected: &str) -> bool {
    if let Some(hex) = expected.strip_prefix("blake3:") {
        blake3::hash(bytes).to_hex().as_str() == hex
    } else if let Some(hex) = expected.strip_prefix("blake2b:") {
        blake2b_256_hex(bytes) == hex
    } else if expected.len() == 64 && expected.bytes().all(|b| b.is_ascii_hexdigit()) {
        blake3::hash(bytes).to_hex().as_str() == expected
    } else {
        false
    }
}

pub fn data_reads_fresh(root: &Path, reads: &[DataReadEntry]) -> bool {
    for entry in reads {
        let p = root.join(&entry.rel_path);
        let Ok(meta) = std::fs::metadata(&p) else {
            return false;
        };
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        if meta.len() == entry.size && mtime == entry.mtime_ns {
            continue;
        }
        let Ok(bytes) = std::fs::read(&p) else {
            return false;
        };
        if !verify_data_digest(&bytes, &entry.blake3) {
            return false;
        }
    }
    true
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

fn try_remap_capsule(
    root: &Path,
    cap: &CapsuleRecord,
    old_fps: &BTreeMap<String, ModuleFp>,
    new_fps: &BTreeMap<String, ModuleFp>,
    run_cov: bool,
    run_cov_branch: bool,
) -> Option<CapsuleRecord> {
    if !cap.hermetic || cap.failed > 0 {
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
    if !data_reads_fresh(root, &cap.data_reads) {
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
    candidates: &[String],
    store: ReplayStore,
) -> ReplayPlan {
    ReplayPlan {
        scope_key,
        run_cov,
        run_cov_branch,
        config_hashes,
        conftest_hashes,
        current_fps,
        collection_symbols: Vec::new(),
        dirty_test_files: candidates.to_vec(),
        replayed_capsules: Vec::new(),
        replay_hits: 0,
        replay_misses: candidates.len(),
        all_capsules_prev: BTreeMap::new(),
        store,
    }
}

pub fn prepare_replay_plan(
    root: &Path,
    scope_key: String,
    explicit_cfg: Option<&Path>,
    candidates: &[String],
    run_cov: bool,
    run_cov_branch: bool,
) -> ReplayPlan {
    let store = load_store(root);
    let config_hashes = fingerprint::hash_config_files(root, explicit_cfg);
    let (current_fps, conftest_hashes) = fingerprint::scan_repo_module_fps(root);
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
    let Some(scope) = store.scopes.get(&scope_key) else {
        return empty_plan(
            scope_key,
            run_cov,
            run_cov_branch,
            config_hashes,
            conftest_hashes,
            current_fps,
            candidates,
            store,
        );
    };
    if scope.config_hashes != config_hashes
        || !conftest_semantically_equal(
            &scope.conftest_hashes,
            &conftest_hashes,
            &scope.module_fps,
            &current_fps,
        )
    {
        return empty_plan(
            scope_key,
            run_cov,
            run_cov_branch,
            config_hashes,
            conftest_hashes,
            current_fps,
            candidates,
            store,
        );
    }
    let collection_dirty = scope.collection_symbols.iter().any(|(mrel, qn)| {
        let (Some(old_m), Some(new_m)) = (scope.module_fps.get(mrel), current_fps.get(mrel)) else {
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
        if qn == "<module>" {
            return false;
        }
        match (old_m.symbols.get(qn), new_m.symbols.get(qn)) {
            (Some(o), Some(n)) => o.body_fp != n.body_fp,
            _ => true,
        }
    });
    if collection_dirty {
        return empty_plan(
            scope_key,
            run_cov,
            run_cov_branch,
            config_hashes,
            conftest_hashes,
            current_fps,
            candidates,
            store,
        );
    }

    let mut dirty = Vec::new();
    let mut replayed = Vec::new();
    for tf in candidates {
        if let Some(cap) = scope.capsules.get(tf)
            && let Some(remapped) = try_remap_capsule(
                root,
                cap,
                &scope.module_fps,
                &current_fps,
                run_cov,
                run_cov_branch,
            )
        {
            replayed.push(remapped);
        } else {
            dirty.push(tf.clone());
        }
    }
    let replay_hits = replayed.len();
    let replay_misses = dirty.len();
    ReplayPlan {
        scope_key,
        run_cov,
        run_cov_branch,
        config_hashes,
        conftest_hashes,
        current_fps,
        collection_symbols: scope.collection_symbols.clone(),
        dirty_test_files: dirty,
        replayed_capsules: replayed,
        replay_hits,
        replay_misses,
        all_capsules_prev: scope.capsules.clone(),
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

pub fn merge_and_persist_replay_response(root: &Path, plan: ReplayPlan, resp: &mut Value) {
    let mut new_capsules = plan.all_capsules_prev;
    new_capsules.retain(|tf, _| plan.current_fps.contains_key(tf));
    for dt in &plan.dirty_test_files {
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
    if let Some(caps_val) = resp.get("replay_capsules").and_then(Value::as_array) {
        for cv in caps_val {
            if let Ok(cap) = serde_json::from_value::<CapsuleRecord>(cv.clone()) {
                new_capsules.insert(cap.test_file.clone(), cap);
            }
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
    if resp["timed_out"].as_bool().unwrap_or(false)
        || resp["collection_error"].as_bool().unwrap_or(false)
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
) -> Option<ReplayPlan> {
    if cfg.pyargs || !is_replay_enabled(cfg) || settings.doctest_active {
        return None;
    }
    let target_paths: Vec<PathBuf> = targets.iter().map(PathBuf::from).collect();
    let discovered = crate::collector::discover_candidate_files_with_config(
        root,
        &target_paths,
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
    if candidates.is_empty() {
        return None;
    }
    let dist_fp = crate::prefetch::compute_dist_info_fingerprint(root, cfg.python.as_deref());
    let scope_key = compute_scope_key(
        cfg,
        settings,
        resolved_py,
        dist_fp.as_deref(),
        cov_sources,
        cov_paths,
        emit_test_cases,
        targets,
    );
    Some(prepare_replay_plan(
        root,
        scope_key,
        cfg.config_file.as_deref(),
        &candidates,
        cfg.cov,
        cfg.cov_branch,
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
