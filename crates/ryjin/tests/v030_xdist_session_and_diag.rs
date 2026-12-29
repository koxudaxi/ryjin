//! Integration tests for parallel non-autouse session fixtures, cold unmeasured scheduling,
//! first-party conftest report header/terminal summary hooks, PEP 734 fallback diagnostics,
//! `daemon list` root reporting, `doctor --compat` hook/plugin audits, and `ryjin run --help`.

use serde_json::Value;
use std::collections::BTreeSet;
use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempRepo {
    path: PathBuf,
    python: String,
    stop_daemon: bool,
}

impl TempRepo {
    fn new(prefix: &str, stop_daemon: bool) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "ryjin_sess_diag_{prefix}_{}_{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        let python = std::env::var("RYJIN_TEST_PYTHON")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                let bench_py = Path::new("/Users/koudai/dcg-remote/bench/.venv/bin/python");
                if bench_py.exists() && Command::new(bench_py).arg("--version").output().is_ok() {
                    bench_py.to_string_lossy().to_string()
                } else if cfg!(windows) {
                    "python".to_string()
                } else {
                    "python3".to_string()
                }
            });
        Self {
            path,
            python,
            stop_daemon,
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

    fn run(&self, args: &[&str]) -> std::process::Output {
        Command::new(Self::bin())
            .arg("--root")
            .arg(&self.path)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .expect("failed to run ryjin")
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        if self.stop_daemon {
            let _ = Command::new(Self::bin())
                .arg("--root")
                .arg(&self.path)
                .args(["daemon", "stop"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn parse_summary(stdout: &[u8]) -> Value {
    let text = String::from_utf8_lossy(stdout);
    text.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|v| v["t"] == "summary")
        .unwrap_or_else(|| panic!("missing summary JSONL in stdout:\n{text}"))
}

fn python_minor_version(python: &str) -> Option<(u32, u32)> {
    let out = Command::new(python)
        .args([
            "-c",
            "import sys; print(f'{sys.version_info.major}.{sys.version_info.minor}')",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&out.stdout);
    let (maj, min) = raw.trim().split_once('.')?;
    Some((maj.parse().ok()?, min.parse().ok()?))
}

#[test]
fn non_autouse_session_fixtures_parallelize_while_xdist_group_and_fixed_port_pin() {
    // 1. Non-autouse session fixtures distribute across parallel workers (24 x 0.25s + 1 plain).
    let repo = TempRepo::new("sess_parallel", false);
    repo.write(
        "conftest.py",
        r#"
import pathlib
import pytest

_SETUP_COUNT = 0

@pytest.fixture(scope="session")
def shared_client(worker_id):
    global _SETUP_COUNT
    _SETUP_COUNT += 1
    assert _SETUP_COUNT == 1, f"session fixture re-initialized {_SETUP_COUNT} times on {worker_id}"
    with pathlib.Path("session_workers.log").open("a", encoding="utf-8") as fh:
        fh.write(f"{worker_id}\n")
    return {"worker": worker_id}
"#,
    );
    repo.write(
        "tests/test_sess_par.py",
        r#"
import time
import pytest

@pytest.mark.parametrize("i", range(24))
def test_with_session_fixture(shared_client, i):
    time.sleep(0.25)
    assert shared_client["worker"].startswith("gw")

def test_plain_without_session():
    assert True
"#,
    );

    let t0 = Instant::now();
    let out = repo.run(&["--cold", "-n", "4", "--llm", "--python", &repo.python]);
    let elapsed_s = t0.elapsed().as_secs_f64();
    assert!(
        out.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let sum = parse_summary(&out.stdout);
    assert_eq!(sum["passed"].as_u64(), Some(25));
    assert_eq!(sum["failed"].as_u64(), Some(0));
    let workers: BTreeSet<String> = fs::read_to_string(repo.path.join("session_workers.log"))
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert!(
        workers.len() >= 2,
        "expected non-autouse session fixture to distribute across multiple workers, got {workers:?}"
    );
    let limit_s = if cfg!(windows) { 5.5 } else { 4.8 };
    assert!(
        elapsed_s < limit_s,
        "expected 24 x 0.25s session-fixture tests on -n 4 to beat serial 6.0s, took {elapsed_s:.2}s"
    );

    // 2. `@pytest.mark.xdist_group` items stay together on one worker even when using session fixtures.
    let grp = TempRepo::new("sess_xdist_group", false);
    grp.write(
        "conftest.py",
        r#"
import pytest

@pytest.fixture(scope="session")
def client():
    return "ok"
"#,
    );
    grp.write(
        "tests/test_group.py",
        r#"
import pathlib
import time
import pytest

@pytest.mark.xdist_group("serial_bucket")
@pytest.mark.parametrize("i", range(4))
def test_grouped(client, worker_id, i):
    time.sleep(0.04)
    with pathlib.Path("group_workers.log").open("a", encoding="utf-8") as fh:
        fh.write(f"{worker_id}\n")
    assert client == "ok"

def test_other_1():
    assert True

def test_other_2():
    assert True
"#,
    );
    let grp_out = grp.run(&["--cold", "-n", "4", "--llm", "--python", &grp.python]);
    assert!(
        grp_out.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&grp_out.stdout),
        String::from_utf8_lossy(&grp_out.stderr),
    );
    let grp_workers: BTreeSet<String> = fs::read_to_string(grp.path.join("group_workers.log"))
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        grp_workers.len(),
        1,
        "expected @pytest.mark.xdist_group items on one worker, got {grp_workers:?}"
    );

    // 3. Fixed-port server session fixture pins to gw0 and avoids port collision across -n 4.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let fixed_port = listener.local_addr().unwrap().port();
    drop(listener);

    let fp = TempRepo::new("sess_fixed_port", false);
    fp.write(
        "conftest.py",
        &format!(
            r#"
import pathlib
import socket
import pytest

@pytest.fixture(scope="session")
def fixed_port_server(worker_id):
    sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    sock.bind(("127.0.0.1", {fixed_port}))
    sock.listen(1)
    with pathlib.Path("fixed_workers.log").open("a", encoding="utf-8") as fh:
        fh.write(f"{{worker_id}}\n")
    try:
        yield {fixed_port}
    finally:
        sock.close()
"#
        ),
    );
    fp.write(
        "tests/test_fixed.py",
        r#"
import time
import pytest

@pytest.mark.parametrize("i", range(4))
def test_hits_fixed_port(fixed_port_server, i):
    time.sleep(0.03)
    assert fixed_port_server > 0

def test_independent_a():
    assert True

def test_independent_b():
    assert True
"#,
    );
    let fp_out = fp.run(&["--cold", "-n", "4", "--llm", "--python", &fp.python]);
    assert!(
        fp_out.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&fp_out.stdout),
        String::from_utf8_lossy(&fp_out.stderr),
    );
    assert_eq!(parse_summary(&fp_out.stdout)["passed"].as_u64(), Some(6));
    let fp_workers: BTreeSet<String> = fs::read_to_string(fp.path.join("fixed_workers.log"))
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        fp_workers,
        BTreeSet::from(["gw0".to_string()]),
        "expected fixed-port session fixture pinned to gw0, got {fp_workers:?}"
    );
}

#[test]
fn session_server_fixture_with_module_constant_port_pins_to_gw0() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let const_port = listener.local_addr().unwrap().port();
    drop(listener);

    let repo = TempRepo::new("sess_const_port", false);
    repo.write(
        "conftest.py",
        &format!(
            r#"
import pathlib
import socket
import pytest

PORT = {const_port}

@pytest.fixture(scope="session")
def const_port_server(worker_id):
    sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    sock.bind(("127.0.0.1", PORT))
    sock.listen()
    with pathlib.Path("const_workers.log").open("a", encoding="utf-8") as fh:
        fh.write(f"{{worker_id}}\n")
    try:
        yield PORT
    finally:
        sock.close()
"#
        ),
    );
    repo.write(
        "tests/test_const_port.py",
        r#"
import time
import pytest

@pytest.mark.parametrize("i", range(8))
def test_uses_const_port(const_port_server, i):
    time.sleep(0.02)
    assert const_port_server > 0

def test_independent_one():
    assert True

def test_independent_two():
    assert True
"#,
    );

    let out = repo.run(&["--cold", "-n", "4", "--llm", "--python", &repo.python]);
    assert!(
        out.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert_eq!(parse_summary(&out.stdout)["passed"].as_u64(), Some(10));
    let workers: BTreeSet<String> = fs::read_to_string(repo.path.join("const_workers.log"))
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        workers,
        BTreeSet::from(["gw0".to_string()]),
        "expected module-constant fixed-port session fixture pinned to gw0, got {workers:?}"
    );

    #[cfg(unix)]
    {
        let _ = fs::remove_file(repo.path.join("const_workers.log"));
        let fork_out = repo.run(&[
            "--cold",
            "--backend",
            "fork",
            "-n",
            "4",
            "--llm",
            "--python",
            &repo.python,
        ]);
        assert!(
            fork_out.status.success(),
            "fork stdout={} stderr={}",
            String::from_utf8_lossy(&fork_out.stdout),
            String::from_utf8_lossy(&fork_out.stderr),
        );
        assert_eq!(parse_summary(&fork_out.stdout)["passed"].as_u64(), Some(10));
        let fork_workers: BTreeSet<String> =
            fs::read_to_string(repo.path.join("const_workers.log"))
                .unwrap()
                .lines()
                .map(str::to_string)
                .collect();
        assert_eq!(
            fork_workers,
            BTreeSet::from(["gw0".to_string()]),
            "expected module-constant fixed-port session fixture pinned to gw0 on fork, got {fork_workers:?}"
        );
    }
}

#[test]
fn cold_unmeasured_parametrized_suite_parallelizes_without_duration_cache() {
    let repo = TempRepo::new("cold_sched", false);
    repo.write(
        "tests/test_cold_param.py",
        r#"
import time
import pytest

@pytest.mark.parametrize("i", range(24))
def test_slow_case(i):
    time.sleep(0.25)
    assert i >= 0
"#,
    );
    assert!(
        !repo
            .path
            .join(".ryjin_cache")
            .join("durations_v1.json")
            .exists()
    );

    let t0 = Instant::now();
    let out = repo.run(&["--cold", "-n", "6", "--llm", "--python", &repo.python]);
    let elapsed_s = t0.elapsed().as_secs_f64();
    assert!(
        out.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let sum = parse_summary(&out.stdout);
    assert_eq!(sum["passed"].as_u64(), Some(24));
    assert_eq!(sum["failed"].as_u64(), Some(0));
    let limit_s = if cfg!(windows) { 5.3 } else { 4.5 };
    assert!(
        elapsed_s < limit_s,
        "expected 24 x 0.25s cold unmeasured parametrized items on -n 6 to beat serial 6.0s, took {elapsed_s:.2}s"
    );
}

#[test]
fn first_party_conftest_report_header_and_terminal_summary_render_in_human_mode() {
    let repo = TempRepo::new("conftest_hooks", false);
    repo.write(
        "conftest.py",
        r#"
def pytest_report_header(config, start_path):
    return [
        "RYJIN_HDR_MARKER: first-party",
        f"RYJIN_HDR_ROOT={start_path.name}",
    ]

def pytest_terminal_summary(terminalreporter, exitstatus, config):
    terminalreporter.section("custom plugin summary")
    terminalreporter.write("passed_seen=")
    terminalreporter.write(str(len(terminalreporter.stats.get("passed", []))))
    terminalreporter.ensure_newline()
    terminalreporter.write_line(f"RYJIN_SUM_MARKER: exit={int(exitstatus)}")
"#,
    );
    repo.write(
        "tests/test_sample.py",
        "def test_one():\n    assert 1 + 1 == 2\n\ndef test_two():\n    assert True\n",
    );

    let mut backends: Vec<&str> = if cfg!(unix) {
        vec!["auto", "fork", "spawn"]
    } else {
        vec!["auto", "spawn"]
    };
    if python_minor_version(&repo.python).is_some_and(|v| v >= (3, 14)) {
        backends.push("subinterp");
    }
    for backend in backends {
        let out = repo.run(&[
            "--cold",
            "-n",
            "2",
            "-p",
            "no:time_machine",
            "--backend",
            backend,
            "--no-progress",
            "--python",
            &repo.python,
        ]);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "backend={backend} failed: stdout={stdout} stderr={stderr}"
        );
        assert!(
            stdout.contains("RYJIN_HDR_MARKER: first-party"),
            "backend={backend} missing report header: {stdout}"
        );
        assert!(
            stdout.contains("=== custom plugin summary ==="),
            "backend={backend} missing summary section: {stdout}"
        );
        assert!(
            stdout.contains("passed_seen=2"),
            "backend={backend} missing shim stats/write output: {stdout}"
        );
        assert!(
            stdout.contains("RYJIN_SUM_MARKER: exit=0"),
            "backend={backend} missing terminal summary line: {stdout}"
        );
    }

    // `--llm` mode must remain pure JSONL without human header/summary text lines.
    let llm_out = repo.run(&["--cold", "-n", "2", "--llm", "--python", &repo.python]);
    assert!(llm_out.status.success());
    let llm_stdout = String::from_utf8_lossy(&llm_out.stdout);
    assert!(
        !llm_stdout.contains("RYJIN_HDR_MARKER"),
        "human header leaked into --llm JSONL: {llm_stdout}"
    );
    for line in llm_stdout.lines().filter(|l| !l.trim().is_empty()) {
        assert!(
            serde_json::from_str::<Value>(line).is_ok(),
            "non-JSON line in --llm output: {line}"
        );
    }
}

#[test]
fn human_summary_includes_pep734_fallback_reason() {
    let repo = TempRepo::new("fallback_reason", false);
    let Some((maj, min)) = python_minor_version(&repo.python) else {
        return;
    };
    if (maj, min) < (3, 14) {
        return;
    }

    repo.write(
        "tests/test_subinterp_fb.py",
        r#"
try:
    import concurrent.interpreters as _ci
    if _ci.get_current().id != _ci.get_main().id:
        raise ImportError("module _fake_single_phase does not support loading in subinterpreters")
except ModuleNotFoundError:
    pass

def test_runs_after_fallback():
    assert True
"#,
    );
    let out = repo.run(&[
        "--cold",
        "-n",
        "2",
        "-p",
        "no:time_machine",
        "--backend",
        "subinterp",
        "--no-progress",
        "--python",
        &repo.python,
    ]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "fallback run failed: stdout={stdout} stderr={stderr}"
    );
    assert!(
        stdout.contains("(pep734-fallback:"),
        "expected fallback reason in human summary line, got:\n{stdout}"
    );
    assert!(
        stdout.contains("_fake_single_phase"),
        "expected specific fallback reason detail in human summary line, got:\n{stdout}"
    );
}

#[test]
fn run_help_lists_extended_cli_flags() {
    let out = Command::new(TempRepo::bin())
        .args(["run", "--help"])
        .stdin(Stdio::null())
        .output()
        .expect("failed to execute ryjin run --help");
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    for flag in [
        "--dist",
        "--cov-branch",
        "--cov-config",
        "--cov-append",
        "--no-cov-on-fail",
        "--disable-warnings",
        "--import-mode",
        "--ignore-glob",
        "--deselect",
        "--basetemp",
        "--config-file",
        "--require-tests",
    ] {
        assert!(
            stdout.contains(flag),
            "`ryjin run --help` missing `{flag}`:\n{stdout}"
        );
    }
}

#[test]
fn daemon_list_prints_non_empty_repo_root() {
    let repo = TempRepo::new("daemon_root", true);
    repo.write("tests/test_ok.py", "def test_ok():\n    assert True\n");

    let run_out = repo.run(&["--warm", "-n", "1", "--llm", "--python", &repo.python]);
    assert!(
        run_out.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&run_out.stdout),
        String::from_utf8_lossy(&run_out.stderr),
    );

    let expected_root = repo
        .path
        .canonicalize()
        .unwrap_or_else(|_| repo.path.clone())
        .to_string_lossy()
        .into_owned();

    let list_human = repo.run(&["daemon", "list"]);
    assert!(list_human.status.success());
    let human_stdout = String::from_utf8_lossy(&list_human.stdout);
    assert!(
        human_stdout.contains(&format!("root={expected_root}")),
        "expected `root={expected_root}` in `ryjin daemon list` output:\n{human_stdout}"
    );

    let list_json = repo.run(&["daemon", "list", "--json"]);
    assert!(list_json.status.success());
    let daemons: Vec<Value> = serde_json::from_slice(&list_json.stdout).unwrap();
    assert!(
        daemons
            .iter()
            .any(|d| d["status"]["root"].as_str() == Some(expected_root.as_str())),
        "expected daemon status JSON to include root `{expected_root}`: {daemons:?}"
    );
}

