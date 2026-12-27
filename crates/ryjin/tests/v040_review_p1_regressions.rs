//! Regression tests for external `--pyargs` cold isolation, `pytest.exit()` preservation,
//! stateful class bucket promotion, crash diagnostic secret redaction, and dynamic-host
//! fixed-port detection.

use serde_json::Value;
use std::fs;
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempRepo {
    path: PathBuf,
    python: String,
}

impl TempRepo {
    fn new(prefix: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("ryjin_p1_reg_{prefix}_{}_{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        let python = std::env::var("RYJIN_TEST_PYTHON")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                if Command::new("python3")
                    .args(["-c", "import pytest"])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false)
                {
                    "python3".to_string()
                } else {
                    "python".to_string()
                }
            });
        Self { path, python }
    }

    fn write(&self, rel: &str, contents: &str) {
        let full = self.path.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(full, contents).unwrap();
    }

    fn run_with_env(&self, args: &[&str], envs: &[(&str, &str)]) -> std::process::Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ryjin"));
        cmd.arg("--root").arg(&self.path).args(args);
        cmd.current_dir(&self.path);
        cmd.env_remove("PYTEST_ADDOPTS");
        for (k, v) in envs {
            cmd.env(k, v);
        }
        cmd.output().unwrap()
    }

    fn run(&self, args: &[&str]) -> std::process::Output {
        self.run_with_env(args, &[])
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = Command::new(env!("CARGO_BIN_EXE_ryjin"))
            .arg("--root")
            .arg(&self.path)
            .args(["daemon", "stop", "--python", &self.python])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn parse_summary(stdout: &[u8]) -> Value {
    let text = String::from_utf8_lossy(stdout);
    for line in text.lines().rev() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(val) = serde_json::from_str::<Value>(trimmed)
            && val["t"] == "summary"
        {
            return val;
        }
    }
    panic!("no summary JSONL line in stdout:\n{text}");
}

#[test]
fn external_pyargs_forces_cold_fresh_execution_and_process_isolation() {
    let repo = TempRepo::new("ext_pyargs_root");
    let sibling = TempRepo::new("ext_pyargs_sibling");
    sibling.write("extpkg/__init__.py", "");
    sibling.write(
        "extpkg/test_external.py",
        r#"import os

def test_umask_and_env(monkeypatch):
    monkeypatch.setenv("EXT_PYARGS_FLAG", "1")
    old = os.umask(0o022)
    os.umask(old)
    assert os.environ["EXT_PYARGS_FLAG"] == "1"

def test_second():
    assert 2 + 2 == 4
"#,
    );

    let py_path = sibling.path.to_string_lossy().into_owned();
    let first = repo.run_with_env(
        &[
            "--warm",
            "-n",
            "2",
            "--llm",
            "--python",
            &repo.python,
            "--pyargs",
            "extpkg.test_external",
        ],
        &[("PYTHONPATH", &py_path)],
    );
    assert_eq!(
        first.status.code(),
        Some(0),
        "first external --pyargs failed: stdout={} stderr={}",
        String::from_utf8_lossy(&first.stdout),
        String::from_utf8_lossy(&first.stderr)
    );
    let sum1 = parse_summary(&first.stdout);
    assert_eq!(sum1["passed"].as_u64(), Some(2));
    assert_eq!(sum1["failed"].as_u64(), Some(0));
    let backend1 = sum1["backend"].as_str().unwrap_or("");
    assert!(
        backend1.contains("heki-isolated")
            || backend1.contains("inproc-serial")
            || (cfg!(windows) && backend1 == "spawn"),
        "external --pyargs must require OS process isolation, got backend={backend1}"
    );
    assert!(
        !backend1.contains("pep734"),
        "external --pyargs must not run in subinterpreters, got backend={backend1}"
    );

    // Edit the external package outside `root` and confirm no stale warm plan is reused.
    sibling.write(
        "extpkg/test_external.py",
        "def test_umask_and_env():\n    assert False, 'edited external module'\n",
    );
    let second = repo.run_with_env(
        &[
            "--warm",
            "-n",
            "2",
            "--llm",
            "--python",
            &repo.python,
            "--pyargs",
            "extpkg.test_external",
        ],
        &[("PYTHONPATH", &py_path)],
    );
    assert_eq!(
        second.status.code(),
        Some(1),
        "edited external --pyargs must fail fresh without warm cache reuse: stdout={} stderr={}",
        String::from_utf8_lossy(&second.stdout),
        String::from_utf8_lossy(&second.stderr)
    );
    let sum2 = parse_summary(&second.stdout);
    assert_eq!(sum2["failed"].as_u64(), Some(1));
}

