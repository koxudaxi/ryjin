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

fn read_events(dir: &Path, prefix: &str) -> Vec<serde_json::Value> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let p = entry.path();
        if let Some(name) = p.file_name().and_then(|n| n.to_str())
            && name.starts_with(prefix)
            && name.ends_with(".json")
        {
            let text = fs::read_to_string(&p)
                .unwrap_or_else(|e| panic!("failed to read event file {p:?}: {e}"));
            let val: serde_json::Value = serde_json::from_str(&text)
                .unwrap_or_else(|e| panic!("invalid JSON in {p:?}: {e}\n{text}"));
            out.push(val);
        }
    }
    out
}

#[cfg(unix)]
fn linux_mem_available_at_least_2048_mib() -> bool {
    if !cfg!(target_os = "linux") {
        return true;
    }
    let Ok(meminfo) = fs::read_to_string("/proc/meminfo") else {
        return false;
    };
    for line in meminfo.lines() {
        if let Some(rest) = line.strip_prefix("MemAvailable:")
            && let Some(kb) = rest
                .split_whitespace()
                .next()
                .and_then(|s| s.parse::<u64>().ok())
        {
            return kb / 1024 >= 2048;
        }
    }
    false
}

fn check_case_records(
    repo: &TempRepo,
    expected_n: usize,
    shared_parent_collection: bool,
    is_spawn: bool,
    label: &str,
) {
    let ev_dir = repo.path.join("events");
    let cf_import_records = read_events(&ev_dir, "conftest_import_");
    let cf_cfg_records = read_events(&ev_dir, "pytest_configure_");
    let mod_records = read_events(&ev_dir, "module_import_");
    let run_records = read_events(&ev_dir, "run_");
    assert!(
        !cf_import_records.is_empty(),
        "{label}: empty conftest_import events"
    );
    assert!(
        !cf_cfg_records.is_empty(),
        "{label}: empty pytest_configure events"
    );
    assert!(
        !mod_records.is_empty(),
        "{label}: empty module_import events"
    );
    assert_eq!(
        run_records.len(),
        4,
        "{label}: expected 4 test records: {run_records:?}"
    );

    if expected_n == 1 {
        for r in cf_import_records
            .iter()
            .chain(&cf_cfg_records)
            .chain(&mod_records)
            .chain(&run_records)
        {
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
    for (kind, group) in [
        ("conftest_import", &cf_import_records),
        ("pytest_configure", &cf_cfg_records),
        ("module_import", &mod_records),
    ] {
        let mut null_count = 0usize;
        let mut worker_count = 0usize;
        for r in group {
            assert_eq!(
                r["cnt"].as_str(),
                Some(expected_cnt.as_str()),
                "{label} ({kind}): bad cnt: {r}"
            );
            let uid = r["uid"]
                .as_str()
                .unwrap_or_else(|| panic!("{label} ({kind}): missing uid: {r}"));
            assert!(is_valid_hex32(uid), "{label} ({kind}): bad uid {uid}: {r}");
            uids.insert(uid.to_string());
            if shared_parent_collection {
                assert!(
                    r["wid"].is_null(),
                    "{label} ({kind}): expected controller wid=None during shared parent collection: {r}"
                );
                null_count += 1;
            } else if r["wid"].is_null() {
                null_count += 1;
            } else {
                let wid = r["wid"].as_str().unwrap();
                let idx = parse_worker_idx(wid)
                    .unwrap_or_else(|| panic!("{label} ({kind}): bad wid {wid}: {r}"));
                assert!(
                    idx < expected_n,
                    "{label} ({kind}): import/config wid out of range: {wid}"
                );
                worker_count += 1;
            }
        }
        if is_spawn {
            assert_eq!(
                null_count, 1,
                "{label} ({kind}): expected 1 coordinator record with wid=None: {group:?}"
            );
            assert_eq!(
                worker_count, expected_n,
                "{label} ({kind}): expected {expected_n} spawn worker records: {group:?}"
            );
        }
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
    let _ = fs::remove_dir_all(repo.path.join("events"));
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
import uuid
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
EV_DIR = ROOT / "events"
EV_DIR.mkdir(parents=True, exist_ok=True)
IMPORT_SNAP = {
    "wid": os.environ.get("PYTEST_XDIST_WORKER"),
    "cnt": os.environ.get("PYTEST_XDIST_WORKER_COUNT"),
    "uid": os.environ.get("PYTEST_XDIST_TESTRUNUID"),
}
(EV_DIR / f"module_import_{os.getpid()}_{uuid.uuid4().hex}.json").write_text(
    json.dumps(IMPORT_SNAP), encoding="utf-8"
)
"#,
    );
    repo.write(
        "tests/conftest.py",
        r#"
import json
import os
import uuid
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
EV_DIR = ROOT / "events"

def _record(kind, **extra):
    EV_DIR.mkdir(parents=True, exist_ok=True)
    payload = {
        "kind": kind,
        "wid": os.environ.get("PYTEST_XDIST_WORKER"),
        "cnt": os.environ.get("PYTEST_XDIST_WORKER_COUNT"),
        "uid": os.environ.get("PYTEST_XDIST_TESTRUNUID"),
        **extra,
    }
    (EV_DIR / f"{kind}_{os.getpid()}_{uuid.uuid4().hex}.json").write_text(
        json.dumps(payload), encoding="utf-8"
    )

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
import uuid
from pathlib import Path
import pkg.loader  # noqa: F401

ROOT = Path(__file__).resolve().parent.parent
EV_DIR = ROOT / "events"

def _emit(pytestconfig, testrun_uid):
    EV_DIR.mkdir(parents=True, exist_ok=True)
    wi = getattr(pytestconfig, "workerinput", None)
    payload = {
        "wid": os.environ.get("PYTEST_XDIST_WORKER"),
        "cnt": os.environ.get("PYTEST_XDIST_WORKER_COUNT"),
        "uid": os.environ.get("PYTEST_XDIST_TESTRUNUID"),
        "fixture_uid": testrun_uid,
        "has_wi": wi is not None,
        "wi_cnt": wi["workercount"] if isinstance(wi, dict) else None,
    }
    (EV_DIR / f"run_{os.getpid()}_{uuid.uuid4().hex}.json").write_text(
        json.dumps(payload), encoding="utf-8"
    )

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
        check_case_records(
            &repo,
            4,
            *backend == "fork",
            *backend == "spawn",
            &format!("cold-{backend}-n4"),
        );

        clear_logs(&repo);
        let out1 = repo.run(&["--cold", "--backend", backend, "-n", "1", "tests"]);
        let stdout1 = String::from_utf8_lossy(&out1.stdout);
        let stderr1 = String::from_utf8_lossy(&out1.stderr);
        assert_eq!(
            out1.status.code(),
            Some(0),
            "backend={backend}\nstdout={stdout1}\nstderr={stderr1}"
        );
        check_case_records(&repo, 1, false, false, &format!("cold-{backend}-n1"));
    }

    // Warm daemon transitions `-n 4` -> `-n 1` -> `-n 2` must refresh collection-time env cleanly.
    // Pass `--basetemp` so async post-response standby prewarm does not race with `clear_logs()`.
    for n in [4usize, 1, 2] {
        clear_logs(&repo);
        let n_str = n.to_string();
        let bt = repo.path.join(format!("bt_warm_{n}"));
        let bt_str = bt.to_string_lossy().to_string();
        let out = repo.run(&["--warm", "-n", &n_str, "--basetemp", &bt_str, "tests"]);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(0),
            "warm n={n}\nstdout={stdout}\nstderr={stderr}"
        );
        check_case_records(&repo, n, false, false, &format!("warm-n{n}"));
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
import uuid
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
    (ROOT / f"sf_ev_{os.getpid()}_{uuid.uuid4().hex}.json").write_text(
        json.dumps(payload), encoding="utf-8"
    )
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

    let out = repo.run(&[
        "--cold",
        "-n",
        "4",
        "--io-workers=2",
        "--dist=worksteal",
        "tests",
    ]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout={stdout}\nstderr={stderr}"
    );

    let sf_rows = read_events(&repo.path, "sf_ev_");
    let distinct_pids: std::collections::BTreeSet<i64> =
        sf_rows.iter().filter_map(|r| r["pid"].as_i64()).collect();
    if linux_mem_available_at_least_2048_mib() {
        assert!(
            distinct_pids.len() >= 5,
            "expected auxiliary blocking-I/O workers (>= 5 PIDs), got {sf_rows:?}"
        );
    }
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

#[cfg(unix)]
#[test]
fn fork_collection_preserves_controller_identity_for_cached_module_globals() {
    let repo = TempRepo::new("fork_mod_wid");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"demo\"\nversion = \"0\"\n",
    );
    repo.write(
        "tests/test_cached_wid.py",
        r#"
import os
import time
import pytest

MOD_WID = os.getenv("PYTEST_XDIST_WORKER")
MOD_CNT = os.getenv("PYTEST_XDIST_WORKER_COUNT")

@pytest.mark.parametrize("idx", list(range(12)))
def test_cached_identity(worker_id, idx):
    assert MOD_WID is None, f"shared parent import leaked worker id {MOD_WID!r}"
    assert MOD_CNT == "4", f"unexpected import-time worker count {MOD_CNT!r}"
    assert os.getenv("PYTEST_XDIST_WORKER") == worker_id
    time.sleep(0.02)
"#,
    );

    let out = repo.run(&["--cold", "--backend", "fork", "-n", "4", "tests"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout={stdout}\nstderr={stderr}"
    );
}

#[cfg(unix)]
#[test]
fn conftest_imported_helper_multihop_and_sessionfinish_lifetime_isolation() {
    let repo = TempRepo::new("cf_multihop_sf");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"demo\"\nversion = \"0\"\n",
    );
    repo.write("pkg/__init__.py", "");
    repo.write("tests/__init__.py", "");
    repo.write(
        "pkg/identity.py",
        r#"
import os

def read_xdist():
    return os.environ["PYTEST_XDIST_WORKER"]

def read_xdist_opt():
    return os.environ.get("PYTEST_XDIST_WORKER")
"#,
    );
    repo.write(
        "pkg/locks.py",
        r#"
import os
from pathlib import Path
from pkg.identity import read_xdist

def claim_worker_lock(root: Path) -> Path:
    wid = read_xdist()
    p = root / f"{wid}.lock"
    fd = os.open(p, os.O_CREAT | os.O_EXCL | os.O_WRONLY)
    os.write(fd, str(os.getpid()).encode("ascii"))
    os.close(fd)
    return p

def release_worker_lock(path: Path) -> None:
    path.unlink(missing_ok=True)
"#,
    );
    repo.write(
        "tests/conftest.py",
        r#"
import json
import os
import time
import uuid
from pathlib import Path
import pytest
from pkg.locks import claim_worker_lock, release_worker_lock

ROOT = Path(__file__).resolve().parent.parent

@pytest.fixture
def worker_lock():
    p = claim_worker_lock(ROOT)
    try:
        yield p
    finally:
        release_worker_lock(p)

def pytest_sessionfinish(session, exitstatus):
    wid = os.environ.get("PYTEST_XDIST_WORKER")
    ts = time.monotonic()
    if wid:
        (ROOT / f"{wid}.finished").write_text("done", encoding="utf-8")
    payload = {
        "pid": os.getpid(),
        "wid": wid,
        "cnt": os.environ.get("PYTEST_XDIST_WORKER_COUNT"),
        "ts": ts,
    }
    (ROOT / f"sf_ev_{os.getpid()}_{uuid.uuid4().hex}.json").write_text(
        json.dumps(payload), encoding="utf-8"
    )
"#,
    );
    repo.write(
        "tests/test_conftest_locked_http.py",
        r#"
import json
import os
import threading
import time
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import pytest

ROOT = Path(__file__).resolve().parent.parent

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

@pytest.mark.parametrize("idx", list(range(8)))
def test_locked_http(worker_lock, local_server, idx):
    assert worker_lock.exists()
    time.sleep(0.05)
    ev = {"pid": os.getpid(), "end": time.monotonic(), "file": "locked"}
    (ROOT / f"end_ev_{os.getpid()}_{uuid.uuid4().hex}.json").write_text(
        json.dumps(ev), encoding="utf-8"
    )
"#,
    );
    repo.write(
        "tests/test_modlevel_xdist_http.py",
        r#"
import json
import os
import threading
import time
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import pytest
from pkg.identity import read_xdist_opt

ROOT = Path(__file__).resolve().parent.parent
WORKER = read_xdist_opt()

class _Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b"ok")

    def log_message(self, format, *args):
        pass

@pytest.mark.parametrize("idx", list(range(4)))
def test_modlevel_http(idx):
    server = ThreadingHTTPServer(("127.0.0.1", 0), _Handler)
    th = threading.Thread(target=server.serve_forever, daemon=True)
    th.start()
    try:
        assert WORKER is None
        time.sleep(0.05)
        ev = {"pid": os.getpid(), "end": time.monotonic(), "file": "modlevel"}
        (ROOT / f"end_ev_{os.getpid()}_{uuid.uuid4().hex}.json").write_text(
            json.dumps(ev), encoding="utf-8"
        )
    finally:
        server.shutdown()
        th.join()
        server.server_close()
"#,
    );
    repo.write(
        "pkg/http_fx_helper.py",
        r#"
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

class _Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b"ok")

    def log_message(self, format, *args):
        pass

def call_local_http_with_fx(request):
    wid = request.getfixturevalue("local_wid_fx")
    server = ThreadingHTTPServer(("127.0.0.1", 0), _Handler)
    th = threading.Thread(target=server.serve_forever, daemon=True)
    th.start()
    try:
        time.sleep(0.05)
        return wid
    finally:
        server.shutdown()
        th.join()
        server.server_close()
"#,
    );
    repo.write(
        "tests/test_helper_getfixturevalue_http.py",
        r#"
import json
import os
import time
import uuid
from pathlib import Path
import pytest
from pkg.http_fx_helper import call_local_http_with_fx

ROOT = Path(__file__).resolve().parent.parent

@pytest.fixture
def local_wid_fx(worker_id):
    return worker_id

@pytest.mark.parametrize("idx", list(range(6)))
def test_fx_helper_http(request, idx):
    wid = call_local_http_with_fx(request)
    assert wid == os.environ["PYTEST_XDIST_WORKER"]
    ev = {"pid": os.getpid(), "end": time.monotonic(), "file": "fx_helper"}
    (ROOT / f"end_ev_{os.getpid()}_{uuid.uuid4().hex}.json").write_text(
        json.dumps(ev), encoding="utf-8"
    )
"#,
    );
    repo.write(
        "tests/test_pure_http.py",
        r#"
import json
import os
import threading
import time
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import pytest

ROOT = Path(__file__).resolve().parent.parent

class _Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b"ok")

    def log_message(self, format, *args):
        pass

@pytest.mark.parametrize("idx", list(range(6)))
def test_pure_http(idx):
    server = ThreadingHTTPServer(("127.0.0.1", 0), _Handler)
    th = threading.Thread(target=server.serve_forever, daemon=True)
    th.start()
    try:
        time.sleep(0.05)
        ev = {"pid": os.getpid(), "end": time.monotonic(), "file": "pure"}
        (ROOT / f"end_ev_{os.getpid()}_{uuid.uuid4().hex}.json").write_text(
            json.dumps(ev), encoding="utf-8"
        )
    finally:
        server.shutdown()
        th.join()
        server.server_close()
"#,
    );
    repo.write(
        "tests/test_cpu.py",
        r#"
import json
import os
import time
import uuid
from pathlib import Path
import pytest

ROOT = Path(__file__).resolve().parent.parent

@pytest.mark.parametrize("idx", list(range(12)))
def test_cpu(idx):
    time.sleep(0.08)
    ev = {"pid": os.getpid(), "end": time.monotonic(), "file": "cpu"}
    (ROOT / f"end_ev_{os.getpid()}_{uuid.uuid4().hex}.json").write_text(
        json.dumps(ev), encoding="utf-8"
    )
"#,
    );

    let out = repo.run(&[
        "--cold",
        "--backend",
        "fork",
        "-n",
        "4",
        "--io-workers=2",
        "--dist=worksteal",
        "tests",
    ]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout={stdout}\nstderr={stderr}"
    );
    let sf_rows = read_events(&repo.path, "sf_ev_");
    let end_rows = read_events(&repo.path, "end_ev_");
    assert_eq!(end_rows.len(), 36, "expected 36 test end events");
    let distinct_pids: std::collections::BTreeSet<i64> =
        sf_rows.iter().filter_map(|r| r["pid"].as_i64()).collect();
    if linux_mem_available_at_least_2048_mib() {
        assert!(
            distinct_pids.len() >= 5,
            "expected pure HTTP tests to still spawn auxiliary worker (>= 5 PIDs), got {sf_rows:?}"
        );
    }
    let mut pid_to_wid: std::collections::BTreeMap<i64, String> = std::collections::BTreeMap::new();
    let mut min_sf_by_wid: std::collections::BTreeMap<String, f64> =
        std::collections::BTreeMap::new();
    for r in &sf_rows {
        let pid = r["pid"].as_i64().unwrap();
        let wid = r["wid"].as_str().unwrap();
        let ts = r["ts"].as_f64().unwrap();
        let idx = parse_worker_idx(wid).unwrap();
        assert!(idx < 4, "out-of-range wid: {r}");
        assert_eq!(r["cnt"].as_str(), Some("4"), "bad cnt: {r}");
        pid_to_wid.insert(pid, wid.to_string());
        min_sf_by_wid
            .entry(wid.to_string())
            .and_modify(|v| *v = v.min(ts))
            .or_insert(ts);
    }
    let mut locked_wids = std::collections::BTreeSet::new();
    for ev in &end_rows {
        let pid = ev["pid"].as_i64().unwrap();
        let end = ev["end"].as_f64().unwrap();
        let wid = pid_to_wid.get(&pid).unwrap();
        let sf_ts = *min_sf_by_wid.get(wid).unwrap();
        assert!(
            end <= sf_ts,
            "pytest_sessionfinish ran while sibling on {wid} was still executing: ev={ev}, sf_ts={sf_ts}"
        );
        if ev["file"].as_str() == Some("locked")
            || ev["file"].as_str() == Some("modlevel")
            || ev["file"].as_str() == Some("fx_helper")
        {
            locked_wids.insert((wid.clone(), pid));
        }
    }
    // Primary workers have distinct `wid`s; verify no two distinct PIDs running locked/modlevel tests shared a `wid`.
    let mut seen_wid = std::collections::BTreeMap::new();
    for (wid, pid) in locked_wids {
        if let Some(prev_pid) = seen_wid.insert(wid.clone(), pid) {
            assert_eq!(
                prev_pid, pid,
                "locked/modlevel xdist test ran on auxiliary worker sharing {wid}: {prev_pid} vs {pid}"
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn subprocess_cpu_tests_never_oversubscribe_and_no_io_workers_flag() {
    let repo = TempRepo::new("no_subproc_aux");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"demo\"\nversion = \"0\"\n",
    );
    repo.write(
        "tests/test_cpu.py",
        r#"
import json
import os
import time
import uuid
from pathlib import Path
import pytest

ROOT = Path(__file__).resolve().parent.parent

@pytest.mark.parametrize("idx", list(range(12)))
def test_cpu(idx):
    s = time.monotonic()
    time.sleep(0.08)
    e = time.monotonic()
    (ROOT / f"span_{os.getpid()}_{uuid.uuid4().hex}.json").write_text(
        json.dumps({"pid": os.getpid(), "s": s, "e": e}), encoding="utf-8"
    )
"#,
    );
    repo.write(
        "tests/test_subproc.py",
        r#"
import json
import os
import subprocess
import sys
import time
import uuid
from pathlib import Path
import pytest

ROOT = Path(__file__).resolve().parent.parent

@pytest.mark.parametrize("idx", list(range(12)))
def test_subproc(idx):
    s = time.monotonic()
    subprocess.run([sys.executable, "-c", "import time; time.sleep(0.05)"], check=True)
    e = time.monotonic()
    (ROOT / f"span_{os.getpid()}_{uuid.uuid4().hex}.json").write_text(
        json.dumps({"pid": os.getpid(), "s": s, "e": e}), encoding="utf-8"
    )
"#,
    );

    let out = repo.run(&[
        "--cold",
        "--backend",
        "fork",
        "-n",
        "4",
        "--io-workers=3",
        "--dist=worksteal",
        "tests",
    ]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout={stdout}\nstderr={stderr}"
    );
    let spans = read_events(&repo.path, "span_");
    assert_eq!(spans.len(), 24, "expected 24 span events");
    let pids: std::collections::BTreeSet<i64> =
        spans.iter().filter_map(|v| v["pid"].as_i64()).collect();
    assert_eq!(
        pids.len(),
        4,
        "subprocess CPU tests must not spawn auxiliary workers: pids={pids:?}"
    );
    let mut points: Vec<(f64, i32)> = Vec::with_capacity(spans.len() * 2);
    for sp in &spans {
        points.push((sp["s"].as_f64().unwrap(), 1));
        points.push((sp["e"].as_f64().unwrap(), -1));
    }
    points.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let (mut cur, mut peak) = (0i32, 0i32);
    for (_, d) in points {
        cur += d;
        peak = peak.max(cur);
    }
    assert!(peak <= 4, "expected peak concurrency <= 4, got {peak}");

    // Also verify `--no-io-workers` suppresses auxiliary workers even for HTTP tests.
    let http_repo = TempRepo::new("no_io_workers_flag");
    http_repo.write(
        "pyproject.toml",
        "[project]\nname = \"demo\"\nversion = \"0\"\n",
    );
    http_repo.write(
        "tests/conftest.py",
        r#"
import json
import os
import uuid
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

def pytest_sessionfinish(session, exitstatus):
    (ROOT / f"sf_ev_{os.getpid()}_{uuid.uuid4().hex}.json").write_text(
        json.dumps({"pid": os.getpid()}), encoding="utf-8"
    )
"#,
    );
    http_repo.write(
        "tests/test_cpu.py",
        r#"
import time
import pytest

@pytest.mark.parametrize("idx", list(range(6)))
def test_cpu(idx):
    time.sleep(0.08)
"#,
    );
    http_repo.write(
        "tests/test_http.py",
        r#"
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import pytest

class _H(BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b"ok")

    def log_message(self, format, *args):
        pass

@pytest.mark.parametrize("idx", list(range(6)))
def test_http(idx):
    srv = ThreadingHTTPServer(("127.0.0.1", 0), _H)
    th = threading.Thread(target=srv.serve_forever, daemon=True)
    th.start()
    try:
        time.sleep(0.04)
    finally:
        srv.shutdown()
        th.join()
        srv.server_close()
"#,
    );
    let out_no_io = http_repo.run(&[
        "--cold",
        "--backend",
        "fork",
        "-n",
        "2",
        "--no-io-workers",
        "--dist=worksteal",
        "tests",
    ]);
    assert_eq!(
        out_no_io.status.code(),
        Some(0),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&out_no_io.stdout),
        String::from_utf8_lossy(&out_no_io.stderr)
    );
    let sf_rows = read_events(&http_repo.path, "sf_ev_");
    let pids: std::collections::BTreeSet<i64> =
        sf_rows.iter().filter_map(|v| v["pid"].as_i64()).collect();
    assert!(
        !pids.is_empty() && pids.len() <= 2,
        "--no-io-workers must run workers and cap them at 2, got {pids:?}"
    );
}

#[cfg(unix)]
#[test]
fn worker_number_call_and_import_time_databases() {
    for kind in ["call", "import"] {
        let repo = TempRepo::new(&format!("worker_db_{kind}"));
        repo.write(
            "pyproject.toml",
            "[project]\nname = \"demo\"\nversion = \"0\"\n",
        );
        repo.write(
            "tests/test_cpu.py",
            r#"
import pytest

@pytest.mark.parametrize("idx", list(range(16)))
def test_cpu(idx):
    assert sum(range(100_000)) > 0
"#,
        );
        let helper = if kind == "call" {
            r#"
def own_database():
    dbs = [f"db{i}" for i in range(int(os.environ.get("PYTEST_XDIST_WORKER_COUNT", "1")))]
    return dbs[int(os.environ.get("PYTEST_XDIST_WORKER", "gw0").removeprefix("gw"))]
"#
        } else {
            r#"
DATABASES = [f"db{i}" for i in range(int(os.environ.get("PYTEST_XDIST_WORKER_COUNT", "1")))]

def own_database():
    return DATABASES[int(os.environ.get("PYTEST_XDIST_WORKER", "gw0").removeprefix("gw"))]
"#
        };
        repo.write(
            "tests/test_db.py",
            &format!(
                r#"
import os
import subprocess
import sys
import pytest

{helper}

@pytest.mark.parametrize("idx", list(range(12)))
def test_db(idx):
    assert subprocess.run([sys.executable, "-c", "import time; time.sleep(0.02)"]).returncode == 0
    assert own_database().startswith("db")
"#
            ),
        );
        let out = repo.run(&[
            "--cold",
            "--backend",
            "fork",
            "-n",
            "4",
            "--io-workers=2",
            "--dist=worksteal",
            "tests",
        ]);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(0),
            "kind={kind}\nstdout={stdout}\nstderr={stderr}"
        );
    }
}