#[test]
fn doctor_compat_detects_custom_runtest_hooks_and_unsupported_cov_plugins() {
    let repo = TempRepo::new("doctor_hooks_cov", false);
    repo.write(
        "conftest.py",
        r#"
def pytest_runtest_call(item):
    pass
"#,
    );
    repo.write(
        "pyproject.toml",
        r#"
[tool.coverage.run]
source = ["pkg"]
plugins = ["covdefaults", "django_coverage_plugin"]
"#,
    );
    repo.write("pkg/mod.py", "x = 1\n");

    let rep = ryjin::doctor::run_doctor_compat(&repo.path, Some(Path::new(&repo.python))).unwrap();
    assert!(
        rep.custom_runtest_hooks
            .iter()
            .any(|h| h == "conftest.py:pytest_runtest_call"),
        "expected custom runtest hook detected: {:?}",
        rep.custom_runtest_hooks
    );
    assert_eq!(
        rep.unsupported_cov_plugins,
        vec!["django_coverage_plugin".to_string()],
        "covdefaults should be supported while third-party plugins are flagged"
    );
    assert!(
        rep.warnings
            .iter()
            .any(|w| w.contains("pytest_runtest_call")),
        "expected warning for custom runtest hook: {:?}",
        rep.warnings
    );
    assert!(
        rep.warnings
            .iter()
            .any(|w| w.contains("django_coverage_plugin")),
        "expected warning for unsupported coverage plugin: {:?}",
        rep.warnings
    );
    let has_pytest_cov =
        ryjin::cov_config::python_has_pytest_cov(&repo.path, Some(Path::new(&repo.python)));
    if !has_pytest_cov {
        assert!(
            !rep.migration_safe,
            "migration_safe must be false when unsupported coverage plugins exist without pytest-cov"
        );
    }

    // Repo with only `covdefaults` must not report unsupported coverage plugins.
    let ok_repo = TempRepo::new("doctor_covdefaults_only", false);
    ok_repo.write(
        "pyproject.toml",
        r#"
[tool.coverage.run]
plugins = ["covdefaults"]
"#,
    );
    let ok_rep =
        ryjin::doctor::run_doctor_compat(&ok_repo.path, Some(Path::new(&ok_repo.python))).unwrap();
    assert!(ok_rep.unsupported_cov_plugins.is_empty());
    assert!(ok_rep.custom_runtest_hooks.is_empty());
}

