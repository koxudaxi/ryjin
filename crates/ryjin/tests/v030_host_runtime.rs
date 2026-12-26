//! Integration tests for ryjin v0.3.0 Python host runtime invariants:
//! direct-call return warnings and filterwarnings, pre-collection import coverage,
//! branch arcs, settrace fallback and post-line probes, PEP 734 capture/capfd routing,
//! single-use pool and POSIX CoW fork isolation, caller env diff, manifest/data-file/lockfile
//! freshness, workerinput/loadscope/dist=no, native timeout on direct-call, word-boundary
//! and full-text secret redaction, first-party missing-symbol metadata, pytest-benchmark
//! loading rules, BLAS thread capping, CUDA spawn fallback, and Starlette TestClient fast-path.

use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempRepo {
    path: PathBuf,
    python: String,
    stop_daemon: bool,
}

impl TempRepo {
    fn new(prefix: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "ryjin_v030_hr_{prefix}_{}_{id}",
            std::process::id()
        ));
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
            stop_daemon: false,
        }
    }

    fn write(&self, rel: &str, contents: &str) {
        let full = self.path.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(full, contents).unwrap();
    }

    fn run(&self, args: &[&str]) -> std::process::Output {
        self.run_with_env(args, &[])
    }

    fn run_with_env(&self, args: &[&str], envs: &[(&str, &str)]) -> std::process::Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ryjin"));
        cmd.arg("--root")
            .arg(&self.path)
            .args(args)
            .current_dir(&self.path)
            .stdin(Stdio::null());
        for (k, v) in envs {
            cmd.env(k, v);
        }
        cmd.output().expect("failed to execute ryjin")
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        if self.stop_daemon {
            let _ = Command::new(env!("CARGO_BIN_EXE_ryjin"))
                .arg("--root")
                .arg(&self.path)
                .args(["daemon", "stop", "--python", &self.python])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn parse_jsonl(stdout: &[u8]) -> Vec<Value> {
    String::from_utf8_lossy(stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect()
}

fn parse_summary(stdout: &[u8]) -> Value {
    parse_jsonl(stdout)
        .into_iter()
        .rev()
        .find(|v| v["t"] == "summary")
        .unwrap_or_else(|| {
            panic!(
                "no summary JSONL line in stdout:\n{}",
                String::from_utf8_lossy(stdout)
            )
        })
}

fn is_python_314_or_newer(python: &str) -> bool {
    Command::new(python)
        .args([
            "-c",
            "import sys; raise SystemExit(0 if sys.version_info >= (3, 14) else 1)",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn has_module(python: &str, mod_name: &str) -> bool {
    Command::new(python)
        .args(["-c", &format!("import {mod_name}")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn run_cold_host_rpc(repo: &TempRepo, req: &Value, extra_env: &[(&str, &str)]) -> Value {
    let host_py = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/zygote_host.py");
    let resp_path = repo.path.join(".ryjin_rpc_resp.json");
    let _ = fs::remove_file(&resp_path);
    let mut cmd = Command::new(&repo.python);
    cmd.arg(&host_py)
        .arg("--cold")
        .arg(&repo.path)
        .arg(&resp_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().expect("failed to spawn zygote_host --cold");
    {
        use std::io::Write;
        let stdin = child.stdin.as_mut().unwrap();
        stdin
            .write_all(serde_json::to_string(req).unwrap().as_bytes())
            .unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert!(
        resp_path.is_file(),
        "cold host did not write resp: status={} stderr={}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    let raw = fs::read_to_string(&resp_path).unwrap();
    let _ = fs::remove_file(&resp_path);
    serde_json::from_str(&raw).unwrap()
}

#[test]
fn direct_call_return_not_none_filterwarnings_and_compat_guard() {
    let repo = TempRepo::new("direct_return_warn");
    repo.write("pytest.ini", "[pytest]\nfilterwarnings =\n    error\n");
    repo.write(
        "tests/test_ret.py",
        r#"
import pytest

def test_direct_return_false():
    return False

@pytest.mark.parametrize("x", [1, 2])
def test_sym_return_value(x):
    return x

@pytest.mark.filterwarnings("ignore::pytest.PytestReturnNotNoneWarning")
def test_item_mark_ignores_warning():
    return False
"#,
    );

    let out = repo.run_with_env(
        &["--cold", "-n", "1", "--llm", "--python", &repo.python],
        &[("PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1")],
    );
    assert!(
        !out.status.success(),
        "expected exit 1 under filterwarnings = error, stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let evs = parse_jsonl(&out.stdout);
    let sum = parse_summary(&out.stdout);
    assert_eq!(
        sum["passed"].as_u64(),
        Some(1),
        "item-level ignore mark should pass: {sum}"
    );
    assert_eq!(
        sum["failed"].as_u64(),
        Some(3),
        "1 direct + 2 symbolic returns must fail: {sum}"
    );
    let fails: Vec<&Value> = evs.iter().filter(|e| e["t"] == "fail").collect();
    assert_eq!(fails.len(), 3, "fails={fails:?}");
    for f in &fails {
        assert_eq!(
            f["exc_type"].as_str(),
            Some("PytestReturnNotNoneWarning"),
            "unexpected fail: {f}"
        );
    }

    // Verify `_check_pytest_direct_compat` degrades gracefully and emits a 1-line warning once.
    let host_py = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/zygote_host.py");
    let compat_probe = Command::new(&repo.python)
        .args([
            "-c",
            r#"
import importlib.util, io, sys, types
from pathlib import Path
import _pytest.python as _pp

spec = importlib.util.spec_from_file_location("zygote_host_probe", sys.argv[1])
zh = importlib.util.module_from_spec(spec)
spec.loader.exec_module(zh)

assert zh._check_pytest_direct_compat() is True
orig_im = _pp.IdMaker
delattr(_pp, "IdMaker")
buf = io.StringIO()
orig_err = sys.__stderr__
sys.__stderr__ = buf
try:
    assert zh._check_pytest_direct_compat() is False
    assert zh._check_pytest_direct_compat() is False
finally:
    sys.__stderr__ = orig_err
    _pp.IdMaker = orig_im

lines = [ln for ln in buf.getvalue().splitlines() if ln.strip()]
assert len(lines) == 1, f"expected 1-line warning emitted once, got: {lines}"
assert "IdMaker" in lines[0], lines[0]
"#,
            &host_py.to_string_lossy(),
        ])
        .output()
        .unwrap();
    assert!(
        compat_probe.status.success(),
        "compat probe failed: stdout={} stderr={}",
        String::from_utf8_lossy(&compat_probe.stdout),
        String::from_utf8_lossy(&compat_probe.stderr)
    );
}

#[test]
fn import_time_coverage_branch_arcs_and_settrace_post_line_probe() {
    let mut repo = TempRepo::new("import_cov_branch_probe");
    repo.stop_daemon = true;
    repo.write("pkg/__init__.py", "");
    repo.write(
        "pkg/calc.py",
        r#"BASE_OFFSET = 10
if BASE_OFFSET > 5:
    MODE = "high"
else:
    MODE = "low"

def compute(x):
    step = x + BASE_OFFSET
    if step > 12:
        res = step * 2
    else:
        res = step + 1
    return res
"#,
    );
    repo.write(
        "tests/test_calc.py",
        r#"from pkg.calc import MODE, compute

def test_compute():
    assert MODE == "high"
    assert compute(5) == 30
"#,
    );

    // 1. Cold RPC with cov_branch=true verifies import-time lines (lines 1-3, 7) + branch arcs.
    let cold_resp = run_cold_host_rpc(
        &repo,
        &json!({
            "cmd": "run",
            "targets": ["tests/test_calc.py"],
            "workers": 1,
            "cov": true,
            "cov_branch": true,
            "cov_sources": ["pkg"],
            "backend": "fork",
        }),
        &[("PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1")],
    );
    assert_eq!(cold_resp["ok"].as_bool(), Some(true), "{cold_resp}");
    assert_eq!(cold_resp["passed"].as_u64(), Some(1), "{cold_resp}");
    let cold_lines: Vec<u64> = cold_resp["cov_file_lines"]["pkg/calc.py"]
        .as_array()
        .expect("missing pkg/calc.py cov_file_lines")
        .iter()
        .filter_map(Value::as_u64)
        .collect();
    assert!(
        cold_lines.contains(&1)
            && cold_lines.contains(&2)
            && cold_lines.contains(&3)
            && cold_lines.contains(&7),
        "expected import-time lines [1,2,3,7] in cold cov, got: {cold_lines:?}"
    );
    let cold_arcs: Vec<Vec<u64>> = cold_resp["branch_arcs"]["pkg/calc.py"]
        .as_array()
        .expect("missing pkg/calc.py branch_arcs")
        .iter()
        .map(|a| {
            a.as_array()
                .unwrap()
                .iter()
                .map(|n| n.as_u64().unwrap())
                .collect()
        })
        .collect();
    assert!(
        cold_arcs.contains(&vec![2, 3]) && cold_arcs.contains(&vec![9, 10]),
        "expected import branch [2,3] and runtime branch [9,10], got: {cold_arcs:?}"
    );

    // 2. Repeated Warm runs (first without cov, then cov=true twice) preserve import-time coverage.
    let r_nocov = repo.run_with_env(
        &["-n", "1", "--llm", "--python", &repo.python],
        &[("PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1")],
    );
    assert!(r_nocov.status.success());

    let cov_json_1 = repo.path.join("warm_cov_1.json");
    let r_cov1 = repo.run_with_env(
        &[
            "-n",
            "1",
            "--cov=pkg",
            &format!("--cov-report=json:{}", cov_json_1.display()),
            "--llm",
            "--python",
            &repo.python,
        ],
        &[("PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1")],
    );
    assert!(
        r_cov1.status.success(),
        "{}",
        String::from_utf8_lossy(&r_cov1.stderr)
    );
    let cov1: Value = serde_json::from_slice(&fs::read(&cov_json_1).unwrap()).unwrap();
    let exec1: Vec<u64> = cov1["files"]["pkg/calc.py"]["executed_lines"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_u64)
        .collect();
    assert!(
        exec1.contains(&1) && exec1.contains(&3),
        "first warm cov run after non-cov run must include import-time lines: {exec1:?}"
    );

    let cov_json_2 = repo.path.join("warm_cov_2.json");
    let r_cov2 = repo.run_with_env(
        &[
            "-n",
            "1",
            "--cov=pkg",
            &format!("--cov-report=json:{}", cov_json_2.display()),
            "--llm",
            "--python",
            &repo.python,
        ],
        &[("PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1")],
    );
    assert!(r_cov2.status.success());
    let cov2: Value = serde_json::from_slice(&fs::read(&cov_json_2).unwrap()).unwrap();
    let exec2: Vec<u64> = cov2["files"]["pkg/calc.py"]["executed_lines"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_u64)
        .collect();
    assert!(
        exec2.contains(&1) && exec2.contains(&3),
        "repeated warm cov run must union cached import-time lines: {exec2:?}"
    );

    // 3. RYJIN_FORCE_SETTRACE=1 verifies settrace cov + branch_arcs + post-execution --probe locals!
    let probe_target = format!("{}:8", repo.path.join("pkg/calc.py").display());
    let st_resp = run_cold_host_rpc(
        &repo,
        &json!({
            "cmd": "run",
            "targets": ["tests/test_calc.py"],
            "workers": 1,
            "cov": true,
            "cov_branch": true,
            "cov_sources": ["pkg"],
            "probes": [probe_target],
            "probe_vars": ["x", "step"],
            "max_hits": 1,
            "backend": "fork",
        }),
        &[
            ("PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1"),
            ("RYJIN_FORCE_SETTRACE", "1"),
        ],
    );
    assert_eq!(st_resp["ok"].as_bool(), Some(true), "{st_resp}");
    let st_lines: Vec<u64> = st_resp["cov_file_lines"]["pkg/calc.py"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_u64)
        .collect();
    assert!(
        st_lines.contains(&8) && st_lines.contains(&10),
        "settrace lines: {st_lines:?}"
    );
    let st_arcs: Vec<Vec<u64>> = st_resp["branch_arcs"]["pkg/calc.py"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| {
            a.as_array()
                .unwrap()
                .iter()
                .map(|n| n.as_u64().unwrap())
                .collect()
        })
        .collect();
    assert!(
        st_arcs.contains(&vec![9, 10]),
        "settrace must record (prev_line, line) branch arcs: {st_arcs:?}"
    );
    let probes = st_resp["probes"].as_array().unwrap();
    assert_eq!(probes.len(), 1, "expected 1 probe hit: {probes:?}");
    assert_eq!(
        probes[0]["at"].as_str(),
        Some("pkg/calc.py:8"),
        "probe at: {:?}",
        probes[0]
    );
    assert_eq!(
        probes[0]["locals"]["step"]["value"].as_str(),
        Some("15"),
        "settrace probe must capture POST-execution value of line 8 (`step = x + BASE_OFFSET`): {:?}",
        probes[0]
    );
}

#[test]
fn pep734_capture_sys_capfd_fallback_and_warm_lru_cache_isolation() {
    if is_python_314_or_newer(&TempRepo::new("probe_py").python) {
        // 1. capsys runs cleanly on pep734-subinterp with --capture=sys.
        let cap_repo = TempRepo::new("pep734_capsys");
        cap_repo.write(
            "tests/test_capsys.py",
            "def test_sys_cap(capsys):\n    print('hello-subinterp')\n    assert capsys.readouterr().out.strip() == 'hello-subinterp'\n",
        );
        let cap_out = cap_repo.run_with_env(
            &[
                "--cold",
                "-n",
                "1",
                "--backend",
                "subinterp",
                "--llm",
                "--python",
                &cap_repo.python,
            ],
            &[("PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1")],
        );
        assert!(
            cap_out.status.success(),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&cap_out.stdout),
            String::from_utf8_lossy(&cap_out.stderr)
        );
        let cap_sum = parse_summary(&cap_out.stdout);
        assert_eq!(cap_sum["backend"].as_str(), Some("pep734-subinterp"));
        assert_eq!(cap_sum["passed"].as_u64(), Some(1));

        // 2. capfd routes cleanly out of pep734-subinterp to cow-fork fallback.
        let fd_repo = TempRepo::new("pep734_capfd");
        fd_repo.write(
            "tests/test_capfd.py",
            "import os\ndef test_fd_cap(capfd):\n    os.write(1, b'raw-fd-line\\n')\n    assert 'raw-fd-line' in capfd.readouterr().out\n",
        );
        let fd_out = fd_repo.run_with_env(
            &[
                "--cold",
                "-n",
                "1",
                "--backend",
                "subinterp",
                "--llm",
                "--python",
                &fd_repo.python,
            ],
            &[("PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1")],
        );
        assert!(
            fd_out.status.success(),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&fd_out.stdout),
            String::from_utf8_lossy(&fd_out.stderr)
        );
        let fd_sum = parse_summary(&fd_out.stdout);
        assert_ne!(
            fd_sum["backend"].as_str(),
            Some("pep734-subinterp"),
            "capfd must fall back from subinterp: {fd_sum}"
        );
        assert_eq!(fd_sum["passed"].as_u64(), Some(1));
    }

    // 3. Warm @lru_cache isolation across repeated Warm runs (both auto CoW fork and explicit subinterp).
    let mut backends = vec!["auto"];
    if is_python_314_or_newer(&TempRepo::new("probe_py2").python) {
        backends.push("subinterp");
    }
    for backend in backends {
        let mut lru_repo = TempRepo::new(&format!("warm_lru_{backend}"));
        lru_repo.stop_daemon = true;
        lru_repo.write(
            "tests/test_lru.py",
            r#"
from functools import lru_cache

@lru_cache(maxsize=None)
def cached_counter(k):
    return k * 10

def test_lru_starts_cold():
    assert cached_counter.cache_info().currsize == 0
    assert cached_counter(3) == 30
    assert cached_counter.cache_info().currsize == 1
"#,
        );
        for run_idx in 1..=2 {
            let out = lru_repo.run_with_env(
                &[
                    "-n",
                    "1",
                    "--backend",
                    backend,
                    "--llm",
                    "--python",
                    &lru_repo.python,
                ],
                &[("PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1")],
            );
            assert!(
                out.status.success(),
                "backend={backend} run={run_idx} leaked lru_cache: stdout={} stderr={}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            let sum = parse_summary(&out.stdout);
            assert_eq!(sum["passed"].as_u64(), Some(1));
            #[cfg(unix)]
            if backend == "auto" {
                assert_eq!(
                    sum["backend"].as_str(),
                    Some("cow-fork"),
                    "POSIX auto mode should use cow-fork: {sum}"
                );
            }
        }
    }
}

#[test]
fn warm_manifest_nested_env_pkg_collection_json_caller_env_and_restart() {
    let mut repo = TempRepo::new("warm_freshness");
    repo.stop_daemon = true;
    repo.write("pkg/__init__.py", "");
    repo.write("pkg/env/__init__.py", "");
    repo.write("pkg/env/mod.py", "VAL = 1\n");
    repo.write("pkg/build/__init__.py", "");
    repo.write("pkg/build/x.py", "X = 10\n");
    repo.write("cases.json", "[1, 2]\n");
    repo.write("uv.lock", "version = 1\n");
    repo.write(
        "tests/test_fresh.py",
        r#"
import json
from pathlib import Path
import pytest
from pkg.env.mod import VAL
from pkg.build.x import X

CASES = json.loads((Path(__file__).resolve().parent.parent / "cases.json").read_text())

@pytest.mark.parametrize("v", CASES)
def test_case(v):
    assert v >= 1
    assert VAL == 1
    assert X == 10
"#,
    );

    let r1 = repo.run_with_env(
        &["-n", "1", "--llm", "--python", &repo.python],
        &[("PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1")],
    );
    assert!(
        r1.status.success(),
        "{}",
        String::from_utf8_lossy(&r1.stdout)
    );
    assert_eq!(parse_summary(&r1.stdout)["passed"].as_u64(), Some(2));

    // 1. Edit nested `pkg/env/mod.py` -> Warm daemon must track and evict it!
    std::thread::sleep(Duration::from_millis(25));
    repo.write("pkg/env/mod.py", "VAL = 2\n");
    let r2 = repo.run_with_env(
        &["-n", "1", "--llm", "--python", &repo.python],
        &[("PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1")],
    );
    assert!(
        !r2.status.success(),
        "edit to pkg/env/mod.py must be detected by Warm daemon: {}",
        String::from_utf8_lossy(&r2.stdout)
    );
    repo.write("pkg/env/mod.py", "VAL = 1\n");
    let r2b = repo.run_with_env(
        &["-n", "1", "--llm", "--python", &repo.python],
        &[("PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1")],
    );
    assert!(r2b.status.success());

    // 2. Edit collection-read `cases.json` without editing any `.py` file -> must invalidate plan!
    std::thread::sleep(Duration::from_millis(25));
    repo.write("cases.json", "[1, 2, 3]\n");
    let r3 = repo.run_with_env(
        &["-n", "1", "--llm", "--python", &repo.python],
        &[("PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1")],
    );
    assert!(
        r3.status.success(),
        "{}",
        String::from_utf8_lossy(&r3.stdout)
    );
    assert_eq!(
        parse_summary(&r3.stdout)["passed"].as_u64(),
        Some(3),
        "modifying cases.json read during collection must invalidate cached plan"
    );

    // 3. Edit `uv.lock` -> Warm daemon returns restart_daemon and restarts with a fresh PID!
    let st_before = repo.run(&["daemon", "status", "--python", &repo.python]);
    let pid_before = serde_json::from_slice::<Value>(&st_before.stdout).unwrap()["pid"]
        .as_u64()
        .unwrap();
    std::thread::sleep(Duration::from_millis(25));
    repo.write("uv.lock", "version = 2\n");
    let r4 = repo.run_with_env(
        &["-n", "1", "--llm", "--python", &repo.python],
        &[("PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1")],
    );
    assert!(
        r4.status.success(),
        "{}",
        String::from_utf8_lossy(&r4.stdout)
    );
    let st_after = repo.run(&["daemon", "status", "--python", &repo.python]);
    let pid_after = serde_json::from_slice::<Value>(&st_after.stdout).unwrap()["pid"]
        .as_u64()
        .unwrap();
    assert_ne!(
        pid_before, pid_after,
        "modifying uv.lock must trigger transparent Warm daemon restart"
    );

    // 4. Verify `caller_env` diff & idle TTL auto-exit directly via daemon RPC.
    let env_repo = TempRepo::new("caller_env_and_ttl");
    env_repo.write("pytest.ini", "[pytest]\nenv_files =\n    .env\n");
    env_repo.write(".env", "FEATURE_X=from_dotenv\n");
    env_repo.write(
        "tests/test_env_diff.py",
        r#"
import os
CAPTURED = os.environ.get("FEATURE_X")

def test_feature_val():
    expected = os.environ.get("EXPECT_X")
    assert CAPTURED == expected, f"got {CAPTURED!r}, expected {expected!r}"
"#,
    );
    let host_py = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/zygote_host.py");
    let rpc_check = Command::new(&env_repo.python)
        .args([
            "-c",
            r#"
import json, os, socket, struct, subprocess, sys, tempfile, time
host_py, root_dir = sys.argv[1], sys.argv[2]
ep_dir = tempfile.mkdtemp(prefix="ryjin_ttl_test_")
ep_file = os.path.join(ep_dir, "ep.json")
token = "testtok123"
env = os.environ.copy()
env["RYJIN_RPC_TOKEN"] = token
env["RYJIN_DAEMON_IDLE_TTL"] = "1.0"
proc = subprocess.Popen([sys.executable, host_py, "--tcp", ep_file, root_dir], env=env)

def rpc(payload):
    meta = json.loads(open(ep_file).read())
    s = socket.create_connection((meta["host"], meta["port"]), timeout=10.0)
    with s:
        p = dict(payload, auth_token=meta["token"])
        raw = json.dumps(p).encode()
        s.sendall(struct.pack("!I", len(raw)) + raw)
        hdr = b""
        while len(hdr) < 4:
            hdr += s.recv(4 - len(hdr))
        n = struct.unpack("!I", hdr)[0]
        body = b""
        while len(body) < n:
            body += s.recv(n - len(body))
        return json.loads(body.decode())

deadline = time.monotonic() + 10.0
while not os.path.exists(ep_file) and time.monotonic() < deadline:
    time.sleep(0.05)
assert os.path.exists(ep_file)

base = {k: v for k, v in os.environ.items() if k not in ("FEATURE_X", "EXPECT_X")}
r1 = rpc({"cmd": "run", "workers": 1, "backend": "fork", "disable_plugin_autoload": True,
          "caller_env": dict(base, FEATURE_X="0", EXPECT_X="0")})
assert r1["ok"] and r1["passed"] == 1 and r1["failed"] == 0, r1

r2 = rpc({"cmd": "run", "workers": 1, "backend": "fork", "disable_plugin_autoload": True,
          "caller_env": dict(base, FEATURE_X="1", EXPECT_X="1")})
assert r2["ok"] and r2["passed"] == 1 and r2["failed"] == 0, r2

r3 = rpc({"cmd": "run", "workers": 1, "backend": "fork", "disable_plugin_autoload": True,
          "caller_env": dict(base, EXPECT_X="from_dotenv")})
assert r3["ok"] and r3["passed"] == 1 and r3["failed"] == 0, r3

# Wait for idle TTL auto-exit (1.0s).
proc.wait(timeout=5.0)
assert proc.returncode == 0
"#,
            &host_py.to_string_lossy(),
            &env_repo.path.to_string_lossy(),
        ])
        .output()
        .unwrap();
    assert!(
        rpc_check.status.success(),
        "caller_env/idle_ttl check failed: stdout={} stderr={}",
        String::from_utf8_lossy(&rpc_check.stdout),
        String::from_utf8_lossy(&rpc_check.stderr)
    );
}

#[test]
fn workerinput_addopts_dist_no_loadscope_and_blas_thread_caps() {
    // 1. config.workerinput + BLAS thread caps when -n 2.
    let wi_repo = TempRepo::new("workerinput_caps");
    wi_repo.write(
        "tests/test_wi.py",
        r#"
import os

def test_workerinput_and_caps(pytestconfig):
    wi = getattr(pytestconfig, "workerinput", None)
    assert isinstance(wi, dict), f"expected dict workerinput, got {wi!r}"
    assert wi["workerid"] in ("gw0", "gw1")
    assert wi["workercount"] == 2
    assert isinstance(wi["testrunuid"], str) and len(wi["testrunuid"]) > 0
    for key in ("OMP_NUM_THREADS", "OPENBLAS_NUM_THREADS", "MKL_NUM_THREADS", "VECLIB_MAXIMUM_THREADS", "NUMEXPR_NUM_THREADS"):
        assert os.environ.get(key) == "1", f"{key}={os.environ.get(key)!r}"
    assert os.environ.get("CUSTOM_KEEP") == "yes"

def test_second_item(pytestconfig):
    wi = getattr(pytestconfig, "workerinput", None)
    assert wi is not None and wi["workercount"] == 2
"#,
    );
    for backend in ["fork", "spawn"] {
        let out = wi_repo.run_with_env(
            &[
                "--cold",
                "-n",
                "2",
                "--backend",
                backend,
                "--llm",
                "--python",
                &wi_repo.python,
            ],
            &[
                ("PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1"),
                ("CUSTOM_KEEP", "yes"),
            ],
        );
        assert!(
            out.status.success(),
            "backend={backend} stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(parse_summary(&out.stdout)["passed"].as_u64(), Some(2));
    }

    // 2. addopts `--dist=no` forces 1 worker even when `-n 2` is requested.
    let dno_repo = TempRepo::new("addopts_dist_no");
    dno_repo.write("pytest.ini", "[pytest]\naddopts = --dist=no\n");
    dno_repo.write(
        "tests/test_a.py",
        "import os, pathlib\ndef test_a():\n    open(pathlib.Path(__file__).with_name('pids.txt'), 'a').write(f'{os.getpid()}\\n')\n",
    );
    dno_repo.write(
        "tests/test_b.py",
        "import os, pathlib\ndef test_b():\n    open(pathlib.Path(__file__).with_name('pids.txt'), 'a').write(f'{os.getpid()}\\n')\n",
    );
    let dno_out = dno_repo.run_with_env(
        &["--cold", "-n", "2", "--llm", "--python", &dno_repo.python],
        &[("PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1")],
    );
    assert!(
        dno_out.status.success(),
        "{}",
        String::from_utf8_lossy(&dno_out.stdout)
    );
    let pids: std::collections::BTreeSet<String> =
        fs::read_to_string(dno_repo.path.join("tests/pids.txt"))
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
    assert_eq!(
        pids.len(),
        1,
        "addopts --dist=no must run everything on 1 worker: {pids:?}"
    );

    // 3. addopts `--dist=loadscope` keeps unpinned classes together on one worker.
    let ls_repo = TempRepo::new("addopts_loadscope");
    ls_repo.write("pytest.ini", "[pytest]\naddopts = --dist=loadscope\n");
    ls_repo.write(
        "tests/test_cls.py",
        r#"
import os, pathlib, time
import pytest

LOG = pathlib.Path(__file__).with_name("cls_pids.txt")

class TestUnpinnedMixed:
    @pytest.fixture(scope="class")
    def cls_fx(self):
        return "v"

    def test_with_fx(self, cls_fx):
        time.sleep(0.02)
        with open(LOG, "a") as f:
            f.write(f"a:{os.getpid()}\n")

    def test_stateless_1(self):
        time.sleep(0.02)
        with open(LOG, "a") as f:
            f.write(f"b:{os.getpid()}\n")

    def test_stateless_2(self):
        time.sleep(0.02)
        with open(LOG, "a") as f:
            f.write(f"c:{os.getpid()}\n")

class TestOther:
    def test_other(self):
        time.sleep(0.02)
        assert True
"#,
    );
    let ls_out = ls_repo.run_with_env(
        &["--cold", "-n", "2", "--llm", "--python", &ls_repo.python],
        &[("PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1")],
    );
    assert!(
        ls_out.status.success(),
        "{}",
        String::from_utf8_lossy(&ls_out.stdout)
    );
    let cls_pids: std::collections::BTreeSet<String> =
        fs::read_to_string(ls_repo.path.join("tests/cls_pids.txt"))
            .unwrap()
            .lines()
            .map(|ln| ln.split(':').nth(1).unwrap().to_string())
            .collect();
    assert_eq!(
        cls_pids.len(),
        1,
        "loadscope must keep all methods of an unpinned class on a single worker: {cls_pids:?}"
    );

    // 4. `_parse_plugin_directives` removes matching enabled aliases when `-p no:<name>` follows `-p <name>`.
    let host_py = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/zygote_host.py");
    let alias_probe = Command::new(&wi_repo.python)
        .args([
            "-c",
            r#"
import importlib.util, sys
from pathlib import Path
spec = importlib.util.spec_from_file_location("zh_alias", sys.argv[1])
zh = importlib.util.module_from_spec(spec)
spec.loader.exec_module(zh)
d_ord, d_keys, e_ord, e_keys = zh._parse_plugin_directives(
    Path(sys.argv[2]),
    cli_plugins=["pytest_foo", "no:foo"],
)
assert e_ord == [], f"expected enabled_order empty, got {e_ord}"
assert not ({"foo", "pytest_foo"} & e_keys), f"expected aliases removed from enabled_keys, got {e_keys}"
assert "foo" in d_keys and "pytest_foo" in d_keys, d_keys
"#,
            &host_py.to_string_lossy(),
            &wi_repo.path.to_string_lossy(),
        ])
        .output()
        .unwrap();
    assert!(
        alias_probe.status.success(),
        "alias probe failed: stdout={} stderr={}",
        String::from_utf8_lossy(&alias_probe.stdout),
        String::from_utf8_lossy(&alias_probe.stderr)
    );
}

#[test]
fn native_timeout_preserves_direct_call_and_enforces_timeouts() {
    let repo = TempRepo::new("native_timeout_direct");
    repo.write("pytest.ini", "[pytest]\ntimeout = 20\n");
    repo.write(
        "tests/test_to.py",
        r#"
import threading
import time
import pytest

def test_fast_direct():
    assert 1 + 1 == 2

@pytest.mark.timeout(0.15)
def test_slow_signal():
    time.sleep(2.0)

@pytest.mark.timeout(0.15, method="thread")
def test_slow_thread():
    time.sleep(2.0)

@pytest.fixture
def simple_val():
    return 42

@pytest.mark.timeout(0.15, method="thread")
def test_deadlock_thread(simple_val):
    assert simple_val == 42
    lk = threading.Lock()
    lk.acquire()
    lk.acquire()
"#,
    );

    let t0 = Instant::now();
    let resp = run_cold_host_rpc(
        &repo,
        &json!({
            "cmd": "run",
            "targets": ["tests/test_to.py"],
            "workers": 1,
            "backend": "fork",
        }),
        &[],
    );
    let elapsed = t0.elapsed();
    let exec_ms = resp["exec_ms"].as_f64().unwrap_or(f64::INFINITY);
    let file_ms = resp["file_durations_ms"]["tests/test_to.py"]
        .as_f64()
        .unwrap_or(f64::INFINITY);
    assert!(
        file_ms < 1500.0 && exec_ms < 5000.0 && elapsed < Duration::from_secs(15),
        "thread timeout did not interrupt blocking calls quickly: file_ms={file_ms} exec_ms={exec_ms} elapsed={elapsed:?} resp={resp}"
    );
    assert_eq!(resp["ok"].as_bool(), Some(true), "{resp}");
    assert_eq!(resp["passed"].as_u64(), Some(1), "{resp}");
    assert_eq!(resp["failed"].as_u64(), Some(3), "{resp}");
    assert!(
        resp["direct_cases"].as_u64().unwrap_or(0) >= 1,
        "timeout = 20 must NOT disable direct-call fast path: {resp}"
    );
    let fails = resp["failures"].as_array().unwrap();
    for f in fails {
        assert_eq!(f["exc_type"].as_str(), Some("TimeoutError"), "{f}");
    }
}

#[test]
fn native_pytest_env_toml_table_supports_scalar_transform_skip_and_unset() {
    let repo = TempRepo::new("pytest_env_toml");
    repo.write(
        "pyproject.toml",
        r#"
[tool.pytest_env]
SCALAR = "hello"
RAW_BRACE = "{BASE_VAR}/literal"
EXPANDED = { value = "{BASE_VAR}/sub", transform = true }
EXISTING = { value = "fallback", skip_if_set = true }
REMOVE_ME = { value = "ignored", unset = true }
"#,
    );
    repo.write(
        "tests/test_env_toml.py",
        r#"
import os

def test_env_toml():
    assert os.environ["SCALAR"] == "hello"
    assert os.environ["RAW_BRACE"] == "{BASE_VAR}/literal"
    assert os.environ["EXPANDED"] == "base_val/sub"
    assert os.environ["EXISTING"] == "keep_me"
    assert "REMOVE_ME" not in os.environ
"#,
    );
    let resp = run_cold_host_rpc(
        &repo,
        &json!({
            "cmd": "run",
            "targets": ["tests/test_env_toml.py"],
            "workers": 1,
            "backend": "fork",
        }),
        &[
            ("BASE_VAR", "base_val"),
            ("EXISTING", "keep_me"),
            ("REMOVE_ME", "should_be_unset"),
        ],
    );
    assert_eq!(resp["ok"].as_bool(), Some(true), "{resp}");
    assert_eq!(resp["passed"].as_u64(), Some(1), "{resp}");
    assert_eq!(resp["failed"].as_u64(), Some(0), "{resp}");
}

#[test]
fn word_boundary_full_text_secret_redaction_and_first_party_missing_symbol() {
    let repo = TempRepo::new("secrets_and_tdd");
    repo.write("pkg/__init__.py", "");
    repo.write("pkg/mod.py", "def existing():\n    return 1\n");
    repo.write(
        "tests/test_secrets.py",
        r#"
import os

def test_secret_boundaries_and_scrubbing(monkeypatch):
    author = "Ada Lovelace"
    primary_key = "pk_user_42"
    sort_key = "created_at"
    myApiKey = "my_concrete_secret_987654"
    dbPassword = "super_db_password_xyz"
    conn_str = "postgres://admin:topsecretpass@db.internal:5432/app"
    hdr = "Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3OCJ9.abcdefghijklmno"
    headers = {"Authorization": "Basic dXNlcjpzdXBlcnNlY3JldHBhc3M="}
    env_tok = os.environ.get("RYJIN_TEST_SECRET_TOKEN", "")
    assert False, (
        f"leak check {myApiKey} {dbPassword} {conn_str} "
        f"{hdr} {headers} sk-abcdefghijklmnop1234 ghp_1234567890abcdef1234 AKIAIOSFODNN7EXAMPLE {env_tok}"
    )
"#,
    );
    let out = repo.run_with_env(
        &[
            "--cold",
            "-n",
            "1",
            "--llm",
            "--locals",
            "--python",
            &repo.python,
            "tests/test_secrets.py",
        ],
        &[
            ("PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1"),
            ("RYJIN_TEST_SECRET_TOKEN", "env_secret_value_abcdef"),
        ],
    );
    assert!(!out.status.success());
    let evs = parse_jsonl(&out.stdout);
    let fail = evs
        .iter()
        .find(|e| e["t"] == "fail")
        .expect("expected fail event");
    let locs = &fail["locals"];
    assert_eq!(
        locs["author"]["value"].as_str(),
        Some("'Ada Lovelace'"),
        "{locs}"
    );
    assert_eq!(
        locs["primary_key"]["value"].as_str(),
        Some("'pk_user_42'"),
        "{locs}"
    );
    assert_eq!(
        locs["sort_key"]["value"].as_str(),
        Some("'created_at'"),
        "{locs}"
    );
    assert_ne!(
        locs["monkeypatch"]["value"].as_str(),
        Some("[REDACTED]"),
        "{locs}"
    );
    assert_eq!(
        locs["myApiKey"]["value"].as_str(),
        Some("[REDACTED]"),
        "{locs}"
    );
    assert_eq!(
        locs["dbPassword"]["value"].as_str(),
        Some("[REDACTED]"),
        "{locs}"
    );
    assert_eq!(
        locs["conn_str"]["value"].as_str(),
        Some("[REDACTED]"),
        "{locs}"
    );
    let full_json = fail.to_string();
    for leaked in [
        "my_concrete_secret_987654",
        "super_db_password_xyz",
        "admin:topsecretpass@",
        "eyJhbGciOiJIUzI1NiJ9",
        "sk-abcdefghijklmnop1234",
        "ghp_1234567890abcdef1234",
        "AKIAIOSFODNN7EXAMPLE",
        "dXNlcjpzdXBlcnNlY3JldHBhc3M=",
        "env_secret_value_abcdef",
    ] {
        assert!(
            !full_json.contains(leaked),
            "secret `{leaked}` leaked into failure output: {full_json}"
        );
    }

    // First-party missing-symbol metadata (ImportError & AttributeError vs third-party ModuleNotFoundError).
    repo.write(
        "tests/test_missing_sym.py",
        r#"
import pkg.mod

def test_missing_import():
    from pkg.mod import not_implemented_yet
    assert not_implemented_yet()

def test_missing_attr():
    assert pkg.mod.also_not_implemented()

def test_third_party_missing():
    import definitely_nonexistent_third_party_pkg_999
    assert definitely_nonexistent_third_party_pkg_999
"#,
    );
    let sym_resp = run_cold_host_rpc(
        &repo,
        &json!({
            "cmd": "run",
            "targets": ["tests/test_missing_sym.py"],
            "workers": 1,
            "backend": "fork",
        }),
        &[("PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1")],
    );
    assert_eq!(sym_resp["failed"].as_u64(), Some(3), "{sym_resp}");
    let fails = sym_resp["failures"].as_array().unwrap();
    let by_name = |substr: &str| {
        fails
            .iter()
            .find(|f| f["node_id"].as_str().unwrap_or("").contains(substr))
            .unwrap_or_else(|| panic!("missing failure for {substr} in {fails:?}"))
    };
    assert_eq!(
        by_name("test_missing_import")["first_party_missing_symbol"].as_bool(),
        Some(true)
    );
    assert_eq!(
        by_name("test_missing_attr")["first_party_missing_symbol"].as_bool(),
        Some(true)
    );
    assert_ne!(
        by_name("test_third_party_missing")["first_party_missing_symbol"].as_bool(),
        Some(true)
    );
}

#[test]
fn pytest_benchmark_real_vs_dummy_cuda_spawn_and_starlette_fast_asgi() {
    // 1. pytest-benchmark rule: load real plugin when installed & enabled; dummy when disabled/skipped.
    let bm = TempRepo::new("bench_real_vs_dummy");
    let bm_site = bm.path.join("bm_site");
    fs::create_dir_all(bm_site.join("pytest_benchmark_real-1.0.0.dist-info")).unwrap();
    fs::write(
        bm_site.join("pytest_benchmark_real.py"),
        r#"
import pytest
def pytest_addoption(parser):
    parser.addoption("--benchmark-disable", action="store_true", default=False)
    parser.addoption("--benchmark-skip", action="store_true", default=False)
    parser.addoption("--benchmark-only", action="store_true", default=False)
@pytest.fixture
def benchmark():
    class _RealBench:
        is_real = True
        def __call__(self, fn, *a, **kw):
            return fn(*a, **kw)
    return _RealBench()
"#,
    )
    .unwrap();
    fs::write(
        bm_site.join("pytest_benchmark_real-1.0.0.dist-info/entry_points.txt"),
        "[pytest11]\nbenchmark = pytest_benchmark_real\n",
    )
    .unwrap();
    bm.write(
        "tests/test_bm_real.py",
        r#"
def test_bm(benchmark, pytestconfig):
    if pytestconfig.getoption("--benchmark-disable", default=False):
        assert not getattr(benchmark, "is_real", False)
    else:
        assert getattr(benchmark, "is_real", False) is True
        assert not pytestconfig.pluginmanager.hasplugin("ryjin_builtin_benchmark")
    assert benchmark(lambda: 7) == 7
"#,
    );
    let r_real = bm.run_with_env(
        &["--cold", "-n", "1", "--llm", "--python", &bm.python],
        &[("PYTHONPATH", bm_site.to_str().unwrap())],
    );
    assert!(
        r_real.status.success(),
        "real pytest_benchmark should load when enabled: stdout={} stderr={}",
        String::from_utf8_lossy(&r_real.stdout),
        String::from_utf8_lossy(&r_real.stderr)
    );
    let r_dis = bm.run_with_env(
        &[
            "--cold",
            "-n",
            "1",
            "--benchmark-disable",
            "--llm",
            "--python",
            &bm.python,
        ],
        &[("PYTHONPATH", bm_site.to_str().unwrap())],
    );
    assert!(
        r_dis.status.success(),
        "--benchmark-disable should use builtin dummy fixture: stdout={} stderr={}",
        String::from_utf8_lossy(&r_dis.stdout),
        String::from_utf8_lossy(&r_dis.stderr)
    );

    // 2. PyTorch CUDA initialized forces spawn instead of fork.
    let cuda_repo = TempRepo::new("torch_cuda_spawn");
    let fake_site = cuda_repo.path.join("fake_site");
    fs::create_dir_all(&fake_site).unwrap();
    fs::write(
        fake_site.join("torch.py"),
        "class _Cuda:\n    @staticmethod\n    def is_initialized():\n        return True\ncuda = _Cuda()\n",
    )
    .unwrap();
    cuda_repo.write(
        "tests/test_cuda.py",
        "import torch\ndef test_cuda():\n    assert torch.cuda.is_initialized()\n",
    );
    let cuda_resp = run_cold_host_rpc(
        &cuda_repo,
        &json!({
            "cmd": "run",
            "targets": ["tests/test_cuda.py"],
            "workers": 1,
            "backend": "auto",
        }),
        &[
            ("PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1"),
            ("PYTHONPATH", fake_site.to_str().unwrap()),
        ],
    );
    assert_eq!(cuda_resp["ok"].as_bool(), Some(true), "{cuda_resp}");
    assert_eq!(cuda_resp["passed"].as_u64(), Some(1), "{cuda_resp}");
    if cfg!(unix) {
        assert_eq!(
            cuda_resp["backend_used"].as_str(),
            Some("spawn"),
            "torch.cuda.is_initialized() must force spawn on POSIX: {cuda_resp}"
        );
    } else {
        assert!(
            matches!(
                cuda_resp["backend_used"].as_str(),
                Some("spawn" | "pep734-subinterp")
            ),
            "Windows has no os.fork() so subinterp or spawn is expected: {cuda_resp}"
        );
    }

    // 3. Starlette TestClient fast-path (module-level client, HEAD, trailers, debug, lifespan, opt-out).
    let asgi_repo = TempRepo::new("starlette_fast_asgi");
    if has_module(&asgi_repo.python, "starlette.testclient") {
        asgi_repo.write(
            "tests/test_asgi.py",
            r#"
import contextlib
from starlette.testclient import TestClient

async def raw_asgi_app(scope, receive, send):
    if scope["type"] == "lifespan":
        while True:
            msg = await receive()
            if msg["type"] == "lifespan.startup":
                scope["state"]["booted"] = True
                await send({"type": "lifespan.startup.complete"})
            elif msg["type"] == "lifespan.shutdown":
                await send({"type": "lifespan.shutdown.complete"})
                return
    if scope["type"] == "http":
        path = scope["path"]
        if path == "/boom":
            raise RuntimeError("boom")
        body = b""
        while True:
            msg = await receive()
            body += msg.get("body", b"")
            if not msg.get("more_body", False):
                break
        if path == "/trailers":
            await send({
                "type": "http.response.start",
                "status": 200,
                "headers": [(b"content-type", b"text/plain")],
                "trailers": True,
            })
            await send({"type": "http.response.body", "body": b"ok", "more_body": False})
            await send({
                "type": "http.response.trailers",
                "headers": [(b"x-trailer", b"done")],
                "more_trailers": False,
            })
            return
        if path == "/debug":
            await send({"type": "http.response.debug", "info": {"template": "idx.html", "context": {"k": 1}}})
        await send({
            "type": "http.response.start",
            "status": 200,
            "headers": [(b"content-type", b"text/plain")],
        })
        resp_body = b"booted" if scope.get("state", {}).get("booted") else (body or b"hello")
        await send({"type": "http.response.body", "body": resp_body, "more_body": False})

client = TestClient(raw_asgi_app)

def test_module_level_get_head_stream_trailers_debug():
    import starlette.testclient as stc
    assert getattr(stc, "_ryjin_fast_asgi_patched", False) is True
    r1 = client.get("/hi")
    assert r1.status_code == 200 and r1.text == "hello"

    r_head = client.head("/hi")
    assert r_head.status_code == 200 and r_head.content == b""

    def gen():
        yield b"part1-"
        yield b"part2"

    r_post = client.post("/echo", content=gen())
    assert r_post.status_code == 200 and r_post.text == "part1-part2"

    r_tr = client.get("/trailers")
    assert r_tr.text == "ok"
    assert r_tr.extensions["http.response.trailers"] == [(b"x-trailer", b"done")]

    r_dbg = client.get("/debug")
    assert r_dbg.template == "idx.html" and r_dbg.context == {"k": 1}

    no_raise_client = TestClient(raw_asgi_app, raise_server_exceptions=False)
    assert no_raise_client.get("/boom").status_code == 500

    with TestClient(raw_asgi_app) as life_client:
        assert life_client.portal is not None
        assert life_client.get("/state").text == "booted"

def test_contextvar_propagation_and_missing_transport_client():
    import contextvars
    cv = contextvars.ContextVar("tenant", default="none")

    async def ctx_app(scope, receive, send):
        await send({
            "type": "http.response.start",
            "status": 200,
            "headers": [(b"content-type", b"text/plain")],
        })
        body = f"{cv.get()}|{scope['client'][0]}".encode()
        await send({"type": "http.response.body", "body": body, "more_body": False})

    ctx_client = TestClient(ctx_app)
    token = cv.set("acme")
    try:
        resp = ctx_client.get("/ctx")
        assert resp.status_code == 200
        assert resp.text.startswith("acme|")
    finally:
        cv.reset(token)

    transport = getattr(ctx_client, "_transport", None)
    if transport is not None and hasattr(transport, "client"):
        orig_client = transport.client
        delattr(transport, "client")
        try:
            resp2 = ctx_client.get("/legacy")
            assert resp2.status_code == 200
            assert resp2.text == "none|testclient"
        finally:
            transport.client = orig_client
"#,
        );
        let asgi_out = asgi_repo.run_with_env(
            &["--cold", "-n", "1", "--llm", "--python", &asgi_repo.python],
            &[("PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1")],
        );
        assert!(
            asgi_out.status.success(),
            "Starlette fast-path failed: stdout={} stderr={}",
            String::from_utf8_lossy(&asgi_out.stdout),
            String::from_utf8_lossy(&asgi_out.stderr)
        );
        assert_eq!(parse_summary(&asgi_out.stdout)["passed"].as_u64(), Some(2));

        // Verify RYJIN_NO_FAST_ASGI=1 opts out cleanly without patching starlette.testclient.
        let optout_repo = TempRepo::new("starlette_optout");
        optout_repo.write(
            "tests/test_optout.py",
            "import starlette.testclient as stc\ndef test_not_patched():\n    assert not getattr(stc, '_ryjin_fast_asgi_patched', False)\n",
        );
        let optout_out = optout_repo.run_with_env(
            &[
                "--cold",
                "-n",
                "1",
                "--llm",
                "--python",
                &optout_repo.python,
            ],
            &[
                ("PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1"),
                ("RYJIN_NO_FAST_ASGI", "1"),
            ],
        );
        assert!(
            optout_out.status.success(),
            "RYJIN_NO_FAST_ASGI=1 failed: stdout={} stderr={}",
            String::from_utf8_lossy(&optout_out.stdout),
            String::from_utf8_lossy(&optout_out.stderr)
        );
    }
}

#[test]
fn direct_call_warning_cache_inactive_plugins_and_starlette_lifespan() {
    // 1. Precompiled base warning filters enforce filterwarnings=["error"] without leaking item marks.
    let warn_repo = TempRepo::new("warn_cache");
    warn_repo.write(
        "pyproject.toml",
        "[tool.pytest.ini_options]\nfilterwarnings = [\"error\"]\n",
    );
    warn_repo.write(
        "tests/test_warns.py",
        concat!(
            "import warnings, pytest\n",
            "def test_a_unmarked_fails():\n",
            "    warnings.warn('boom-a', UserWarning)\n",
            "@pytest.mark.filterwarnings('ignore::UserWarning')\n",
            "def test_b_marked_passes():\n",
            "    warnings.warn('ok-b', UserWarning)\n",
            "def test_c_unmarked_still_fails():\n",
            "    warnings.warn('boom-c', UserWarning)\n",
        ),
    );
    warn_repo.write(
        "tests/test_warns_fork.py",
        concat!(
            "import warnings\n",
            "def test_d_unmarked_fails_fork():\n",
            "    warnings.warn('boom-d', UserWarning)\n",
        ),
    );
    let warn_out = warn_repo.run(&[
        "--cold",
        "-n",
        "2",
        "--backend",
        "fork",
        "--llm",
        "--python",
        &warn_repo.python,
    ]);
    assert_eq!(warn_out.status.code(), Some(1));
    let warn_sum = parse_summary(&warn_out.stdout);
    assert_eq!(warn_sum["passed"].as_u64(), Some(1), "sum={warn_sum}");
    assert_eq!(warn_sum["failed"].as_u64(), Some(3), "sum={warn_sum}");

    // 2. Inactive pytest_codspeed and logfire hooks keep direct-call enabled; active flags route to hooks.
    let plug_repo = TempRepo::new("inactive_plugs");
    plug_repo.write("pytest_codspeed/__init__.py", "");
    plug_repo.write(
        "pytest_codspeed/plugin.py",
        concat!(
            "import os, pytest\n",
            "def pytest_addoption(parser):\n",
            "    parser.addoption('--codspeed', action='store_true', default=False)\n",
            "@pytest.hookimpl(tryfirst=True)\n",
            "def pytest_runtest_protocol(item, nextitem):\n",
            "    if item.config.getoption('--codspeed'):\n",
            "        with open(os.path.join(str(item.config.rootpath), 'codspeed_ran.txt'), 'a') as f:\n",
            "            f.write(item.nodeid + '\\n')\n",
            "    return None\n",
            "def pytest_collection_modifyitems(session, config, items):\n",
            "    pass\n",
            "def pytest_sessionfinish(session, exitstatus):\n",
            "    pass\n",
        ),
    );
    plug_repo.write("logfire/__init__.py", "");
    plug_repo.write("logfire/_internal/__init__.py", "");
    plug_repo.write("logfire/_internal/integrations/__init__.py", "");
    plug_repo.write(
        "logfire/_internal/integrations/pytest.py",
        concat!(
            "import os, pytest\n",
            "def pytest_addoption(parser):\n",
            "    parser.addoption('--logfire', action='store_true', default=False)\n",
            "    parser.addoption('--no-logfire', action='store_true', default=False)\n",
            "    parser.addini('logfire', 'enable logfire', type='bool', default=False)\n",
            "@pytest.hookimpl(tryfirst=True)\n",
            "def pytest_runtest_protocol(item, nextitem):\n",
            "    if item.config.getoption('--logfire') and not item.config.getoption('--no-logfire'):\n",
            "        with open(os.path.join(str(item.config.rootpath), 'logfire_ran.txt'), 'a') as f:\n",
            "            f.write(item.nodeid + '\\n')\n",
            "    return None\n",
            "def pytest_sessionfinish(session, exitstatus):\n",
            "    pass\n",
        ),
    );
    plug_repo.write(
        "tests/test_plug.py",
        "def test_ok():\n    assert 1 + 1 == 2\n",
    );
    let plug_pypath = plug_repo.path.to_string_lossy().to_string();
    let inactive_resp = run_cold_host_rpc(
        &plug_repo,
        &json!({
            "cmd": "run",
            "targets": ["tests/test_plug.py"],
            "workers": 1,
            "backend": "fork",
            "plugins": [
                "pytest_codspeed.plugin",
                "logfire._internal.integrations.pytest"
            ],
            "disable_plugin_autoload": true,
        }),
        &[
            ("PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1"),
            ("PYTHONPATH", &plug_pypath),
        ],
    );
    assert_eq!(inactive_resp["ok"].as_bool(), Some(true), "{inactive_resp}");
    assert_eq!(inactive_resp["passed"].as_u64(), Some(1), "{inactive_resp}");
    assert_eq!(
        inactive_resp["direct_cases"].as_u64(),
        Some(1),
        "inactive codspeed/logfire hooks must preserve direct-call path: {inactive_resp}"
    );
    assert!(!plug_repo.path.join("codspeed_ran.txt").exists());
    assert!(!plug_repo.path.join("logfire_ran.txt").exists());

    let active_resp = run_cold_host_rpc(
        &plug_repo,
        &json!({
            "cmd": "run",
            "targets": ["tests/test_plug.py"],
            "workers": 1,
            "backend": "fork",
            "plugins": [
                "pytest_codspeed.plugin",
                "logfire._internal.integrations.pytest"
            ],
            "disable_plugin_autoload": true,
            "cli_args": ["--codspeed", "--logfire"],
        }),
        &[
            ("PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1"),
            ("PYTHONPATH", &plug_pypath),
        ],
    );
    assert_eq!(active_resp["ok"].as_bool(), Some(true), "{active_resp}");
    assert_eq!(active_resp["passed"].as_u64(), Some(1), "{active_resp}");
    assert_eq!(
        active_resp["direct_cases"].as_u64(),
        Some(0),
        "active codspeed/logfire hooks must bypass direct-call path: {active_resp}"
    );
    assert!(plug_repo.path.join("codspeed_ran.txt").exists());
    assert!(plug_repo.path.join("logfire_ran.txt").exists());

    // 3. Starlette `with TestClient(app) as client:` reuses cached portal and recovers from lifespan failure.
    if has_module(&plug_repo.python, "starlette") {
        let ls_repo = TempRepo::new("starlette_lifespan_cache");
        ls_repo.write(
            "tests/test_lifespan.py",
            concat!(
                "import contextlib, pytest\n",
                "from starlette.applications import Starlette\n",
                "from starlette.responses import JSONResponse\n",
                "from starlette.routing import Route\n",
                "from starlette.testclient import TestClient\n",
                "import starlette.testclient as stc\n",
                "def _make_app(fail=False):\n",
                "    @contextlib.asynccontextmanager\n",
                "    async def lifespan(app):\n",
                "        if fail:\n",
                "            raise RuntimeError('startup boom')\n",
                "        app.state.started = True\n",
                "        yield\n",
                "        app.state.started = False\n",
                "    async def ping(request):\n",
                "        return JSONResponse({'started': request.app.state.started})\n",
                "    return Starlette(routes=[Route('/ping', ping)], lifespan=lifespan)\n",
                "def test_lifespan_reuses_portal_and_recovers():\n",
                "    assert getattr(stc, '_ryjin_fast_asgi_patched', False)\n",
                "    with TestClient(_make_app()) as c1:\n",
                "        p1 = c1.portal\n",
                "        assert c1.get('/ping').json() == {'started': True}\n",
                "    assert c1.portal is None\n",
                "    with TestClient(_make_app()) as c2:\n",
                "        assert c2.portal is p1\n",
                "        assert c2.get('/ping').json() == {'started': True}\n",
                "    with pytest.raises(RuntimeError, match='startup boom'):\n",
                "        with TestClient(_make_app(fail=True)):\n",
                "            pass\n",
                "    with TestClient(_make_app()) as c3:\n",
                "        assert c3.get('/ping').json() == {'started': True}\n",
            ),
        );
        let ls_out = ls_repo.run_with_env(
            &["--cold", "-n", "1", "--llm", "--python", &ls_repo.python],
            &[("PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1")],
        );
        assert!(
            ls_out.status.success(),
            "Starlette lifespan cache failed: stdout={} stderr={}",
            String::from_utf8_lossy(&ls_out.stdout),
            String::from_utf8_lossy(&ls_out.stderr)
        );
        assert_eq!(parse_summary(&ls_out.stdout)["passed"].as_u64(), Some(1));
    }
}
