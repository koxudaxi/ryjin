//! Slowest `setup` / `call` / `teardown` phase duration formatting (`--durations` / `--durations-min`).

use serde::Serialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

pub fn durations_cache_path(root: &Path) -> PathBuf {
    root.join(".ryjin_cache").join("durations_v1.json")
}

pub fn save_unit_durations(root: &Path, updates: &BTreeMap<String, f64>) {
    if updates.is_empty() {
        return;
    }
    let dir = crate::cache_dir::ensure_ryjin_cache_dir(root);
    let path = dir.join("durations_v1.json");
    let mut merged: BTreeMap<String, f64> = std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    for (k, v) in updates {
        merged.insert(k.clone(), *v);
    }
    if let Ok(bytes) = serde_json::to_vec(&merged) {
        let _ = std::fs::write(path, bytes);
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PhaseDuration {
    pub duration_ms: f64,
    pub when: String,
    pub node_id: String,
}

#[derive(Debug, Clone, Default)]
pub struct DurationsReport {
    pub entries: Vec<PhaseDuration>,
    pub hidden: u64,
}

pub fn build_durations_report(resp: &Value, limit: usize, min_sec: f64) -> DurationsReport {
    let min_ms = min_sec.max(0.0) * 1000.0;
    let mut hidden = resp["hidden_durations"].as_u64().unwrap_or(0);
    let mut entries = Vec::new();
    if let Some(arr) = resp["phase_durations"].as_array() {
        for item in arr {
            let Some(parts) = item.as_array() else {
                continue;
            };
            if parts.len() < 3 {
                continue;
            }
            let Some(ms) = parts[0].as_f64() else {
                continue;
            };
            if ms < min_ms {
                hidden += 1;
                continue;
            }
            let when = parts[1].as_str().unwrap_or("call").to_string();
            let node_id = parts[2].as_str().unwrap_or("").to_string();
            entries.push(PhaseDuration {
                duration_ms: ms,
                when,
                node_id,
            });
        }
    }
    entries.sort_by(|a, b| {
        b.duration_ms
            .total_cmp(&a.duration_ms)
            .then_with(|| a.node_id.cmp(&b.node_id))
            .then_with(|| a.when.cmp(&b.when))
    });
    if limit > 0 && entries.len() > limit {
        entries.truncate(limit);
    }
    DurationsReport { entries, hidden }
}

pub fn format_durations_term(report: &DurationsReport, limit: usize, min_sec: f64) -> String {
    let mut out = String::new();
    if limit == 0 {
        out.push_str("=== slowest durations ===\n");
    } else {
        let _ = writeln!(out, "=== slowest {limit} durations ===");
    }
    for e in &report.entries {
        let _ = writeln!(
            out,
            "{:.2}s {:<8} {}",
            e.duration_ms / 1000.0,
            e.when,
            e.node_id
        );
    }
    if report.hidden > 0 {
        let _ = writeln!(
            out,
            "({} durations < {:.3}s hidden. Use --durations-min=0 to show them.)",
            report.hidden, min_sec
        );
    }
    out
}

pub fn attach_llm_durations(summary_obj: &mut Value, report: &DurationsReport) {
    let arr: Vec<Value> = report
        .entries
        .iter()
        .map(|e| {
            json!({
                "ms": (e.duration_ms * 100.0).round() / 100.0,
                "when": e.when,
                "id": e.node_id,
            })
        })
        .collect();
    summary_obj["durations"] = Value::Array(arr);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sorts_filters_and_formats_phase_durations() {
        let resp = json!({
            "phase_durations": [
                [12.5, "setup", "tests/a.py::test_1"],
                [42.0, "call", "tests/b.py::test_2"],
                [1.0, "teardown", "tests/a.py::test_1"],
                [25.0, "call", "tests/c.py::test_3"]
            ],
            "hidden_durations": 3
        });
        let rep = build_durations_report(&resp, 2, 0.005);
        assert_eq!(rep.entries.len(), 2);
        assert_eq!(rep.hidden, 4);
        assert_eq!(rep.entries[0].node_id, "tests/b.py::test_2");
        assert_eq!(rep.entries[1].node_id, "tests/c.py::test_3");

        let term = format_durations_term(&rep, 2, 0.005);
        assert!(term.contains("slowest 2 durations"));
        assert!(term.contains("0.04s call     tests/b.py::test_2"));
        assert!(term.contains("4 durations < 0.005s hidden"));

        let mut llm = json!({"t": "summary"});
        attach_llm_durations(&mut llm, &rep);
        assert_eq!(llm["durations"].as_array().unwrap().len(), 2);
        assert_eq!(llm["durations"][0]["when"], "call");
    }
}
