//! Regression tests verifying collection-time and runtime `PYTEST_XDIST_*`
//! parity across backends and keeping auxiliary blocking-I/O worker IDs within
//! `0 .. requested_workers - 1`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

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
            "ryjin_v057_xdist_{prefix}_{}_{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        let python = std::env::var("RYJIN_TEST_PYTHON")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
                for rel in [".venv/bin/python", ".venv/Scripts/python.exe"] {
                    let cand = repo_root.join(rel);
                    if cand.exists()
                        && Command::new(&cand)
                            .args(["-c", "import pytest"])
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .status()
                            .map(|s| s.success())
                            .unwrap_or(false)
                    {
                        return cand.to_string_lossy().to_string();
                    }
                }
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
        Command::new(env!("CARGO_BIN_EXE_ryjin"))
            .arg("--root")
            .arg(&self.path)
            .arg("--python")
            .arg(&self.python)
            .args(args)
            .current_dir(&self.path)
            .env_remove("PYTEST_ADDOPTS")
            .env_remove("PYTEST_XDIST_WORKER")
            .env_remove("PYTEST_XDIST_WORKER_COUNT")
            .env_remove("PYTEST_XDIST_TESTRUNUID")
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        if self.stop_daemon {
            let _ = Command::new(env!("CARGO_BIN_EXE_ryjin"))
                .arg("--root")
                .arg(&self.path)
                .args(["daemon", "stop"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn is_valid_hex32(s: &str) -> bool {
    s.len() == 32 && s.chars().all(|c| c.is_ascii_hexdigit())
}

fn parse_worker_idx(wid: &str) -> Option<usize> {
    wid.strip_prefix("gw")?.parse::<usize>().ok()
}

fn check_case_records(repo: &TempRepo, expected_n: usize, label: &str) {
    let cf_records: Vec<serde_json::Value> =
        fs::read_to_string(repo.path.join("conftest_events.jsonl"))
            .unwrap_or_else(|e| panic!("{label}: missing conftest_events.jsonl: {e}"))
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
    assert!(
        !cf_records.is_empty(),
        "{label}: empty conftest_events.jsonl"
    );

    let mod_records: Vec<serde_json::Value> =
        fs::read_to_string(repo.path.join("module_events.jsonl"))
            .unwrap_or_else(|e| panic!("{label}: missing module_events.jsonl: {e}"))
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
    assert!(
        !mod_records.is_empty(),
        "{label}: empty module_events.jsonl"
    );

    let run_records: Vec<serde_json::Value> =
        fs::read_to_string(repo.path.join("run_events.jsonl"))
            .unwrap_or_else(|e| panic!("{label}: missing run_events.jsonl: {e}"))
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
    assert_eq!(
        run_records.len(),
        4,
        "{label}: expected 4 test records: {run_records:?}"
    );

    if expected_n == 1 {
        for r in cf_records.iter().chain(&mod_records).chain(&run_records) {
            assert!(r["wid"].is_null(), "{label}: expected wid=None: {r}");
            assert!(r["cnt"].is_null(), "{label}: expected cnt=None: {r}");
            assert!(r["uid"].is_null(), "{label}: expected uid=None: {r}");
            if r.get("has_wi").is_some() {
                assert_eq!(r["has_wi"], false, "{label}: expected no workerinput: {r}");
            }
        }
        return;
    }

    let expected_cnt = expected_n.to_string();
    let mut uids = std::collections::BTreeSet::new();
    for r in cf_records.iter().chain(&mod_records) {
        let wid = r["wid"]
            .as_str()
            .unwrap_or_else(|| panic!("{label}: missing wid: {r}"));
        let idx = parse_worker_idx(wid).unwrap_or_else(|| panic!("{label}: bad wid {wid}: {r}"));
        assert!(
            idx < expected_n,
            "{label}: import/config wid out of range: {wid}"
        );
        assert_eq!(
            r["cnt"].as_str(),
            Some(expected_cnt.as_str()),
            "{label}: bad cnt: {r}"
        );
        let uid = r["uid"]
            .as_str()
            .unwrap_or_else(|| panic!("{label}: missing uid: {r}"));
        assert!(is_valid_hex32(uid), "{label}: bad uid {uid}: {r}");
        uids.insert(uid.to_string());
    }
    for r in &run_records {
        let wid = r["wid"]
            .as_str()
            .unwrap_or_else(|| panic!("{label}: missing run wid: {r}"));
        let idx =
            parse_worker_idx(wid).unwrap_or_else(|| panic!("{label}: bad run wid {wid}: {r}"));
        assert!(idx < expected_n, "{label}: runtime wid out of range: {wid}");
        assert_eq!(
            r["cnt"].as_str(),
            Some(expected_cnt.as_str()),
            "{label}: bad run cnt: {r}"
        );
        let uid = r["uid"]
            .as_str()
            .unwrap_or_else(|| panic!("{label}: missing run uid: {r}"));
        assert!(is_valid_hex32(uid), "{label}: bad run uid {uid}: {r}");
        assert_eq!(
            r["fixture_uid"].as_str(),
            Some(uid),
            "{label}: fixture testrun_uid mismatch: {r}"
        );
        assert_eq!(r["has_wi"], true, "{label}: expected workerinput: {r}");
        assert_eq!(
            r["wi_cnt"].as_u64(),
            Some(expected_n as u64),
            "{label}: bad workerinput workercount: {r}"
        );
        uids.insert(uid.to_string());
    }
    assert_eq!(
        uids.len(),
        1,
        "{label}: expected identical PYTEST_XDIST_TESTRUNUID across import, configure, and run: {uids:?}"
    );
}

fn clear_logs(repo: &TempRepo) {
    for name in [
        "conftest_events.jsonl",
        "module_events.jsonl",
        "run_events.jsonl",
    ] {
        let _ = fs::remove_file(repo.path.join(name));
    }
}

#[test]
fn collection_and_runtime_xdist_env_parity_across_backends() {
    let mut repo = TempRepo::new("parity");
    repo.stop_daemon = true;
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"demo\"\nversion = \"0\"\n",
    );
    repo.write("pkg/__init__.py", "");
    repo.write("tests/__init__.py", "");
    repo.write(
        "pkg/loader.py",
        r#"
import json
import os
from pathlib import Path

IMPORT_SNAP = {
    "wid": os.environ.get("PYTEST_XDIST_WORKER"),
    "cnt": os.environ.get("PYTEST_XDIST_WORKER_COUNT"),
    "uid": os.environ.get("PYTEST_XDIST_TESTRUNUID"),
}
Path("module_events.jsonl").open("a", encoding="utf-8").write(json.dumps(IMPORT_SNAP) + "\n")
"#,
    );
    repo.write(
        "tests/conftest.py",
        r#"
import json
import os
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

def _record(kind, **extra):
    payload = {
        "kind": kind,
        "wid": os.environ.get("PYTEST_XDIST_WORKER"),
        "cnt": os.environ.get("PYTEST_XDIST_WORKER_COUNT"),
        "uid": os.environ.get("PYTEST_XDIST_TESTRUNUID"),
        **extra,
    }
    with (ROOT / "conftest_events.jsonl").open("a", encoding="utf-8") as fh:
        fh.write(json.dumps(payload) + "\n")

_record("conftest_import")

def pytest_configure(config):
    _record("pytest_configure", has_wi=hasattr(config, "workerinput"))
"#,
    );
    repo.write(
        "tests/test_env.py",
        r#"
import json
import os
from pathlib import Path
import pkg.loader  # noqa: F401

ROOT = Path(__file__).resolve().parent.parent

def _emit(pytestconfig, testrun_uid):
    wi = getattr(pytestconfig, "workerinput", None)
    payload = {
        "wid": os.environ.get("PYTEST_XDIST_WORKER"),
        "cnt": os.environ.get("PYTEST_XDIST_WORKER_COUNT"),
        "uid": os.environ.get("PYTEST_XDIST_TESTRUNUID"),
        "fixture_uid": testrun_uid,
        "has_wi": wi is not None,
        "wi_cnt": wi["workercount"] if isinstance(wi, dict) else None,
    }
    with (ROOT / "run_events.jsonl").open("a", encoding="utf-8") as fh:
        fh.write(json.dumps(payload) + "\n")

def test_1(pytestconfig, testrun_uid):
    _emit(pytestconfig, testrun_uid)

def test_2(pytestconfig, testrun_uid):
    _emit(pytestconfig, testrun_uid)

def test_3(pytestconfig, testrun_uid):
    _emit(pytestconfig, testrun_uid)

def test_4(pytestconfig, testrun_uid):
    _emit(pytestconfig, testrun_uid)
"#,
    );

    let cold_backends: &[&str] = if cfg!(unix) {
        &["auto", "fork", "spawn"]
    } else {
        &["auto", "spawn"]
    };
    for backend in cold_backends {
        clear_logs(&repo);
        let out = repo.run(&["--cold", "--backend", backend, "-n", "4", "tests"]);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(0),
            "backend={backend}\nstdout={stdout}\nstderr={stderr}"
        );
        check_case_records(&repo, 4, &format!("cold-{backend}-n4"));

        clear_logs(&repo);
        let out1 = repo.run(&["--cold", "--backend", backend, "-n", "1", "tests"]);
        let stdout1 = String::from_utf8_lossy(&out1.stdout);
        let stderr1 = String::from_utf8_lossy(&out1.stderr);
        assert_eq!(
            out1.status.code(),
            Some(0),
            "backend={backend}\nstdout={stdout1}\nstderr={stderr1}"
        );
        check_case_records(&repo, 1, &format!("cold-{backend}-n1"));
    }

    // Warm daemon transitions `-n 4` -> `-n 1` -> `-n 2` must refresh collection-time env cleanly.
    for n in [4usize, 1, 2] {
        clear_logs(&repo);
        let n_str = n.to_string();
        let out = repo.run(&["--warm", "-n", &n_str, "tests"]);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(0),
            "warm n={n}\nstdout={stdout}\nstderr={stderr}"
        );
        check_case_records(&repo, n, &format!("warm-n{n}"));
    }
}

