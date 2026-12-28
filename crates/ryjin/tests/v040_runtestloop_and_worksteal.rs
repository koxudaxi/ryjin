//! Integration tests for custom `pytest_runtestloop` short-circuiting and
//! `--dist=worksteal` / `--dist=load` single-group parallelization.

use serde_json::Value;
use std::collections::BTreeSet;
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
    fn new(prefix: &str, stop_daemon: bool) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("ryjin_rtl_ws_{prefix}_{}_{id}", std::process::id()));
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
fn custom_pytest_runtestloop_returning_true_exits_zero_and_runs_sessionfinish() {
    let repo = TempRepo::new("rtl_true", true);
    repo.write(
        "conftest.py",
        r#"
import json
import pathlib
import pytest

def pytest_addoption(parser):
    parser.addoption("--collect-only-custom", action="store_true", default=False)
    parser.addoption("--fail-runtestloop", action="store_true", default=False)

@pytest.hookimpl(wrapper=True)
def pytest_runtestloop(session):
    return (yield)

class _CustomLoopPlugin:
    def pytest_runtestloop(self, session):
        if session.config.getoption("--fail-runtestloop"):
            raise RuntimeError("boom inside custom pytest_runtestloop")
        if session.config.getoption("--collect-only-custom"):
            log = pathlib.Path(session.config.rootpath) / "rtl_calls.log"
            with log.open("a", encoding="utf-8") as fh:
                fh.write(f"loop:{len(session.items)}\n")
            return True
        return None

def pytest_configure(config):
    config.pluginmanager.register(_CustomLoopPlugin(), "custom_loop_plugin")

def pytest_sessionfinish(session, exitstatus):
    if session.config.getoption("--collect-only-custom"):
        out = pathlib.Path(session.config.rootpath) / "collected.json"
        out.write_text(
            json.dumps({
                "items": [it.nodeid for it in session.items],
                "exitstatus": int(exitstatus),
            }),
            encoding="utf-8",
        )

def pytest_terminal_summary(terminalreporter, exitstatus, config):
    if config.getoption("--collect-only-custom"):
        terminalreporter.write_line(f"CUSTOM_RTL_SUMMARY exit={int(exitstatus)}")
"#,
    );
    repo.write(
        "tests/test_sample.py",
        r#"
import pathlib

def test_one():
    pathlib.Path("ran_test.txt").write_text("ran", encoding="utf-8")
    assert True

def test_two():
    assert True
"#,
    );

    let mut backends = vec!["auto", "spawn"];
    if cfg!(unix) {
        backends.push("fork");
    }
    if python_minor_version(&repo.python).is_some_and(|v| v >= (3, 14)) {
        backends.push("subinterp");
    }

    for backend in backends {
        let _ = fs::remove_file(repo.path.join("rtl_calls.log"));
        let _ = fs::remove_file(repo.path.join("collected.json"));
        let _ = fs::remove_file(repo.path.join("ran_test.txt"));

        let out = repo.run(&[
            "--cold",
            "-p",
            "no:time_machine",
            "--backend",
            backend,
            "--no-progress",
            "--python",
            &repo.python,
            "--collect-only-custom",
        ]);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(0),
            "backend={backend}: expected exit 0, stdout={stdout} stderr={stderr}"
        );
        assert!(
            stdout.contains("CUSTOM_RTL_SUMMARY exit=0"),
            "backend={backend}: missing terminal summary in stdout:\n{stdout}"
        );
        if backend == "subinterp" {
            assert!(
                stdout.contains("custom pytest_runtestloop hook"),
                "backend=subinterp: expected fallback reason in stdout:\n{stdout}"
            );
        }
        assert!(
            !repo.path.join("ran_test.txt").exists(),
            "backend={backend}: test body should not execute when pytest_runtestloop returns True"
        );
        let calls: Vec<String> = fs::read_to_string(repo.path.join("rtl_calls.log"))
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(
            calls,
            vec!["loop:2".to_string()],
            "backend={backend}: expected pytest_runtestloop called once"
        );
        let collected: Value =
            serde_json::from_str(&fs::read_to_string(repo.path.join("collected.json")).unwrap())
                .unwrap();
        assert_eq!(collected["exitstatus"].as_i64(), Some(0));
        assert_eq!(collected["items"].as_array().map(Vec::len), Some(2));
    }

    // `--llm` reports passed with 0 executed, 2 collected.
    let llm_out = repo.run(&[
        "--cold",
        "--llm",
        "--python",
        &repo.python,
        "--collect-only-custom",
    ]);
    assert_eq!(llm_out.status.code(), Some(0));
    let sum = parse_summary(&llm_out.stdout);
    assert_eq!(sum["status"].as_str(), Some("passed"));
    assert_eq!(sum["collected"].as_u64(), Some(2));
    assert_eq!(sum["executed"].as_u64(), Some(0));
    assert_eq!(sum["passed"].as_u64(), Some(0));
    assert_eq!(sum["failed"].as_u64(), Some(0));

    // `--require-tests` exits 0 (matching pytest) when custom `pytest_runtestloop` handles the session.
    let req_out = repo.run(&[
        "--cold",
        "--require-tests",
        "--llm",
        "--python",
        &repo.python,
        "--collect-only-custom",
    ]);
    assert_eq!(req_out.status.code(), Some(0));

    // Warm daemon runs custom pytest_runtestloop on every invocation (never cached as a stale plan).
    let _ = fs::remove_file(repo.path.join("rtl_calls.log"));
    for _ in 0..2 {
        let warm_out = repo.run(&[
            "--warm",
            "--llm",
            "--python",
            &repo.python,
            "--collect-only-custom",
        ]);
        assert_eq!(
            warm_out.status.code(),
            Some(0),
            "warm stdout={} stderr={}",
            String::from_utf8_lossy(&warm_out.stdout),
            String::from_utf8_lossy(&warm_out.stderr),
        );
    }
    let warm_calls: Vec<String> = fs::read_to_string(repo.path.join("rtl_calls.log"))
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        warm_calls.len(),
        2,
        "expected warm daemon to invoke hook on both runs"
    );

    // Exception inside custom pytest_runtestloop fails cleanly with exit 1.
    let err_out = repo.run(&[
        "--cold",
        "--llm",
        "--python",
        &repo.python,
        "--fail-runtestloop",
    ]);
    assert_eq!(
        err_out.status.code(),
        Some(1),
        "expected exit 1 on pytest_runtestloop exception, stdout={} stderr={}",
        String::from_utf8_lossy(&err_out.stdout),
        String::from_utf8_lossy(&err_out.stderr),
    );
    let err_sum = parse_summary(&err_out.stdout);
    assert_eq!(err_sum["failed"].as_u64(), Some(1));

    // When custom pytest_runtestloop returns None (even with a wrapper hook present), tests run normally.
    let _ = fs::remove_file(repo.path.join("ran_test.txt"));
    let normal_out = repo.run(&["--cold", "--llm", "--python", &repo.python]);
    assert_eq!(normal_out.status.code(), Some(0));
    let normal_sum = parse_summary(&normal_out.stdout);
    assert_eq!(normal_sum["passed"].as_u64(), Some(2));
    assert!(repo.path.join("ran_test.txt").exists());
}

