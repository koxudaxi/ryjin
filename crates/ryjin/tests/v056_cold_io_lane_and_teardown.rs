//! Regression tests for the auxiliary blocking-I/O worker lane and
//! parallel forked worker teardown with custom `pytest_sessionfinish` hooks.

#[cfg(unix)]
mod unix_tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Instant;

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempRepo {
        path: PathBuf,
        python: String,
    }

    impl TempRepo {
        fn new(prefix: &str) -> Self {
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "ryjin_v056_io_{prefix}_{}_{id}",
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
                    "python3".to_string()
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

        fn run(&self, args: &[&str]) -> std::process::Output {
            Command::new(env!("CARGO_BIN_EXE_ryjin"))
                .arg("--root")
                .arg(&self.path)
                .arg("--python")
                .arg(&self.python)
                .args(args)
                .current_dir(&self.path)
                .env_remove("PYTEST_ADDOPTS")
                .stdin(Stdio::null())
                .output()
                .unwrap()
        }
    }

    impl Drop for TempRepo {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn blocking_io_lane_overlaps_local_http_server_and_preserves_xdist_count() {
        let repo = TempRepo::new("overlap");
        repo.write(
            "pyproject.toml",
            "[project]\nname = \"demo\"\nversion = \"0\"\n",
        );
        repo.write(
            "pkg/__init__.py",
            "def branch_fn(flag: bool) -> int:\n    if flag:\n        return 1\n    return 2\n",
        );
        repo.write(
            "tests/conftest.py",
            r#"
import pytest

def helper(*responses):
    return responses
"#,
        );
        repo.write(
            "tests/test_cpu.py",
            r#"
import time
from pkg import branch_fn

def test_cpu_1(pytestconfig):
    assert pytestconfig.workerinput["workercount"] == 2
    assert branch_fn(True) == 1
    time.sleep(0.25)

def test_cpu_2(pytestconfig):
    assert pytestconfig.workerinput["workercount"] == 2
    assert branch_fn(False) == 2
    time.sleep(0.25)

def test_cpu_3():
    time.sleep(0.25)

def test_cpu_4():
    time.sleep(0.25)
"#,
        );
        repo.write(
            "tests/test_http_blocking.py",
            r#"
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import pytest

class _Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b"ok")

    def log_message(self, format, *args):
        pass

@pytest.fixture
def local_server(tmp_path):
    server = ThreadingHTTPServer(("127.0.0.1", 0), _Handler)
    th = threading.Thread(target=server.serve_forever, daemon=True)
    th.start()
    yield server, tmp_path
    server.shutdown()
    th.join()
    server.server_close()

@pytest.mark.parametrize("idx", [0, 1])
def test_http_wait(local_server, idx):
    server, tmp_path = local_server
    marker = Path(tmp_path) / f"idx_{idx}.txt"
    marker.write_text(str(server.server_port))
    assert server.server_port > 0
    time.sleep(0.05)
"#,
        );

        let out = repo.run(&[
            "--cold",
            "-n",
            "2",
            "--dist=worksteal",
            "--cov",
            "pkg",
            "--cov-branch",
            "--cov-report=",
            "tests",
        ]);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(0),
            "stdout={stdout}\nstderr={stderr}"
        );
        assert!(
            stdout.contains("6 passed, 0 failed") && stdout.contains("workers=2"),
            "expected 6 passed and workers=2:\n{stdout}"
        );
        assert!(
            repo.path.join(".coverage").is_file(),
            "expected .coverage datafile to be written"
        );
    }

    #[test]
    fn custom_sessionfinish_reads_worker_basetemp_without_serializing_cleanup() {
        let repo = TempRepo::new("sf_basetemp");
        repo.write(
            "pyproject.toml",
            "[project]\nname = \"demo\"\nversion = \"0\"\n[tool.pytest.ini_options]\ntmp_path_retention_policy = \"failed\"\n",
        );
        repo.write(
            "tests/conftest.py",
            r#"
import os
from pathlib import Path

LOG_PATH = Path(__file__).resolve().parent.parent / "sf_log.txt"

def pytest_sessionfinish(session, exitstatus):
    tpf = getattr(session.config, "_tmp_path_factory", None)
    base = tpf._basetemp if tpf is not None else None
    base_exists = int(bool(base and base.is_dir()))
    seen_files = sorted(p.name for p in base.rglob("marker.txt")) if base_exists else []
    with LOG_PATH.open("a", encoding="utf-8") as fh:
        fh.write(f"{os.getpid()}:{exitstatus}:{len(seen_files)}:{base_exists}:{base or ''}\n")
"#,
        );
        repo.write(
            "tests/test_a.py",
            r#"
import time

def test_a(tmp_path_factory):
    (tmp_path_factory.mktemp("s_a", numbered=False) / "marker.txt").write_text("a")
    time.sleep(0.08)
"#,
        );
        repo.write(
            "tests/test_b.py",
            r#"
import time

def test_b(tmp_path_factory):
    (tmp_path_factory.mktemp("s_b", numbered=False) / "marker.txt").write_text("b")
    time.sleep(0.08)
"#,
        );

        let t0 = Instant::now();
        let out = repo.run(&["--cold", "-n", "2", "--dist=worksteal", "tests"]);
        let _elapsed = t0.elapsed();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(0),
            "stdout={stdout}\nstderr={stderr}"
        );
        let log_txt = fs::read_to_string(repo.path.join("sf_log.txt")).unwrap();
        let lines: Vec<&str> = log_txt.lines().collect();
        assert_eq!(
            lines.len(),
            2,
            "expected 2 worker sessionfinish lines: {log_txt}"
        );
        let mut total_seen = 0usize;
        let mut base_paths = std::collections::BTreeSet::new();
        for ln in &lines {
            let parts: Vec<&str> = ln.splitn(5, ':').collect();
            assert_eq!(parts.len(), 5, "unexpected sessionfinish log line: {ln}");
            assert_eq!(parts[1], "0", "unexpected exitstatus: {log_txt}");
            assert_eq!(
                parts[3], "1",
                "worker basetemp must exist during pytest_sessionfinish: {log_txt}"
            );
            let base_path = parts[4];
            assert!(
                !base_path.is_empty(),
                "worker basetemp path must be non-empty: {log_txt}"
            );
            assert!(
                base_paths.insert(base_path.to_string()),
                "workers must use distinct basetemp paths: {log_txt}"
            );
            assert!(
                !std::path::Path::new(base_path).exists(),
                "deferred cleanup must remove worker basetemp {base_path} after exit"
            );
            total_seen += parts[2].parse::<usize>().unwrap_or(0);
        }
        assert_eq!(
            total_seen, 2,
            "all marker.txt files must stay intact during pytest_sessionfinish: {log_txt}"
        );
    }
}