#[cfg(unix)]
#[test]
fn auxiliary_blocking_io_lane_never_emits_out_of_range_worker_ids() {
    let repo = TempRepo::new("io_lane_bounds");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"demo\"\nversion = \"0\"\n",
    );
    repo.write("pkg/__init__.py", "");
    repo.write("tests/__init__.py", "");
    repo.write(
        "pkg/xdist_helper.py",
        r#"
import os

def read_xdist():
    return (
        os.environ.get("PYTEST_XDIST_WORKER"),
        os.environ.get("PYTEST_XDIST_WORKER_COUNT"),
    )
"#,
    );
    repo.write(
        "tests/conftest.py",
        r#"
import json
import os
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

def benign_helper(port):
    return port > 0

def _unused_xdist_mode():
    return os.environ.get("PYTEST_XDIST_WORKER")

def pytest_sessionfinish(session, exitstatus):
    payload = {
        "pid": os.getpid(),
        "wid": os.environ.get("PYTEST_XDIST_WORKER"),
        "cnt": os.environ.get("PYTEST_XDIST_WORKER_COUNT"),
    }
    with (ROOT / "sf_workers.jsonl").open("a", encoding="utf-8") as fh:
        fh.write(json.dumps(payload) + "\n")
"#,
    );
    repo.write(
        "tests/test_cpu.py",
        r#"
import time
import pytest

@pytest.mark.parametrize("idx", list(range(8)))
def test_cpu(idx):
    time.sleep(0.15)
"#,
    );
    repo.write(
        "tests/test_http_blocking.py",
        r#"
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import pytest
from tests.conftest import benign_helper

class _Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b"ok")

    def log_message(self, format, *args):
        pass