#[test]
fn worksteal_and_load_split_single_xdist_group_while_default_and_loadgroup_pin() {
    let repo = TempRepo::new("worksteal_xgroup", false);
    repo.write(
        "tests/test_single_group.py",
        r#"
import pathlib
import time
import pytest

pytestmark = pytest.mark.xdist_group("dominant_bucket")

@pytest.fixture(scope="function")
def shared_data_file(tmp_path):
    p = tmp_path / "data.txt"
    p.write_text("ok", encoding="utf-8")
    return p

@pytest.mark.parametrize("i", range(16))
def test_grouped_work(i, shared_data_file, worker_id):
    assert shared_data_file.read_text(encoding="utf-8") == "ok"
    time.sleep(0.05)
    with pathlib.Path("workers.log").open("a", encoding="utf-8") as fh:
        fh.write(f"{worker_id}\n")
"#,
    );

    // 1. `--dist=worksteal -n 4` splits the single xdist_group across idle workers.
    for dist_mode in ["worksteal", "load"] {
        let _ = fs::remove_file(repo.path.join("workers.log"));
        let out = repo.run(&[
            "--cold",
            "-n",
            "4",
            &format!("--dist={dist_mode}"),
            "--llm",
            "--python",
            &repo.python,
            "tests/test_single_group.py",
        ]);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "dist={dist_mode} failed: stdout={stdout} stderr={stderr}"
        );
        let sum = parse_summary(&out.stdout);
        assert_eq!(sum["passed"].as_u64(), Some(16));
        assert_eq!(sum["failed"].as_u64(), Some(0));
        let workers: BTreeSet<String> = fs::read_to_string(repo.path.join("workers.log"))
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert!(
            workers.len() >= 2,
            "expected --dist={dist_mode} to parallelize single xdist_group across >=2 workers, got {workers:?}"
        );
    }

    // 2. Default (no `--dist`) and `--dist=loadgroup` keep `@pytest.mark.xdist_group` pinned to 1 worker.
    for extra in [vec![], vec!["--dist=loadgroup"]] {
        let _ = fs::remove_file(repo.path.join("workers.log"));
        let mut args = vec!["--cold", "-n", "4", "--llm", "--python", &repo.python];
        args.extend(extra.iter().copied());
        args.push("tests/test_single_group.py");
        let out = repo.run(&args);
        assert!(
            out.status.success(),
            "args={args:?} failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        let sum = parse_summary(&out.stdout);
        assert_eq!(sum["passed"].as_u64(), Some(16));
        let workers: BTreeSet<String> = fs::read_to_string(repo.path.join("workers.log"))
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(
            workers.len(),
            1,
            "expected args={args:?} to keep xdist_group pinned to 1 worker, got {workers:?}"
        );
    }

    // 3. Explicit module-scoped fixture inside an xdist_group stays pinned even under `--dist=worksteal`.
    repo.write(
        "tests/test_mod_group.py",
        r#"
import pathlib
import time
import pytest

pytestmark = pytest.mark.xdist_group("mod_bucket")

@pytest.fixture(scope="module")
def shared_mod_file(tmp_path_factory):
    p = tmp_path_factory.mktemp("mod_cache") / "once.txt"
    with p.open("x", encoding="utf-8") as fh:
        fh.write("created")
    return p

@pytest.mark.parametrize("i", range(16))
def test_mod_grouped(i, shared_mod_file, worker_id):
    assert shared_mod_file.read_text(encoding="utf-8") == "created"
    time.sleep(0.03)
    with pathlib.Path("mod_workers.log").open("a", encoding="utf-8") as fh:
        fh.write(f"{worker_id}\n")
"#,
    );
    let _ = fs::remove_file(repo.path.join("mod_workers.log"));
    let mod_out = repo.run(&[
        "--cold",
        "-n",
        "4",
        "--dist=worksteal",
        "--llm",
        "--python",
        &repo.python,
        "tests/test_mod_group.py",
    ]);
    assert!(
        mod_out.status.success(),
        "module-fixture xdist_group failed: stdout={} stderr={}",
        String::from_utf8_lossy(&mod_out.stdout),
        String::from_utf8_lossy(&mod_out.stderr),
    );
    let mod_workers: BTreeSet<String> = fs::read_to_string(repo.path.join("mod_workers.log"))
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        mod_workers.len(),
        1,
        "expected module-fixture xdist_group to stay pinned on 1 worker under worksteal, got {mod_workers:?}"
    );
}