#[test]
fn subclassed_server_config_pins_while_ephemeral_and_non_server_distribute() {
    // 1. Subclassed uvicorn-style Server/Config defaulting to a fixed port pins to gw0 under -n 4.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let fixed_port = listener.local_addr().unwrap().port();
    drop(listener);

    let repo = TempRepo::new("sess_asgi_fixed", false);
    repo.write("uvicorn/__init__.py", "");
    repo.write(
        "uvicorn/config.py",
        &format!(
            r#"
class Config:
    def __init__(self, app, host="127.0.0.1", port={fixed_port}, lifespan="off"):
        self.app = app
        self.host = host
        self.port = port
        self.lifespan = lifespan
"#
        ),
    );
    repo.write(
        "uvicorn/server.py",
        r#"
import socket
import time

class Server:
    def __init__(self, config):
        self.config = config
        self.started = False
        self.should_exit = False
        self._sock = None

    def run(self):
        sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        sock.bind((self.config.host, self.config.port))
        sock.listen(5)
        self._sock = sock
        self.started = True
        try:
            while not self.should_exit:
                time.sleep(0.005)
        finally:
            sock.close()
"#,
    );
    repo.write(
        "conftest.py",
        r#"
import pathlib
import threading
import time
import pytest
from uvicorn.config import Config
from uvicorn.server import Server

class TestServer(Server):
    @property
    def bound_port(self):
        return self._sock.getsockname()[1]

def serve_in_thread(srv):
    t = threading.Thread(target=srv.run, daemon=True)
    t.start()
    try:
        while not srv.started:
            time.sleep(1e-3)
        yield srv
    finally:
        srv.should_exit = True
        t.join(timeout=2.0)

@pytest.fixture(scope="session")
def server(worker_id):
    cfg = Config(app=object(), lifespan="off")
    srv = TestServer(config=cfg)
    with pathlib.Path("asgi_fixed_workers.log").open("a", encoding="utf-8") as fh:
        fh.write(f"{worker_id}\n")
    yield from serve_in_thread(srv)
"#,
    );
    repo.write(
        "tests/test_asgi_fixed.py",
        &format!(
            r#"
import time
import pytest

@pytest.mark.parametrize("i", range(8))
def test_uses_fixed_asgi_server(server, i):
    time.sleep(0.02)
    assert server.bound_port == {fixed_port}

def test_plain_a():
    assert True

def test_plain_b():
    assert True
"#
        ),
    );

    let out = repo.run(&["--cold", "-n", "4", "--llm", "--python", &repo.python]);
    assert!(
        out.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert_eq!(parse_summary(&out.stdout)["passed"].as_u64(), Some(10));
    let workers: BTreeSet<String> = fs::read_to_string(repo.path.join("asgi_fixed_workers.log"))
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        workers,
        BTreeSet::from(["gw0".to_string()]),
        "expected subclassed fixed-port Server/Config fixture pinned to gw0, got {workers:?}"
    );

    #[cfg(unix)]
    {
        let _ = fs::remove_file(repo.path.join("asgi_fixed_workers.log"));
        let fork_out = repo.run(&[
            "--cold",
            "--backend",
            "fork",
            "-n",
            "4",
            "--llm",
            "--python",
            &repo.python,
        ]);
        assert!(
            fork_out.status.success(),
            "fork stdout={} stderr={}",
            String::from_utf8_lossy(&fork_out.stdout),
            String::from_utf8_lossy(&fork_out.stderr),
        );
        assert_eq!(parse_summary(&fork_out.stdout)["passed"].as_u64(), Some(10));
        let fork_workers: BTreeSet<String> =
            fs::read_to_string(repo.path.join("asgi_fixed_workers.log"))
                .unwrap()
                .lines()
                .map(str::to_string)
                .collect();
        assert_eq!(
            fork_workers,
            BTreeSet::from(["gw0".to_string()]),
            "expected fork backend to pin subclassed fixed-port fixture to gw0, got {fork_workers:?}"
        );
    }

    // 2. Ephemeral `port=0` override on the same Config/Server still distributes across workers.
    let eph = TempRepo::new("sess_asgi_ephemeral", false);
    eph.write("uvicorn/__init__.py", "");
    eph.write(
        "uvicorn/config.py",
        r#"
class Config:
    def __init__(self, app, host="127.0.0.1", port=8000):
        self.app = app
        self.host = host
        self.port = port
"#,
    );
    eph.write(
        "uvicorn/server.py",
        r#"
import socket

class Server:
    def __init__(self, config):
        self.config = config
        self._sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self._sock.bind((config.host, config.port))
        self._sock.listen(5)

    @property
    def bound_port(self):
        return self._sock.getsockname()[1]

    def close(self):
        self._sock.close()
"#,
    );
    eph.write(
        "conftest.py",
        r#"
import pathlib
import pytest
from uvicorn.config import Config
from uvicorn.server import Server

class EphemeralServer(Server):
    pass

@pytest.fixture(scope="session")
def ephemeral_server(worker_id):
    cfg = Config(app=object(), host="127.0.0.1", port=0)
    srv = EphemeralServer(config=cfg)
    status_ok = 200
    with pathlib.Path("ephemeral_workers.log").open("a", encoding="utf-8") as fh:
        fh.write(f"{worker_id}\n")
    try:
        yield (srv.bound_port, status_ok)
    finally:
        srv.close()
"#,
    );
    eph.write(
        "tests/test_ephemeral.py",
        r#"
import time
import pytest

@pytest.mark.parametrize("i", range(16))
def test_ephemeral_parallel(ephemeral_server, i):
    time.sleep(0.05)
    port, code = ephemeral_server
    assert port > 0 and code == 200
"#,
    );
    let eph_out = eph.run(&["--cold", "-n", "4", "--llm", "--python", &eph.python]);
    assert!(
        eph_out.status.success(),
        "ephemeral stdout={} stderr={}",
        String::from_utf8_lossy(&eph_out.stdout),
        String::from_utf8_lossy(&eph_out.stderr),
    );
    assert_eq!(parse_summary(&eph_out.stdout)["passed"].as_u64(), Some(16));
    let eph_workers: BTreeSet<String> = fs::read_to_string(eph.path.join("ephemeral_workers.log"))
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert!(
        eph_workers.len() >= 2,
        "expected ephemeral port=0 session server to distribute across workers, got {eph_workers:?}"
    );

    // 3. Non-server session fixture referencing a class with a `port=8000` default still distributes.
    let non_srv = TempRepo::new("sess_non_server_port_attr", false);
    non_srv.write(
        "conftest.py",
        r#"
import pathlib
import pytest

class ClientOptions:
    def __init__(self, host="127.0.0.1", port=8000):
        self.host = host
        self.port = port

@pytest.fixture(scope="session")
def client_opts(worker_id):
    with pathlib.Path("non_server_workers.log").open("a", encoding="utf-8") as fh:
        fh.write(f"{worker_id}\n")
    return ClientOptions()
"#,
    );
    non_srv.write(
        "tests/test_non_server.py",
        r#"
import time
import pytest

@pytest.mark.parametrize("i", range(16))
def test_non_server_parallel(client_opts, i):
    time.sleep(0.05)
    assert client_opts.port == 8000
"#,
    );
    let ns_out = non_srv.run(&["--cold", "-n", "4", "--llm", "--python", &non_srv.python]);
    assert!(
        ns_out.status.success(),
        "non-server stdout={} stderr={}",
        String::from_utf8_lossy(&ns_out.stdout),
        String::from_utf8_lossy(&ns_out.stderr),
    );
    assert_eq!(parse_summary(&ns_out.stdout)["passed"].as_u64(), Some(16));
    let ns_workers: BTreeSet<String> =
        fs::read_to_string(non_srv.path.join("non_server_workers.log"))
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
    assert!(
        ns_workers.len() >= 2,
        "expected non-server session fixture with port=8000 class to distribute across workers, got {ns_workers:?}"
    );
}
