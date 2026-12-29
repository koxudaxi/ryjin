//! Per-slice merging helpers for `--replay-cache` (including mixed hermetic/non-hermetic files).

use super::{CapsuleRecord, DataReadEntry, UsedBinaryEntry};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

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

pub fn merge_capsule_chunks(a: CapsuleRecord, b: CapsuleRecord) -> CapsuleRecord {
    let mut hermetic = a.hermetic && b.hermetic;
    let is_partial_slice = a.is_partial_slice || b.is_partial_slice;
    let file_poisoned = a.file_poisoned || b.file_poisoned;
    let live_nodes = merge_sorted_vec(a.live_nodes, b.live_nodes);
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
        is_partial_slice,
        live_nodes,
        file_poisoned,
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