#[test]
fn trylast_runtestloop_does_not_preempt_and_custom_loop_disables_symbolic_groups() {
    // 1. A trylast=True hook returning True must not skip tests (pytest's builtin loop wins first).
    let repo_tl = TempRepo::new("rtl_trylast", false);
    repo_tl.write(
        "conftest.py",
        r#"
import pathlib
import pytest

@pytest.hookimpl(trylast=True)
def pytest_runtestloop(session):
    pathlib.Path("trylast_ran.txt").write_text("yes", encoding="utf-8")
    return True
"#,
    );
    repo_tl.write(
        "tests/test_tl.py",
        r#"
import pathlib

def test_runs():
    pathlib.Path("test_ran.txt").write_text("yes", encoding="utf-8")
    assert True
"#,
    );
    let out_tl = repo_tl.run(&["--cold", "--llm", "--python", &repo_tl.python]);
    assert_eq!(
        out_tl.status.code(),
        Some(0),
        "trylast stdout={} stderr={}",
        String::from_utf8_lossy(&out_tl.stdout),
        String::from_utf8_lossy(&out_tl.stderr),
    );
    let sum_tl = parse_summary(&out_tl.stdout);
    assert_eq!(sum_tl["passed"].as_u64(), Some(1));
    assert!(
        repo_tl.path.join("test_ran.txt").exists(),
        "test body must run before trylast=True pytest_runtestloop"
    );
    assert!(
        !repo_tl.path.join("trylast_ran.txt").exists(),
        "trylast=True pytest_runtestloop must not be reached after builtin loop returns True"
    );

    // 2. A custom pytest_runtestloop dispatching pytest_runtest_protocol over 60 parametrized cases
    // receives real Function items (not SymbolicParamAxisGroup `[sym_...]`) and fails properly.
    let repo_sym = TempRepo::new("rtl_no_sym", false);
    repo_sym.write(
        "conftest.py",
        r#"
import json
import pathlib

def pytest_runtestloop(session):
    ids = [it.nodeid for it in session.items]
    (pathlib.Path(session.config.rootpath) / "seen_ids.json").write_text(
        json.dumps(ids), encoding="utf-8"
    )
    for i, item in enumerate(session.items):
        nextitem = session.items[i + 1] if i + 1 < len(session.items) else None
        item.ihook.pytest_runtest_protocol(item=item, nextitem=nextitem)
    return True
"#,
    );
    repo_sym.write(
        "tests/test_param.py",
        r#"
import pytest

@pytest.mark.parametrize("a", range(6))
@pytest.mark.parametrize("b", range(10))
def test_combo(a, b):
    assert False
"#,
    );
    let out_sym = repo_sym.run(&[
        "--cold",
        "--backend",
        "fork",
        "--llm",
        "--python",
        &repo_sym.python,
    ]);
    assert_eq!(
        out_sym.status.code(),
        Some(1),
        "expected exit 1 when custom pytest_runtestloop executes 60 failing items; stdout={} stderr={}",
        String::from_utf8_lossy(&out_sym.stdout),
        String::from_utf8_lossy(&out_sym.stderr),
    );
    let seen_ids: Vec<String> =
        serde_json::from_str(&fs::read_to_string(repo_sym.path.join("seen_ids.json")).unwrap())
            .unwrap();
    assert_eq!(
        seen_ids.len(),
        60,
        "expected 60 individual items, got {seen_ids:?}"
    );
    assert!(
        seen_ids.iter().all(|id| !id.contains("[sym_")),
        "custom pytest_runtestloop must never receive SymbolicParamAxisGroup items: {seen_ids:?}"
    );
}