#[test]
fn pytest_exit_preserves_returncode_and_stops_subsequent_tests_across_backends() {
    let repo = TempRepo::new("pytest_exit");
    let sentinel = repo.path.join("should_not_run.txt");
    repo.write(
        "conftest.py",
        r#"import pytest

@pytest.hookimpl(tryfirst=True)
def pytest_runtest_makereport(item, call):
    # Register a non-builtin report hook so items execute through `pytest_runtest_protocol`.
    pass
"#,
    );
    repo.write(
        "test_exit_proto.py",
        &format!(
            r#"from pathlib import Path
import pytest

SENTINEL = Path({sentinel:?})

def test_01_ok():
    assert True

def test_02_exit_custom():
    pytest.exit("stop custom rc", returncode=3)

def test_03_must_not_run():
    SENTINEL.write_text("ran", encoding="utf-8")
    assert True
"#,
            sentinel = sentinel.to_string_lossy()
        ),
    );
    repo.write(
        "test_exit_default.py",
        r#"import pytest

def test_exit_default_rc():
    pytest.exit("stop default rc")
"#,
    );

    for backend in ["fork", "subinterp"] {
        let _ = fs::remove_file(&sentinel);
        let out = repo.run(&[
            "--cold",
            "-n",
            "2",
            "--dist",
            "loadfile",
            "--backend",
            backend,
            "--llm",
            "--python",
            &repo.python,
            "test_exit_proto.py",
        ]);
        assert_eq!(
            out.status.code(),
            Some(3),
            "backend={backend}: expected exit code 3 from pytest.exit(returncode=3), stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !sentinel.exists(),
            "backend={backend}: test after pytest.exit() must not run"
        );
        let summary = parse_summary(&out.stdout);
        assert_eq!(
            summary["failed"].as_u64(),
            Some(0),
            "backend={backend}: pytest.exit() must not be converted into an item failure: {summary}"
        );
        assert_eq!(summary["session_exit_code"].as_i64(), Some(3));

        let out_def = repo.run(&[
            "--cold",
            "-n",
            "2",
            "--backend",
            backend,
            "--llm",
            "--python",
            &repo.python,
            "test_exit_default.py",
        ]);
        assert_eq!(
            out_def.status.code(),
            Some(2),
            "backend={backend}: expected exit code 2 for default pytest.exit(), stdout={} stderr={}",
            String::from_utf8_lossy(&out_def.stdout),
            String::from_utf8_lossy(&out_def.stderr)
        );
    }

    // Verify direct-call fast path (no custom hooks) also preserves `pytest.exit()`.
    let direct_repo = TempRepo::new("pytest_exit_direct");
    let direct_sentinel = direct_repo.path.join("direct_should_not_run.txt");
    direct_repo.write(
        "test_direct_exit.py",
        &format!(
            r#"from pathlib import Path
import pytest

SENTINEL = Path({sentinel:?})

def test_01_exit():
    pytest.exit("direct stop", returncode=3)

def test_02_after():
    SENTINEL.write_text("ran", encoding="utf-8")
    assert True
"#,
            sentinel = direct_sentinel.to_string_lossy()
        ),
    );
    let direct_out = direct_repo.run(&[
        "--cold",
        "-n",
        "1",
        "--llm",
        "--python",
        &direct_repo.python,
        "test_direct_exit.py",
    ]);
    assert_eq!(direct_out.status.code(), Some(3));
    assert!(!direct_sentinel.exists());
    let direct_sum = parse_summary(&direct_out.stdout);
    assert_eq!(direct_sum["failed"].as_u64(), Some(0));
    assert_eq!(direct_sum["session_exit_code"].as_i64(), Some(3));
}

