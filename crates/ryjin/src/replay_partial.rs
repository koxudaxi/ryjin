//! Per-slice merging, directory-listing freshness, and diagnostics helpers for `--replay-cache`.

use super::{CapsuleRecord, DataReadEntry, ModuleFp, ReplayPlan, UsedBinaryEntry, fingerprint};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirReadEntry {
    pub rel_path: String,
    pub listing_hash: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CollectionReplayMeta {
    #[serde(default)]
    pub global_symbols: Vec<(String, String)>,
    #[serde(default)]
    pub per_file_symbols: BTreeMap<String, Vec<(String, String)>>,
    #[serde(default)]
    pub per_file_modules: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub global_data_reads: Vec<DataReadEntry>,
    #[serde(default)]
    pub global_dir_reads: Vec<DirReadEntry>,
    #[serde(default)]
    pub module_data_reads: BTreeMap<String, Vec<DataReadEntry>>,
    #[serde(default)]
    pub module_dir_reads: BTreeMap<String, Vec<DirReadEntry>>,
    #[serde(default)]
    pub global_env_keys: Vec<String>,
    #[serde(default)]
    pub global_env_all: bool,
    #[serde(default)]
    pub module_env_keys: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub module_env_all: Vec<String>,
    #[serde(default)]
    pub module_import_symbols: BTreeMap<String, Vec<(String, String)>>,
}

fn should_skip_dir_entry(name: &str) -> bool {
    matches!(
        name,
        ".git" | "__pycache__" | ".ryjin_cache" | ".pytest_cache" | ".mypy_cache" | ".ruff_cache"
    ) || name.starts_with(".coverage")
        || name.ends_with(".pyc")
        || name.ends_with(".pyo")
        || name.ends_with(".pyd")
        || name.ends_with(".ryjin_tmp")
}

/// Compute a canonical BLAKE2b-256 digest of a directory's visible entry names and unfollowed types.
/// Matches `python/ryjin/_replay_capsule.py::compute_dir_listing_hash` byte-for-byte.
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

pub fn verify_data_digest(bytes: &[u8], expected: &str) -> bool {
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

pub fn compute_dir_listing_hash(dir_path: &Path) -> String {
    let Ok(rd) = std::fs::read_dir(dir_path) else {
        return "missing".to_string();
    };
    let mut entries: Vec<(Vec<u8>, u8)> = Vec::new();
    for item in rd {
        let Ok(entry) = item else {
            return "missing".to_string();
        };
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if should_skip_dir_entry(&name_str) {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let kind = if ft.is_symlink() {
            b'L'
        } else if ft.is_dir() {
            b'D'
        } else if ft.is_file() {
            b'F'
        } else {
            b'O'
        };
        #[cfg(unix)]
        let name_bytes = {
            use std::os::unix::ffi::OsStrExt;
            name.as_os_str().as_bytes().to_vec()
        };
        #[cfg(not(unix))]
        let name_bytes = name.to_string_lossy().into_owned().into_bytes();
        entries.push((name_bytes, kind));
    }
    entries.sort();
    let mut buf = Vec::new();
    for (name_bytes, kind) in entries {
        buf.push(kind);
        buf.push(b':');
        buf.extend_from_slice(&name_bytes);
        buf.push(b'\n');
    }
    format!("dir_b2:{}", fingerprint::blake2b_256_hex(&buf))
}

pub fn dir_reads_fresh(root: &Path, dirs: &[DirReadEntry]) -> bool {
    let check_one = |entry: &DirReadEntry| {
        let path = if entry.rel_path.is_empty() || entry.rel_path == "." {
            root.to_path_buf()
        } else {
            root.join(&entry.rel_path)
        };
        compute_dir_listing_hash(&path) == entry.listing_hash
    };
    if dirs.len() >= 8 {
        use rayon::prelude::*;
        dirs.par_iter().all(check_one)
    } else {
        dirs.iter().all(check_one)
    }
}

pub(super) fn merge_data_reads(
    existing: Vec<DataReadEntry>,
    incoming: Vec<DataReadEntry>,
) -> Vec<DataReadEntry> {
    let mut map: BTreeMap<String, DataReadEntry> = BTreeMap::new();
    for e in existing.into_iter().chain(incoming) {
        if let Some(prev) = map.get(&e.rel_path) {
            if let Ok(merged) = merge_two_data_entries(prev, &e) {
                map.insert(e.rel_path.clone(), merged);
            } else {
                map.insert(e.rel_path.clone(), e);
            }
        } else {
            map.insert(e.rel_path.clone(), e);
        }
    }
    map.into_values().collect()
}

pub(super) fn merge_dir_reads(
    existing: Vec<DirReadEntry>,
    incoming: Vec<DirReadEntry>,
) -> Vec<DirReadEntry> {
    let mut map: BTreeMap<String, DirReadEntry> = BTreeMap::new();
    for e in existing.into_iter().chain(incoming) {
        map.insert(e.rel_path.clone(), e);
    }
    map.into_values().collect()
}

pub(super) fn build_replay_unreplayed_diagnostics(
    capsules: &BTreeMap<String, CapsuleRecord>,
    active_whole_files: &[String],
    fps: &BTreeMap<String, ModuleFp>,
    conftest_hashes: &BTreeMap<String, String>,
) -> Vec<Value> {
    let mut rows: Vec<(f64, Value)> = Vec::new();
    for tf in active_whole_files {
        let Some(cap) = capsules.get(tf) else {
            continue;
        };
        if cap.failed > 0 {
            continue;
        }
        let nondet_reason = fingerprint::explain_capsule_nondeterminism(
            &cap.test_file,
            &cap.touched_modules,
            &cap.touched_symbols,
            fps,
            fps,
            conftest_hashes,
        );
        let (mode, reasons): (&str, Vec<String>) = if !cap.hermetic {
            let mut r = cap.non_hermetic_reasons.clone();
            if r.is_empty() {
                r.push("non-hermetic side effect".to_string());
            }
            ("non_hermetic", r)
        } else if let Some(nr) = nondet_reason {
            ("nondeterministic", vec![nr])
        } else if cap.is_partial_slice && !cap.live_nodes.is_empty() {
            let mut r = cap.non_hermetic_reasons.clone();
            if r.is_empty() {
                r.push("excluded live items".to_string());
            }
            let mode = if cap.passed == 0 && cap.skipped == 0 {
                "non_hermetic"
            } else {
                "partial_live"
            };
            (mode, r)
        } else {
            continue;
        };
        rows.push((
            cap.duration_ms,
            json!({
                "test_file": tf,
                "mode": mode,
                "live_items": cap.live_nodes.len(),
                "duration_ms": (cap.duration_ms * 100.0).round() / 100.0,
                "reasons": reasons,
            }),
        ));
    }
    rows.sort_by(|a, b| b.0.total_cmp(&a.0));
    rows.into_iter().map(|(_, v)| v).collect()
}

pub fn emit_replay_diagnostics_stderr(resp: &Value) {
    #[cfg(unix)]
    if let Some(reasons) = resp.get("replay_nofork_reasons").and_then(Value::as_array) {
        let msgs: Vec<&str> = reasons.iter().filter_map(Value::as_str).collect();
        if !msgs.is_empty() {
            eprintln!(
                "ryjin: replay-cache: recorded without per-file fork ({})",
                msgs.join("; ")
            );
        }
    }
    let Some(arr) = resp.get("replay_unreplayed").and_then(Value::as_array) else {
        return;
    };
    if arr.is_empty() {
        return;
    }
    let mut not_cached = 0usize;
    let mut partial = 0usize;
    for entry in arr {
        if entry["mode"].as_str() == Some("partial_live") {
            partial += 1;
        } else {
            not_cached += 1;
        }
    }
    let mut parts = Vec::new();
    if not_cached > 0 {
        parts.push(format!("{not_cached} file(s) not cached"));
    }
    if partial > 0 {
        parts.push(format!("{partial} file(s) partially cached"));
    }
    eprintln!("ryjin: replay-cache: {}:", parts.join(", "));
    let explain_all = std::env::var("RYJIN_REPLAY_EXPLAIN_ALL")
        .ok()
        .is_some_and(|v| matches!(v.trim(), "1" | "true" | "yes" | "on"));
    let limit = if explain_all { arr.len() } else { 20 };
    for entry in arr.iter().take(limit) {
        let tf = entry["test_file"].as_str().unwrap_or("");
        let dur = entry["duration_ms"].as_f64().unwrap_or(0.0);
        let reasons: Vec<&str> = entry["reasons"]
            .as_array()
            .map(|ra| ra.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let reason_str = if reasons.is_empty() {
            "unknown reason".to_string()
        } else {
            reasons.join("; ")
        };
        if entry["mode"].as_str() == Some("partial_live") {
            let live_n = entry["live_items"].as_u64().unwrap_or(0);
            eprintln!("  - {tf} (partial: {live_n} live item(s), {dur:.1} ms): {reason_str}");
        } else {
            eprintln!("  - {tf} ({dur:.1} ms): {reason_str}");
        }
    }
    if arr.len() > limit {
        eprintln!(
            "  ... and {} more (set RYJIN_REPLAY_EXPLAIN_ALL=1 to list all)",
            arr.len() - limit
        );
    }
}

#[derive(Default)]
pub(super) struct MergedSlice {
    pub(super) passed: u64,
    pub(super) skipped: u64,
    pub(super) reruns: u64,
    pub(super) flaky: u64,
    pub(super) cov: BTreeMap<String, BTreeSet<u32>>,
    pub(super) branches: BTreeMap<String, BTreeSet<[i64; 2]>>,
    pub(super) dyn_reach: BTreeMap<String, BTreeSet<String>>,
    pub(super) collected: BTreeSet<String>,
    pub(super) test_cases: Vec<Value>,
    pub(super) phase_durs: Vec<Value>,
}

impl MergedSlice {
    pub(super) fn absorb_capsule(&mut self, cap: &CapsuleRecord) {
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

    pub(super) fn absorb_response(&mut self, resp: &Value) {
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

    pub(super) fn apply_into(self, target: &mut Value, failed: u64) {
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

pub(super) fn merge_sorted_vec<T: Ord>(a: Vec<T>, b: Vec<T>) -> Vec<T> {
    a.into_iter()
        .chain(b)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

pub(super) fn merge_sorted_map<T: Ord>(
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

pub(super) fn capsule_symbols_fresh(
    cap: &CapsuleRecord,
    eff_mods: &BTreeSet<String>,
    old_fps: &BTreeMap<String, ModuleFp>,
    new_fps: &BTreeMap<String, ModuleFp>,
    module_import_symbols: &BTreeMap<String, Vec<(String, String)>>,
) -> bool {
    let mut visited: BTreeSet<(String, String)> = BTreeSet::new();
    let mut work: Vec<(String, String)> = cap.touched_symbols.clone();
    for mrel in eff_mods {
        if let Some(syms) = module_import_symbols.get(mrel) {
            work.extend(syms.iter().cloned());
        }
        if let Some(syms) = cap.module_import_symbols.get(mrel) {
            work.extend(syms.iter().cloned());
        }
    }
    while let Some((mrel, qn)) = work.pop() {
        let qn = qn.strip_prefix("__code__:").unwrap_or(&qn);
        if qn.starts_with("line:") {
            continue;
        }
        let qn = qn.strip_prefix("extsig:").unwrap_or(qn);
        let qn = qn.strip_prefix("sig:").unwrap_or(qn).to_string();
        if qn.is_empty() {
            continue;
        }
        if !visited.insert((mrel.clone(), qn.clone())) {
            continue;
        }
        let (Some(old_m), Some(new_m)) = (old_fps.get(&mrel), new_fps.get(&mrel)) else {
            return false;
        };
        if let Some(callees) = old_m.stateful_symbol_callees.get(&qn) {
            work.extend(callees.iter().cloned());
        }
        if let Some(callees) = new_m.stateful_symbol_callees.get(&qn) {
            work.extend(callees.iter().cloned());
        }
        if old_m.file_hash == new_m.file_hash {
            continue;
        }
        if fingerprint::module_raw_source_active(old_m, &qn)
            || fingerprint::module_raw_source_active(new_m, &qn)
        {
            return false;
        }
        if old_m.is_top_level_covered_qualname(&qn) && new_m.is_top_level_covered_qualname(&qn) {
            continue;
        }
        let (Some(o_sym), Some(n_sym)) = (old_m.symbols.get(&qn), new_m.symbols.get(&qn)) else {
            return false;
        };
        if o_sym.body_fp != n_sym.body_fp {
            return false;
        }
    }
    true
}

fn merge_two_data_entries(
    prev: &DataReadEntry,
    entry: &DataReadEntry,
) -> Result<DataReadEntry, ()> {
    let pb = prev.blake3.as_str();
    let eb = entry.blake3.as_str();
    if let (Some(pm), Some(em)) = (prev.mode, entry.mode)
        && pm != em
    {
        return Err(());
    }
    let merged_mode = prev.mode.or(entry.mode);
    if (pb.starts_with("symlink:") || eb.starts_with("symlink:")) && pb != eb {
        return Err(());
    }
    if pb.starts_with("symlink:") {
        return Ok(DataReadEntry {
            mode: merged_mode,
            ..prev.clone()
        });
    }
    if (pb == "missing") != (eb == "missing") || (pb == "stat:dir") != (eb == "stat:dir") {
        return Err(());
    }
    if pb == "missing" {
        return Ok(DataReadEntry {
            mode: merged_mode,
            ..prev.clone()
        });
    }
    if pb == "stat:dir" {
        if prev.mtime_ns != 0 && entry.mtime_ns != 0 && prev.mtime_ns != entry.mtime_ns {
            return Err(());
        }
        let base = if prev.mtime_ns == 0 && entry.mtime_ns != 0 {
            entry.clone()
        } else {
            prev.clone()
        };
        return Ok(DataReadEntry {
            mode: merged_mode,
            ..base
        });
    }
    let p_is_stat = pb.starts_with("stat:file:");
    let e_is_stat = eb.starts_with("stat:file:");
    if p_is_stat != e_is_stat {
        if prev.size != entry.size
            || (prev.mtime_ns != 0 && entry.mtime_ns != 0 && prev.mtime_ns != entry.mtime_ns)
        {
            return Err(());
        }
        let base = if p_is_stat {
            entry.clone()
        } else {
            prev.clone()
        };
        return Ok(DataReadEntry {
            mode: merged_mode,
            ..base
        });
    }
    if p_is_stat && e_is_stat {
        if pb != eb
            || (prev.mtime_ns != 0 && entry.mtime_ns != 0 && prev.mtime_ns != entry.mtime_ns)
        {
            return Err(());
        }
        let base = if prev.mtime_ns == 0 && entry.mtime_ns != 0 {
            entry.clone()
        } else {
            prev.clone()
        };
        return Ok(DataReadEntry {
            mode: merged_mode,
            ..base
        });
    }
    if pb != eb {
        return Err(());
    }
    Ok(DataReadEntry {
        mode: merged_mode,
        ..entry.clone()
    })
}

pub fn merge_capsule_chunks(a: CapsuleRecord, b: CapsuleRecord) -> CapsuleRecord {
    let mut hermetic = a.hermetic && b.hermetic;
    let is_partial_slice = a.is_partial_slice || b.is_partial_slice;
    let mut file_poisoned = a.file_poisoned || b.file_poisoned;
    let live_nodes = merge_sorted_vec(a.live_nodes, b.live_nodes);
    let mut reasons = a.non_hermetic_reasons;
    for r in b.non_hermetic_reasons {
        if !reasons.contains(&r) && reasons.len() < 8 {
            reasons.push(r);
        }
    }
    let mut reads_map: BTreeMap<String, DataReadEntry> = BTreeMap::new();
    for entry in a.data_reads.into_iter().chain(b.data_reads) {
        if let Some(prev) = reads_map.get(&entry.rel_path) {
            match merge_two_data_entries(prev, &entry) {
                Ok(merged) => {
                    reads_map.insert(entry.rel_path.clone(), merged);
                }
                Err(()) => {
                    hermetic = false;
                    file_poisoned = true;
                }
            }
        } else {
            reads_map.insert(entry.rel_path.clone(), entry);
        }
    }
    let mut dirs_map: BTreeMap<String, DirReadEntry> = BTreeMap::new();
    for entry in a.dir_reads.into_iter().chain(b.dir_reads) {
        if let Some(prev) = dirs_map.get(&entry.rel_path) {
            if prev.listing_hash != entry.listing_hash {
                hermetic = false;
            }
        } else {
            dirs_map.insert(entry.rel_path.clone(), entry);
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
    let (all_env_hash, has_recorded_env, tracked_env_values) =
        match (a.has_recorded_env, b.has_recorded_env) {
            (true, true) if a.all_env_hash == b.all_env_hash => {
                let mut tv = a.tracked_env_values;
                for (k, v) in b.tracked_env_values {
                    tv.entry(k).or_insert(v);
                }
                (a.all_env_hash, true, tv)
            }
            (true, true) => {
                hermetic = false;
                (String::new(), false, BTreeMap::new())
            }
            (true, false) => (a.all_env_hash, true, a.tracked_env_values),
            (false, true) => (b.all_env_hash, true, b.tracked_env_values),
            (false, false) => (String::new(), false, BTreeMap::new()),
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
        is_partial_slice,
        live_nodes,
        file_poisoned,
        non_hermetic_reasons: reasons,
        touched_symbols: merge_sorted_vec(a.touched_symbols, b.touched_symbols),
        code_inspected_symbols: merge_sorted_vec(
            a.code_inspected_symbols,
            b.code_inspected_symbols,
        ),
        touched_modules: merge_sorted_vec(a.touched_modules, b.touched_modules),
        data_reads: reads_map.into_values().collect(),
        dir_reads: dirs_map.into_values().collect(),
        used_binaries: bins_map.into_values().collect(),
        runtime_env_keys: merge_sorted_vec(a.runtime_env_keys, b.runtime_env_keys),
        runtime_env_all: a.runtime_env_all || b.runtime_env_all,
        module_import_symbols: {
            let mut m = a.module_import_symbols;
            for (k, v) in b.module_import_symbols {
                let entry = m.entry(k).or_default();
                let mut s: BTreeSet<(String, String)> = entry.iter().cloned().collect();
                s.extend(v);
                *entry = s.into_iter().collect();
            }
            m
        },
        all_env_hash,
        has_recorded_env,
        tracked_env_values,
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

fn metadata_mtime_ns(meta: &std::fs::Metadata) -> i128 {
    meta.modified()
        .ok()
        .map(|t| match t.duration_since(std::time::UNIX_EPOCH) {
            Ok(d) => d.as_nanos() as i128,
            Err(e) => -(e.duration().as_nanos() as i128),
        })
        .unwrap_or(0)
}

fn mode_matches(meta: &std::fs::Metadata, expected_mode: Option<u32>) -> bool {
    let Some(exp) = expected_mode else {
        return true;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (meta.mode() & 0o7777) == exp
    }
    #[cfg(not(unix))]
    {
        let _ = (meta, exp);
        true
    }
}

fn file_entry_fresh_with_mode(
    p: &Path,
    size: u64,
    mtime_ns: i128,
    digest: &str,
    expected_mode: Option<u32>,
) -> bool {
    if let Some(expected_target) = digest.strip_prefix("symlink:") {
        return std::fs::read_link(p)
            .ok()
            .is_some_and(|t| t.to_string_lossy() == expected_target);
    }
    if digest == "missing" {
        return !p.exists();
    }
    if digest == "stat:dir" {
        return std::fs::metadata(p).is_ok_and(|m| {
            m.is_dir()
                && mode_matches(&m, expected_mode)
                && (mtime_ns == 0 || metadata_mtime_ns(&m) == mtime_ns)
        });
    }
    if let Some(sz_str) = digest.strip_prefix("stat:file:") {
        return sz_str.parse::<u64>().ok().is_some_and(|exp| {
            std::fs::metadata(p).is_ok_and(|m| {
                m.is_file()
                    && m.len() == exp
                    && mode_matches(&m, expected_mode)
                    && (mtime_ns == 0 || metadata_mtime_ns(&m) == mtime_ns)
            })
        });
    }
    let Ok(meta) = std::fs::metadata(p) else {
        return false;
    };
    if !mode_matches(&meta, expected_mode) {
        return false;
    }
    let mtime = metadata_mtime_ns(&meta);
    if meta.len() == size && mtime == mtime_ns {
        return true;
    }
    std::fs::read(p)
        .ok()
        .is_some_and(|bytes| verify_data_digest(&bytes, digest))
}

fn file_entry_fresh(p: &Path, size: u64, mtime_ns: i128, digest: &str) -> bool {
    file_entry_fresh_with_mode(p, size, mtime_ns, digest, None)
}

pub fn data_reads_fresh(root: &Path, reads: &[DataReadEntry]) -> bool {
    if reads.len() >= 16 {
        use rayon::prelude::*;
        reads.par_iter().all(|e| {
            file_entry_fresh_with_mode(
                &root.join(&e.rel_path),
                e.size,
                e.mtime_ns,
                &e.blake3,
                e.mode,
            )
        })
    } else {
        reads.iter().all(|e| {
            file_entry_fresh_with_mode(
                &root.join(&e.rel_path),
                e.size,
                e.mtime_ns,
                &e.blake3,
                e.mode,
            )
        })
    }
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
            && fingerprint::used_binary_fresh_portable(
                &entry.path,
                &base,
                entry.size,
                entry.mtime_ns,
                &entry.blake3,
                file_entry_fresh,
            )
    })
}

pub(super) fn expand_effective_modules(
    touched_modules: &[String],
    ancestors: &[&str],
    old_closures: &rustc_hash::FxHashMap<String, BTreeSet<String>>,
    new_closures: &rustc_hash::FxHashMap<String, BTreeSet<String>>,
) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for m in touched_modules
        .iter()
        .map(String::as_str)
        .chain(ancestors.iter().copied())
    {
        out.insert(m.to_string());
        if let Some(cl) = old_closures.get(m) {
            out.extend(cl.iter().cloned());
        }
        if let Some(cl) = new_closures.get(m) {
            out.extend(cl.iter().cloned());
        }
    }
    out
}

pub fn synthesize_full_replay_response(plan: &ReplayPlan) -> Value {
    let mut merged = MergedSlice::default();
    for (k, v) in &plan.collection_cov_lines {
        merged
            .cov
            .entry(k.clone())
            .or_default()
            .extend(v.iter().copied());
    }
    for (k, v) in &plan.collection_branch_arcs {
        merged
            .branches
            .entry(k.clone())
            .or_default()
            .extend(v.iter().copied());
    }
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

/// Read opt-in `[tool.ryjin.replay].allow_pure_binaries` from `pyproject.toml`,
/// normalized to sorted, deduplicated lowercase executable basenames.
pub fn read_replay_allow_pure_binaries(root: &Path) -> Vec<String> {
    let Ok(raw) = std::fs::read_to_string(root.join("pyproject.toml")) else {
        return Vec::new();
    };
    let Ok(doc) = toml::from_str::<toml::Value>(&raw) else {
        return Vec::new();
    };
    let Some(arr) = doc
        .get("tool")
        .and_then(|v| v.get("ryjin"))
        .and_then(|v| v.get("replay"))
        .and_then(|v| v.get("allow_pure_binaries"))
        .and_then(toml::Value::as_array)
    else {
        return Vec::new();
    };
    let mut out: Vec<String> = arr
        .iter()
        .filter_map(toml::Value::as_str)
        .map(|s| {
            let trimmed = s.trim();
            trimmed
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(trimmed)
                .trim()
                .to_ascii_lowercase()
        })
        .filter(|s| !s.is_empty())
        .collect();
    out.sort();
    out.dedup();
    out
}

pub(super) fn parse_u32_map(val: Option<&Value>) -> BTreeMap<String, Vec<u32>> {
    let mut out = BTreeMap::new();
    if let Some(obj) = val.and_then(Value::as_object) {
        for (k, v) in obj {
            if let Some(arr) = v.as_array() {
                let nums: Vec<u32> = arr
                    .iter()
                    .filter_map(|x| x.as_u64().and_then(|n| u32::try_from(n).ok()))
                    .collect();
                if !nums.is_empty() {
                    out.insert(k.clone(), nums);
                }
            }
        }
    }
    out
}

pub(super) fn parse_arc_map(val: Option<&Value>) -> BTreeMap<String, Vec<[i64; 2]>> {
    let mut out = BTreeMap::new();
    if let Some(obj) = val.and_then(Value::as_object) {
        for (k, v) in obj {
            if let Some(arr) = v.as_array() {
                let arcs: Vec<[i64; 2]> = arr
                    .iter()
                    .filter_map(|x| {
                        let pair = x.as_array()?;
                        if pair.len() == 2 {
                            Some([pair[0].as_i64()?, pair[1].as_i64()?])
                        } else {
                            None
                        }
                    })
                    .collect();
                if !arcs.is_empty() {
                    out.insert(k.clone(), arcs);
                }
            }
        }
    }
    out
}

pub(super) fn strip_test_part_args(args: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    let mut i = 0usize;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--test-part" {
            i += if i + 1 < args.len() { 2 } else { 1 };
            continue;
        }
        if arg.starts_with("--test-part=") {
            i += 1;
            continue;
        }
        out.push(args[i].clone());
        i += 1;
    }
    out
}

pub(super) fn has_test_shard_flag(tokens: &[String]) -> bool {
    tokens
        .iter()
        .any(|t| t == "--test-shard" || t.starts_with("--test-shard="))
}
