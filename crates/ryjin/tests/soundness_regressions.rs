//! Regression tests covering all six PR #1 review findings and soundness invariants.

use ryjin::{affected, pure_opt};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempRepo {
    path: PathBuf,
    python: String,
    daemon_started: bool,
}

impl TempRepo {
    fn new(prefix: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("ryjin_reg_{prefix}_{}_{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        let python = std::env::var("RYJIN_TEST_PYTHON")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                let dcg_py = Path::new("/Users/koudai/dcg-remote/bench/.venv/bin/python");
                if dcg_py.exists() {
                    dcg_py.to_string_lossy().to_string()
                } else if cfg!(windows) {
                    "python".to_string()
                } else {
                    "python3".to_string()
                }
            });
        Self {
            path,
            python,
            daemon_started: false,
        }
    }

    fn write(&self, rel: &str, content: &str) {
        let p = self.path.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(p, content).unwrap();
    }

    fn bin() -> PathBuf {
        PathBuf::from(env!("CARGO_BIN_EXE_ryjin"))
    }

    fn run_ryjin(&self, args: &[&str]) -> std::process::Output {
        Command::new(Self::bin())
            .arg("--root")
            .arg(&self.path)
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .expect("failed to execute ryjin binary")
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        if self.daemon_started {
            let _ = Command::new(Self::bin())
                .arg("--root")
                .arg(&self.path)
                .args(["daemon", "stop", "--python", &self.python])
                .output();
        }
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn review_5056929044_forked_worker_abnormal_exit_fails() {
    let repo = TempRepo::new("worker_exit");
    repo.write(
        "tests/test_crash.py",
        "import os\n\ndef test_crash_child():\n    os._exit(7)\n",
    );
    let out = repo.run_ryjin(&[
        "run",
        "--backend",
        "fork",
        "--cold",
        "-n",
        "2",
        "--python",
        &repo.python,
    ]);
    assert!(
        !out.status.success(),
        "abnormal worker exit must fail: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}

#[test]
fn review_5056929049_warm_daemon_evicts_root_conftest_and_flat_modules() {
    let mut repo = TempRepo::new("freshness");
    repo.daemon_started = true;
    repo.write(
        "conftest.py",
        "import pytest\n\n@pytest.fixture\ndef val():\n    return 1\n",
    );
    repo.write("helper.py", "FACTOR = 1\n");
    repo.write(
        "tests/test_root_fresh.py",
        "import helper\n\ndef test_fresh(val):\n    assert val == 1\n    assert helper.FACTOR == 1\n",
    );

    let first = repo.run_ryjin(&[
        "run",
        "--backend",
        "fork",
        "-n",
        "1",
        "--llm",
        "--python",
        &repo.python,
    ]);
    assert!(
        first.status.success(),
        "initial run failed: stdout={} stderr={}",
        String::from_utf8_lossy(&first.stdout),
        String::from_utf8_lossy(&first.stderr),
    );

    // Edit root conftest.py and ensure the warm daemon invalidates cached plans immediately.
    std::thread::sleep(std::time::Duration::from_millis(20));
    repo.write(
        "conftest.py",
        "import pytest\n\n@pytest.fixture\ndef val():\n    return 999\n",
    );
    let second = repo.run_ryjin(&[
        "run",
        "--backend",
        "fork",
        "-n",
        "1",
        "--llm",
        "--python",
        &repo.python,
    ]);
    assert!(
        !second.status.success(),
        "root conftest edit must cause failure: stdout={} stderr={}",
        String::from_utf8_lossy(&second.stdout),
        String::from_utf8_lossy(&second.stderr),
    );

    // Restore conftest.py, mutate root-level helper.py, verify eviction as well.
    std::thread::sleep(std::time::Duration::from_millis(20));
    repo.write(
        "conftest.py",
        "import pytest\n\n@pytest.fixture\ndef val():\n    return 1\n",
    );
    repo.write("helper.py", "FACTOR = 42\n");
    let third = repo.run_ryjin(&[
        "run",
        "--backend",
        "fork",
        "-n",
        "1",
        "--llm",
        "--python",
        &repo.python,
    ]);
    assert!(
        !third.status.success(),
        "flat helper edit must cause failure: stdout={} stderr={}",
        String::from_utf8_lossy(&third.stdout),
        String::from_utf8_lossy(&third.stderr),
    );
}

#[test]
fn review_5056929052_session_fixture_preserved_across_scheduling_units() {
    let repo = TempRepo::new("session_fix");
    repo.write(
        "conftest.py",
        "import pytest\n\n_CALLS = 0\n\n@pytest.fixture(scope='session')\ndef once():\n    global _CALLS\n    _CALLS += 1\n    assert _CALLS == 1, f'session fixture ran {_CALLS} times'\n    return _CALLS\n",
    );
    repo.write(
        "tests/test_a.py",
        "def test_first(once):\n    assert once == 1\n",
    );
    repo.write(
        "tests/test_b.py",
        "def test_second(once):\n    assert once == 1\n",
    );

    for backend in ["fork", "subinterp"] {
        let out = repo.run_ryjin(&[
            "run",
            "--backend",
            backend,
            "--cold",
            "-n",
            "1",
            "--llm",
            "--python",
            &repo.python,
        ]);
        assert!(
            out.status.success(),
            "session fixture tore down early under {backend}: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        let text = String::from_utf8_lossy(&out.stdout);
        let summary: Value = text
            .lines()
            .rev()
            .find_map(|ln| serde_json::from_str::<Value>(ln).ok())
            .filter(|v| v["t"] == "summary")
            .expect("expected summary JSONL");
        assert_eq!(summary["passed"].as_u64(), Some(2));
        assert_eq!(summary["failed"].as_u64(), Some(0));
    }
}

#[test]
fn review_5056929060_rebound_type_checking_branch_is_not_erased() {
    let base = "TYPE_CHECKING = True\nif TYPE_CHECKING:\n    VALUE = 1\n";
    let changed = "TYPE_CHECKING = True\nif TYPE_CHECKING:\n    VALUE = 2\n";
    assert_ne!(
        pure_opt::semantic_hash_source(base).unwrap(),
        pure_opt::semantic_hash_source(changed).unwrap(),
        "rebound TYPE_CHECKING branch must remain semantically sensitive"
    );

    let aliased_mut = "import typing as t\nt = fake\nif t.TYPE_CHECKING:\n    VALUE = 1\n";
    let aliased_mut_2 = "import typing as t\nt = fake\nif t.TYPE_CHECKING:\n    VALUE = 2\n";
    assert_ne!(
        pure_opt::semantic_hash_source(aliased_mut).unwrap(),
        pure_opt::semantic_hash_source(aliased_mut_2).unwrap(),
        "rebound typing alias branch must remain semantically sensitive"
    );

    // Genuine immutable typing.TYPE_CHECKING sentinel may still be erased.
    let safe_a = "from typing import TYPE_CHECKING\nif TYPE_CHECKING:\n    import foo\nx = 1\n";
    let safe_b = "from typing import TYPE_CHECKING\nif TYPE_CHECKING:\n    import bar\nx = 1\n";
    assert_eq!(
        pure_opt::semantic_hash_source(safe_a).unwrap(),
        pure_opt::semantic_hash_source(safe_b).unwrap(),
    );

    // Structural block delimiter: moving a return inside an if must change hash.
    let outside = "def f(x):\n    if x:\n        y = 1\n    return y\n";
    let inside = "def f(x):\n    if x:\n        y = 1\n        return y\n";
    assert_ne!(
        pure_opt::semantic_hash_source(outside).unwrap(),
        pure_opt::semantic_hash_source(inside).unwrap(),
    );
}

#[test]
fn review_5056929067_flat_layout_package_indexed_by_affected() {
    let repo = TempRepo::new("flat_layout");
    repo.write("mypkg/__init__.py", "");
    repo.write("mypkg/service.py", "def compute(x):\n    return x + 1\n");
    repo.write(
        "tests/test_service.py",
        "from mypkg.service import compute\n\ndef test_compute():\n    assert compute(1) == 2\n",
    );
    repo.write(
        "tests/test_other.py",
        "def test_other():\n    assert True\n",
    );

    let aff = affected::compute_affected_tests(&repo.path, &[PathBuf::from("mypkg/service.py")])
        .expect("affected calculation must succeed");
    assert!(!aff.fallback_full_suite);
    assert_eq!(aff.affected_test_files, vec!["tests/test_service.py"]);
}

#[test]
fn review_5056929075_custom_logreport_hook_runs_standard_protocol() {
    let repo = TempRepo::new("logreport_hook");
    repo.write(
        "conftest.py",
        "from pathlib import Path\n\ndef pytest_runtest_logreport(report):\n    if report.when == 'call':\n        with open('hook_log.txt', 'a') as f:\n            f.write(report.nodeid + '\\n')\n",
    );
    repo.write(
        "tests/test_plain.py",
        "def test_fixture_free():\n    assert 2 + 2 == 4\n",
    );

    let out = repo.run_ryjin(&[
        "run",
        "--backend",
        "fork",
        "--cold",
        "-n",
        "1",
        "--python",
        &repo.python,
    ]);
    assert!(
        out.status.success(),
        "run failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let log = fs::read_to_string(repo.path.join("hook_log.txt"))
        .expect("custom pytest_runtest_logreport hook must execute");
    assert!(
        log.contains("test_fixture_free"),
        "expected hook invocation for test_fixture_free, got {log:?}"
    );
}

#[test]
fn filtered_run_does_not_certify_green_baseline() {
    let repo = TempRepo::new("filtered_green");
    repo.write("mypkg/__init__.py", "");
    repo.write("mypkg/mod.py", "VAL = 1\n");
    repo.write(
        "tests/test_mod.py",
        "from mypkg.mod import VAL\n\ndef test_ok():\n    assert True\n\ndef test_bad():\n    assert VAL == 999\n",
    );

    let filtered = repo.run_ryjin(&[
        "run",
        "--affected",
        "mypkg/mod.py",
        "-k",
        "test_ok",
        "--cold",
        "-n",
        "1",
        "--python",
        &repo.python,
    ]);
    assert!(filtered.status.success());

    let unfiltered = repo.run_ryjin(&[
        "run",
        "--affected",
        "mypkg/mod.py",
        "--cold",
        "-n",
        "1",
        "--python",
        &repo.python,
    ]);
    assert!(
        !unfiltered.status.success(),
        "filtered green run must not suppress subsequent unfiltered failure"
    );
}

#[test]
fn kleene_keyword_filter_preserves_parametrized_index() {
    let repo = TempRepo::new("kleene_param");
    repo.write(
        "tests/test_param.py",
        "import pytest\n\n@pytest.mark.parametrize('x', [10, 20])\ndef test_vals(x):\n    assert x > 0\n",
    );
    let out = repo.run_ryjin(&[
        "-k",
        "test_vals[10]",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--python",
        &repo.python,
    ]);
    assert!(out.status.success());
    let summary: Value = String::from_utf8_lossy(&out.stdout)
        .lines()
        .rev()
        .find_map(|ln| serde_json::from_str::<Value>(ln).ok())
        .filter(|v| v["t"] == "summary")
        .unwrap();
    assert_eq!(summary["passed"].as_u64(), Some(1));
}