#[test]
fn session_fixture_promotion_keeps_stateful_class_methods_together() {
    let repo = TempRepo::new("stateful_cls_promo");
    repo.write(
        "conftest.py",
        r#"import pytest

@pytest.fixture(scope="session")
def shared_session_state():
    return []
"#,
    );
    repo.write(
        "test_class_promo.py",
        r#"import os
import pytest


class TestStatefulClass:
    @pytest.fixture(scope="class")
    def cls_box(self):
        return {"pid": os.getpid(), "steps": []}

    def test_01_mutates_session(self, cls_box, shared_session_state):
        shared_session_state.append("step1")
        cls_box["steps"].append(1)
        assert cls_box["steps"] == [1]

    def test_02_class_fixture_only(self, cls_box):
        assert cls_box["pid"] == os.getpid()
        assert cls_box["steps"] == [1]
        cls_box["steps"].append(2)

    def test_03_class_fixture_only_again(self, cls_box):
        assert cls_box["pid"] == os.getpid()
        assert cls_box["steps"] == [1, 2]
"#,
    );
    repo.write(
        "test_other.py",
        "def test_a():\n    assert True\n\ndef test_b():\n    assert True\n",
    );

    for backend in ["fork", "subinterp"] {
        let out = repo.run(&[
            "--cold",
            "-n",
            "4",
            "--backend",
            backend,
            "--llm",
            "--python",
            &repo.python,
        ]);
        assert_eq!(
            out.status.code(),
            Some(0),
            "backend={backend}: stateful class must not split across workers: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let sum = parse_summary(&out.stdout);
        assert_eq!(sum["passed"].as_u64(), Some(5));
        assert_eq!(sum["failed"].as_u64(), Some(0));
    }

    // Verify sharding keeps the promoted class together in a single shard.
    let mut shard_passed = 0u64;
    for shard in ["1/2", "2/2"] {
        let out = repo.run(&[
            "--cold",
            "-n",
            "2",
            "--backend",
            "fork",
            "--shard",
            shard,
            "--llm",
            "--python",
            &repo.python,
        ]);
        assert_eq!(
            out.status.code(),
            Some(0),
            "shard={shard} split stateful class: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let sum = parse_summary(&out.stdout);
        shard_passed += sum["passed"].as_u64().unwrap_or(0);
    }
    assert_eq!(shard_passed, 5);
}

#[test]
fn forked_worker_crash_diagnostics_redact_traceback_and_env_secrets() {
    let repo = TempRepo::new("crash_redact");
    let local_secret = "local_super_secret_token_99887766";
    let env_secret = "env_super_secret_password_55443322";
    let pat_secret = "sk-proj-1234567890abcdefghijklmnop123456";
    repo.write(
        "conftest.py",
        &format!(
            r#"import os

def pytest_sessionfinish(session, exitstatus):
    api_token = "{local_secret}"
    raise SystemExit(
        f"crash_leak local={{api_token}} env={{os.environ['MY_TEST_SECRET_KEY']}} pat={pat_secret}"
    )
"#
        ),
    );
    repo.write("test_one.py", "def test_a():\n    assert True\n");
    repo.write("test_two.py", "def test_b():\n    assert True\n");

    let out = repo.run_with_env(
        &[
            "--cold",
            "-n",
            "2",
            "--backend",
            "fork",
            "--python",
            &repo.python,
        ],
        &[("MY_TEST_SECRET_KEY", env_secret)],
    );
    assert_ne!(
        out.status.code(),
        Some(0),
        "expected abnormal worker crash failure"
    );
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        combined.contains("[REDACTED]"),
        "expected redacted marker in worker crash output: {combined}"
    );
    assert!(
        !combined.contains(local_secret),
        "local traceback secret leaked in crash diagnostics: {combined}"
    );
    assert!(
        !combined.contains(env_secret),
        "environment secret leaked in crash diagnostics: {combined}"
    );
    assert!(
        !combined.contains(pat_secret),
        "token pattern secret leaked in crash diagnostics: {combined}"
    );
}

#[test]
fn dynamic_host_fixed_port_detection_pins_server_even_with_ephemeral_probe() {
    let repo = TempRepo::new("dyn_host_port");
    // 1. Direct unit check on `_fn_has_fixed_port_server` bytecode scanner.
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let src_dir = manifest_dir.join("src");
    let probe_script = format!(
        r#"import os, socket, sys
from http.server import BaseHTTPRequestHandler, HTTPServer
sys.path.insert(0, {src_dir:?})
import zygote_host as zh

def fx_dyn_fixed():
    return HTTPServer((os.getenv("HOST", "127.0.0.1"), 8011), BaseHTTPRequestHandler)

def fx_dyn_fixed_plus_zero(host):
    probe = socket.socket()
    probe.bind((host, 0))
    probe.close()
    return HTTPServer((os.getenv("HOST", "127.0.0.1"), 8011), BaseHTTPRequestHandler)

def fx_subscript_fixed(hosts):
    return HTTPServer((hosts[0], 8012), BaseHTTPRequestHandler)

def fx_ephemeral_only(host):
    return HTTPServer((host, 0), BaseHTTPRequestHandler)

def fx_bind_list_fixed_and_zero():
    class Dummy:
        def __init__(self, bind=None):
            self.bind = bind
    return HTTPServer, Dummy(bind=["127.0.0.1:0", "127.0.0.1:8013"])

assert zh._fn_has_fixed_port_server(fx_dyn_fixed) is True
assert zh._fn_has_fixed_port_server(fx_dyn_fixed_plus_zero) is True
assert zh._fn_has_fixed_port_server(fx_subscript_fixed) is True
assert zh._fn_has_fixed_port_server(fx_ephemeral_only) is False
assert zh._fn_has_fixed_port_server(fx_bind_list_fixed_and_zero) is True
print("DYNAMIC_PORT_SCAN_OK")
"#,
        src_dir = src_dir.to_string_lossy()
    );
    let py_check = Command::new(&repo.python)
        .args(["-c", &probe_script])
        .output()
        .unwrap();
    assert_eq!(
        py_check.status.code(),
        Some(0),
        "dynamic host port scan check failed: stdout={} stderr={}",
        String::from_utf8_lossy(&py_check.stdout),
        String::from_utf8_lossy(&py_check.stderr)
    );
    assert!(String::from_utf8_lossy(&py_check.stdout).contains("DYNAMIC_PORT_SCAN_OK"));

    // 2. End-to-end parallel test binding a fixed port on a dynamic host alongside an ephemeral probe.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let free_port = listener.local_addr().unwrap().port();
    drop(listener);

    repo.write(
        "conftest.py",
        &format!(
            r#"import os, socket, threading
from http.server import BaseHTTPRequestHandler, HTTPServer
import pytest

class _Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b"ok")
    def log_message(self, format, *args):
        pass

@pytest.fixture(scope="session")
def dyn_host_server():
    host = os.getenv("RYJIN_DYN_BIND_HOST", "127.0.0.1")
    probe = socket.socket()
    probe.bind((host, 0))
    probe.close()
    srv = HTTPServer((os.getenv("RYJIN_DYN_BIND_HOST", "127.0.0.1"), {free_port}), _Handler)
    t = threading.Thread(target=srv.serve_forever, daemon=True)
    t.start()
    try:
        yield srv.server_address[1]
    finally:
        srv.shutdown()
        srv.server_close()
"#
        ),
    );
    repo.write(
        "test_srv_a.py",
        &format!("def test_a(dyn_host_server):\n    assert dyn_host_server == {free_port}\n"),
    );
    repo.write(
        "test_srv_b.py",
        &format!("def test_b(dyn_host_server):\n    assert dyn_host_server == {free_port}\n"),
    );

    let out = repo.run(&[
        "--cold",
        "-n",
        "2",
        "--backend",
        "fork",
        "--llm",
        "--python",
        &repo.python,
    ]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "dynamic host fixed-port server must be pinned to worker 0: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let sum = parse_summary(&out.stdout);
    assert_eq!(sum["passed"].as_u64(), Some(2));
    assert_eq!(sum["failed"].as_u64(), Some(0));
}