@pytest.fixture
def local_server():
    server = ThreadingHTTPServer(("127.0.0.1", 0), _Handler)
    th = threading.Thread(target=server.serve_forever, daemon=True)
    th.start()
    yield server
    server.shutdown()
    th.join()
    server.server_close()

@pytest.mark.parametrize("idx", list(range(6)))
def test_http_wait(local_server, idx):
    assert benign_helper(local_server.server_port)
    time.sleep(0.05)
"#,
    );
    repo.write(
        "tests/test_xdist_http.py",
        r#"
import json
import os
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import pytest
from pkg.xdist_helper import read_xdist

ROOT = Path(__file__).resolve().parent.parent

class _Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b"ok")

    def log_message(self, format, *args):
        pass

@pytest.mark.parametrize("idx", list(range(4)))
def test_xdist_consumer(idx):
    server = ThreadingHTTPServer(("127.0.0.1", 0), _Handler)
    th = threading.Thread(target=server.serve_forever, daemon=True)
    th.start()
    try:
        wid, cnt = read_xdist()
        start = time.monotonic()
        time.sleep(0.08)
        end = time.monotonic()
        ev = {"pid": os.getpid(), "wid": wid, "cnt": cnt, "start": start, "end": end}
        (ROOT / f"xdist_ev_{os.getpid()}_{idx}.json").write_text(json.dumps(ev), encoding="utf-8")
    finally:
        server.shutdown()
        th.join()
        server.server_close()