#[test]
fn single_nodeid_serial_default_clean_traceback_and_missing_target_junit() {
    let repo = TempRepo::new("serial_tb_junit");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"demo\"\nversion = \"0\"\n",
    );
    repo.write(
        "tests/test_one.py",
        r#"
import os

def test_serial(pytestconfig):
    assert os.environ.get("PYTEST_XDIST_WORKER") is None
    assert getattr(pytestconfig, "workerinput", None) is None
    assert getattr(pytestconfig.option, "numprocesses", None) is None
"#,
    );
    let out_one = repo.run(&["--cold", "tests/test_one.py::test_serial"]);
    let out_one_s = String::from_utf8_lossy(&out_one.stdout);
    let err_one_s = String::from_utf8_lossy(&out_one.stderr);
    assert_eq!(
        out_one.status.code(),
        Some(0),
        "stdout={out_one_s}\nstderr={err_one_s}"
    );

    repo.write(
        "tests/test_fail.py",
        r#"
def test_boom():
    assert 1 == 2
"#,
    );
    let out_fail = repo.run(&["--cold", "tests/test_fail.py::test_boom"]);
    let combined_fail = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out_fail.stdout),
        String::from_utf8_lossy(&out_fail.stderr)
    );
    assert_eq!(out_fail.status.code(), Some(1), "{combined_fail}");
    assert!(
        combined_fail.contains("test_fail.py") && combined_fail.contains("AssertionError"),
        "expected user file and AssertionError in output: {combined_fail}"
    );
    assert!(
        !combined_fail.contains("zygote_host.py"),
        "internal zygote_host.py frame leaked into non-llm traceback: {combined_fail}"
    );

    let missing_junit = repo.path.join("missing.xml");
    let out_miss = repo.run(&[
        "--cold",
        "tests/test_one.py::test_does_not_exist",
        "--junitxml",
        missing_junit.to_str().unwrap(),
    ]);
    assert_eq!(
        out_miss.status.code(),
        Some(4),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&out_miss.stdout),
        String::from_utf8_lossy(&out_miss.stderr)
    );
    let miss_xml =
        fs::read_to_string(&missing_junit).expect("missing.xml must be written on missing nodeid");
    assert!(
        miss_xml.contains("<testsuite") && miss_xml.contains("tests=\"0\""),
        "unexpected missing.xml content: {miss_xml}"
    );

    let bad_junit = repo.path.join("bad.xml");
    let out_bad = repo.run(&[
        "--cold",
        "--bogus-cli-flag",
        "--junitxml",
        bad_junit.to_str().unwrap(),
    ]);
    assert_eq!(out_bad.status.code(), Some(4));
    assert!(
        !bad_junit.exists(),
        "bad.xml must not be written on pre-configure CLI flag error"
    );

    let has_inline_snap = Command::new(&repo.python)
        .args(["-c", "import inline_snapshot"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if has_inline_snap {
        repo.write(
            "tests/test_snap_create.py",
            r#"
from inline_snapshot import snapshot

def test_create():
    assert 1 + 1 == snapshot()
"#,
        );
        let out_snap = repo.run(&[
            "--cold",
            "--inline-snapshot=create",
            "tests/test_snap_create.py",
        ]);
        let snap_s = String::from_utf8_lossy(&out_snap.stdout);
        let snap_e = String::from_utf8_lossy(&out_snap.stderr);
        assert_eq!(
            out_snap.status.code(),
            Some(0),
            "stdout={snap_s}\nstderr={snap_e}"
        );
        let updated = fs::read_to_string(repo.path.join("tests/test_snap_create.py")).unwrap();
        assert!(
            updated.contains("snapshot(2)"),
            "expected snapshot(2), got:\n{updated}"
        );
    }
}
