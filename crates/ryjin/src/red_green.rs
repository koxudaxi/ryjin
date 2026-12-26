//! Evaluation and compact JSONL formatting for TDD Red-Green verification (`--expect-red` and `--llm`).

use serde_json::{Value, json};

const BAD_RED_EXC_TYPES: &[&str] = &[
    "SyntaxError",
    "IndentationError",
    "TabError",
    "ImportError",
    "ModuleNotFoundError",
    "FixtureLookupError",
    "CollectError",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedOutcome {
    pub status: &'static str,
    pub exit_code: i32,
    pub hint: Option<&'static str>,
}

fn is_valid_tdd_missing_symbol(fail: &Value) -> bool {
    let stage = fail["stage"].as_str().unwrap_or("call");
    if !matches!(stage, "call" | "collect") {
        return false;
    }
    let exc_type = fail["exc_type"].as_str().unwrap_or("");
    let hit_project = fail["hit_project_code"].as_bool().unwrap_or(false);
    let first_party_missing = fail["first_party_missing_symbol"]
        .as_bool()
        .unwrap_or(false);
    let longrepr = fail["longrepr"].as_str().unwrap_or("");
    match exc_type {
        "ImportError" => {
            first_party_missing || (hit_project && longrepr.contains("cannot import name"))
        }
        "AttributeError" => first_party_missing || hit_project,
        _ => false,
    }
}

pub fn evaluate_red_status(
    passed: u64,
    failed: u64,
    failures: &[Value],
    timed_out: bool,
    snapshot_conflicts: usize,
) -> RedOutcome {
    let has_bad_failure = timed_out
        || snapshot_conflicts > 0
        || failures.iter().any(|f| {
            if is_valid_tdd_missing_symbol(f) {
                return false;
            }
            let stage = f["stage"].as_str().unwrap_or("call");
            let exc_type = f["exc_type"].as_str().unwrap_or("");
            let hit_project = f["hit_project_code"].as_bool().unwrap_or(false);
            stage != "call" || !hit_project || BAD_RED_EXC_TYPES.contains(&exc_type)
        });
    if has_bad_failure {
        return RedOutcome {
            status: "bad_red",
            exit_code: 1,
            hint: Some(
                "Test failed before reaching project code or due to a collect/setup/import/syntax error; fix the test first before editing implementation code.",
            ),
        };
    }
    if passed > 0 {
        return RedOutcome {
            status: "unexpected_green",
            exit_code: 1,
            hint: Some(
                "Target test(s) passed; rewrite the test to reproduce the missing behavior before editing implementation code.",
            ),
        };
    }
    if failed == 0 || failures.is_empty() {
        return RedOutcome {
            status: "bad_red",
            exit_code: 1,
            hint: Some(
                "No target test executed and failed; check the test target or selector before editing implementation code.",
            ),
        };
    }
    RedOutcome {
        status: "valid_red",
        exit_code: 0,
        hint: None,
    }
}

pub fn no_tests_red_outcome() -> RedOutcome {
    RedOutcome {
        status: "bad_red",
        exit_code: 1,
        hint: Some(
            "No target test executed and failed; check the test target or selector before editing implementation code.",
        ),
    }
}

pub fn exit_no_tests_expect_red(llm: bool, wall_ms: f64, extra: Option<(&str, u64)>) -> ! {
    let red = no_tests_red_outcome();
    if llm {
        let mut summary = json!({
            "t": "summary",
            "passed": 0,
            "failed": 0,
            "skipped": 0,
            "red_status": red.status,
            "red_hint": red.hint,
            "wall_ms": (wall_ms * 100.0).round() / 100.0,
        });
        if let Some((k, v)) = extra {
            summary[k] = json!(v);
        }
        println!("{summary}");
    } else {
        eprintln!(
            "ryjin --expect-red: {} ({})",
            red.status,
            red.hint.unwrap_or("")
        );
    }
    std::process::exit(red.exit_code);
}

pub fn build_llm_fail_event(fail: &Value) -> Value {
    let mut ev = json!({
        "t": "fail",
        "id": fail["node_id"],
        "stage": fail["stage"].as_str().unwrap_or("call"),
        "exc_type": fail["exc_type"].as_str().unwrap_or("Exception"),
        "hit_project_code": fail["hit_project_code"].as_bool().unwrap_or(false),
        "msg": fail["longrepr"],
    });
    if let Some(loc) = fail.get("locals")
        && !loc.is_null()
    {
        ev["locals"] = loc.clone();
    }
    let fail_reruns = fail["reruns"].as_u64().unwrap_or(0);
    if fail_reruns > 0 {
        ev["reruns"] = json!(fail_reruns);
    }
    ev
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_failure() -> Value {
        json!({
            "node_id": "tests/test_app.py::test_feature",
            "stage": "call",
            "exc_type": "AssertionError",
            "hit_project_code": true,
            "longrepr": "assert 1 == 2",
        })
    }

    #[test]
    fn valid_red_exits_zero_when_all_failures_reach_project_code() {
        let out = evaluate_red_status(0, 1, &[valid_failure()], false, 0);
        assert_eq!(out.status, "valid_red");
        assert_eq!(out.exit_code, 0);
        assert!(out.hint.is_none());
    }

    #[test]
    fn unexpected_green_exits_one_when_target_passes() {
        let out = evaluate_red_status(1, 0, &[], false, 0);
        assert_eq!(out.status, "unexpected_green");
        assert_eq!(out.exit_code, 1);
        assert!(out.hint.is_some());

        let mixed = evaluate_red_status(1, 1, &[valid_failure()], false, 0);
        assert_eq!(mixed.status, "unexpected_green");
        assert_eq!(mixed.exit_code, 1);
    }

    #[test]
    fn bad_red_rejects_collect_setup_import_syntax_and_unreached_failures() {
        for bad in [
            json!({"stage": "collect", "exc_type": "ImportError", "hit_project_code": false}),
            json!({"stage": "collect", "exc_type": "SyntaxError", "hit_project_code": false}),
            json!({"stage": "setup", "exc_type": "FixtureLookupError", "hit_project_code": false}),
            json!({"stage": "teardown", "exc_type": "RuntimeError", "hit_project_code": true}),
            json!({"stage": "call", "exc_type": "ModuleNotFoundError", "hit_project_code": true}),
            json!({"stage": "call", "exc_type": "AssertionError", "hit_project_code": false}),
            json!({"stage": "call", "exc_type": "AssertionError"}),
        ] {
            let out = evaluate_red_status(0, 1, &[bad], false, 0);
            assert_eq!(out.status, "bad_red");
            assert_eq!(out.exit_code, 1);
            assert!(out.hint.is_some());
        }
        assert_eq!(evaluate_red_status(0, 0, &[], false, 0).status, "bad_red");
        assert_eq!(
            evaluate_red_status(0, 1, &[valid_failure()], true, 0).status,
            "bad_red"
        );
        assert_eq!(
            evaluate_red_status(0, 1, &[valid_failure()], false, 1).status,
            "bad_red"
        );
    }

    #[test]
    fn build_llm_fail_event_includes_stage_exc_type_project_hit_and_optional_fields() {
        let mut fail = valid_failure();
        fail["locals"] = json!({"x": {"type": "int", "value": "1"}});
        fail["reruns"] = json!(2);
        let ev = build_llm_fail_event(&fail);
        assert_eq!(ev["t"], "fail");
        assert_eq!(ev["id"], "tests/test_app.py::test_feature");
        assert_eq!(ev["stage"], "call");
        assert_eq!(ev["exc_type"], "AssertionError");
        assert_eq!(ev["hit_project_code"], true);
        assert_eq!(ev["locals"]["x"]["value"], "1");
        assert_eq!(ev["reruns"], 2);
    }
}