"#,
    );

    let out = repo.run(&["--cold", "-n", "4", "--dist=worksteal", "tests"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout={stdout}\nstderr={stderr}"
    );

    let sf_rows: Vec<serde_json::Value> = fs::read_to_string(repo.path.join("sf_workers.jsonl"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let distinct_pids: std::collections::BTreeSet<i64> =
        sf_rows.iter().filter_map(|r| r["pid"].as_i64()).collect();
    assert!(
        distinct_pids.len() >= 5,
        "expected auxiliary blocking-I/O workers (>= 5 PIDs), got {sf_rows:?}"
    );
    let mut gw0_count = 0usize;
    for r in &sf_rows {
        let wid = r["wid"]
            .as_str()
            .unwrap_or_else(|| panic!("missing wid: {r}"));
        let idx = parse_worker_idx(wid).unwrap_or_else(|| panic!("bad wid {wid}: {r}"));
        assert!(idx < 4, "out-of-range worker id emitted: {r}");
        assert_eq!(r["cnt"].as_str(), Some("4"), "unexpected worker count: {r}");
        if wid == "gw0" {
            gw0_count += 1;
        }
    }
    assert_eq!(
        gw0_count, 1,
        "gw0 must appear in pytest_sessionfinish exactly once: {sf_rows:?}"
    );

    let mut xdist_evs = Vec::new();
    for entry in fs::read_dir(&repo.path).unwrap() {
        let p = entry.unwrap().path();
        if let Some(name) = p.file_name().and_then(|n| n.to_str())
            && name.starts_with("xdist_ev_")
        {
            let v: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(p).unwrap()).unwrap();
            xdist_evs.push(v);
        }
    }
    assert_eq!(
        xdist_evs.len(),
        4,
        "expected 4 xdist event files: {xdist_evs:?}"
    );
    for i in 0..xdist_evs.len() {
        let a = &xdist_evs[i];
        let a_wid = a["wid"].as_str().unwrap();
        let a_idx = parse_worker_idx(a_wid).unwrap();
        assert!(a_idx < 4, "xdist consumer got out-of-range wid: {a}");
        assert_eq!(
            a["cnt"].as_str(),
            Some("4"),
            "xdist consumer got bad cnt: {a}"
        );
        for b in &xdist_evs[i + 1..] {
            if a["wid"] == b["wid"] && a["pid"] != b["pid"] {
                let a_s = a["start"].as_f64().unwrap();
                let a_e = a["end"].as_f64().unwrap();
                let b_s = b["start"].as_f64().unwrap();
                let b_e = b["end"].as_f64().unwrap();
                assert!(
                    a_e <= b_s || b_e <= a_s,
                    "duplicate concurrent worker ID across xdist consumers: a={a}, b={b}"
                );
            }
        }
    }
}
