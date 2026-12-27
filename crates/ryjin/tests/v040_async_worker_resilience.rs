//! Regression tests for POSIX file-descriptor limit raising, forked worker
//! crash diagnostics, per-item BaseException isolation in direct and batched
//! async execution, non-hermetic classification of signal/process/interpreter
//! tests, and pytest unconfigure resilience.

use rustc_hash::FxHashMap;
use ryjin::io_lanes::classify_surviving_test_files;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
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
        let path = std::env::temp_dir().join(format!(
            "ryjin_async_resilience_{prefix}_{}_{id}",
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
        Self { path, python }
    }

    fn write(&self, rel: &str, contents: &str) {
        let full = self.path.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(full, contents).unwrap();
    }

    fn run_ryjin(&self, args: &[&str]) -> std::process::Output {
        Command::new(env!("CARGO_BIN_EXE_ryjin"))
            .arg("--root")
            .arg(&self.path)
            .args(args)
            .current_dir(&self.path)
            .stdin(Stdio::null())
            .output()
            .expect("failed to execute ryjin")
    }

    fn run_python(&self, args: &[&str]) -> std::process::Output {
        Command::new(&self.python)
            .args(args)
            .current_dir(&self.path)
            .stdin(Stdio::null())
            .output()
            .expect("failed to execute python")
    }

    fn has_module(&self, module: &str) -> bool {
        let code = format!(
            "import importlib.util, sys; sys.exit(0 if importlib.util.find_spec({module:?}) else 1)"
        );
        self.run_python(&["-c", &code]).status.success()
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn parse_llm_summary(stdout: &str) -> Value {
    stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|v| v.get("t").and_then(Value::as_str) == Some("summary"))
        .unwrap_or_else(|| panic!("missing --llm summary line in stdout:\n{stdout}"))
}

#[cfg(unix)]
#[test]
fn raise_nofile_soft_limit_prevents_emfile_on_forked_workers() {
    let repo = TempRepo::new("nofile_limit");
    repo.write(
        "tests/test_nofile.py",
        r#"
import resource

def test_nofile_raised():
    soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
    expected = 10240 if hard == resource.RLIM_INFINITY else min(10240, hard)
    assert soft == resource.RLIM_INFINITY or soft >= expected, (soft, hard)
"#,
    );

    // Start ryjin from a wrapper that lowers RLIMIT_NOFILE soft limit to 256 (macOS default).
    let wrapper = format!(
        r#"
import resource, subprocess, sys
soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
low = 256 if hard == resource.RLIM_INFINITY else min(256, hard)
if soft == resource.RLIM_INFINITY or soft > low:
    resource.setrlimit(resource.RLIMIT_NOFILE, (low, hard))
proc = subprocess.run(
    [{bin:?}, "--cold", "--root", {root:?}, "--python", {py:?}, "-n", "4", "--llm", "tests/test_nofile.py"],
    capture_output=True,
    text=True,
)
sys.stdout.write(proc.stdout)
sys.stderr.write(proc.stderr)
sys.exit(proc.returncode)
"#,
        bin = env!("CARGO_BIN_EXE_ryjin"),
        root = repo.path.to_string_lossy(),
        py = repo.python,
    );
    let out = repo.run_python(&["-c", &wrapper]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "expected ryjin to raise RLIMIT_NOFILE from 256:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let summary = parse_llm_summary(&stdout);
    assert_eq!(summary["passed"].as_u64(), Some(1));
    assert_eq!(summary["failed"].as_u64(), Some(0));
}

#[cfg(unix)]
#[test]
fn forked_worker_crash_persists_err_diagnostic_and_cleans_up() {
    let repo = TempRepo::new("worker_err_diag");
    repo.write(
        "conftest.py",
        r#"
def pytest_sessionfinish(session, exitstatus):
    raise SystemExit("ryjin_forced_worker_crash_marker")
"#,
    );
    repo.write(
        "tests/test_ok.py",
        r#"
def test_one():
    assert True

def test_two():
    assert True
"#,
    );

    let out = repo.run_ryjin(&[
        "--cold",
        "--python",
        &repo.python,
        "-n",
        "2",
        "tests/test_ok.py",
    ]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let combined = format!("{stdout}\n{stderr}");
    assert_eq!(
        out.status.code(),
        Some(3),
        "expected rc=3 on abnormal worker exit:\n{combined}"
    );
    assert!(
        combined.contains("exited abnormally (code=2"),
        "expected abnormal exit diagnostic:\n{combined}"
    );
    assert!(
        combined.contains("SystemExit: ryjin_forced_worker_crash_marker"),
        "expected persisted wf.err exception details in parent error:\n{combined}"
    );
}

#[test]
fn direct_and_batched_async_base_exceptions_match_pytest_without_worker_crash() {
    let repo = TempRepo::new("async_base_exc");
    if !repo.has_module("anyio") {
        eprintln!("skipping async BaseException parity test: anyio not installed");
        return;
    }
    repo.write(
        "pyproject.toml",
        r#"
[tool.pytest.ini_options]
anyio_mode = "auto"
"#,
    );
    repo.write(
        "tests/conftest.py",
        r#"
import pytest

@pytest.fixture(params=["asyncio"])
def anyio_backend(request):
    return request.param
"#,
    );
    // Uses asyncio.sleep(0.01) so io_lanes classifies this file as hermetic async I/O
    // and exercises `_run_direct_async_batch` under `-n 2`.
    repo.write(
        "tests/test_async_base_exc.py",
        r#"
import asyncio
import pytest


class CustomKeyboardInterrupt(KeyboardInterrupt):
    pass


async def test_cancelled_error():
    await asyncio.sleep(0.01)
    raise asyncio.CancelledError("cancelled_item")


async def test_system_exit():
    await asyncio.sleep(0.01)
    raise SystemExit(42)


async def test_base_exception_group():
    await asyncio.sleep(0.01)
    raise BaseExceptionGroup("bg", [SystemExit(3), asyncio.CancelledError("inner")])


async def test_caught_keyboard_interrupt_subclass():
    await asyncio.sleep(0.01)
    with pytest.raises(CustomKeyboardInterrupt):
        raise CustomKeyboardInterrupt("expected_sub")


async def test_healthy_sibling_1():
    await asyncio.sleep(0.01)
    assert 1 + 1 == 2


async def test_healthy_sibling_2():
    await asyncio.sleep(0.01)
    assert 2 + 2 == 4
"#,
    );

    let pt = repo.run_python(&[
        "-m",
        "pytest",
        "-p",
        "anyio",
        "-p",
        "no:xdist",
        "-q",
        "tests/test_async_base_exc.py",
    ]);
    let pt_out = String::from_utf8_lossy(&pt.stdout);
    let pt_err = String::from_utf8_lossy(&pt.stderr);
    assert_eq!(
        pt.status.code(),
        Some(1),
        "pytest baseline should fail 3 tests and pass 3:\nstdout:\n{pt_out}\nstderr:\n{pt_err}"
    );
    assert!(
        pt_out.contains("3 failed, 3 passed"),
        "unexpected pytest summary:\n{pt_out}"
    );

    // Run both single-worker (direct item) and multi-worker (batched async) modes.
    for workers in ["1", "2"] {
        let rj = repo.run_ryjin(&[
            "--cold",
            "--python",
            &repo.python,
            "-n",
            workers,
            "--llm",
            "tests/test_async_base_exc.py",
        ]);
        let rj_out = String::from_utf8_lossy(&rj.stdout);
        let rj_err = String::from_utf8_lossy(&rj.stderr);
        assert_eq!(
            rj.status.code(),
            Some(1),
            "ryjin -n {workers} must exit with code 1 (no worker crash):\nstdout:\n{rj_out}\nstderr:\n{rj_err}"
        );
        let summary = parse_llm_summary(&rj_out);
        assert_eq!(
            summary["passed"].as_u64(),
            Some(3),
            "workers={workers}: {summary}"
        );
        assert_eq!(
            summary["failed"].as_u64(),
            Some(3),
            "workers={workers}: {summary}"
        );
        assert_eq!(
            summary["skipped"].as_u64(),
            Some(0),
            "workers={workers}: {summary}"
        );
    }
}

#[test]
fn uncaught_keyboard_interrupt_subclass_does_not_crash_worker() {
    let repo = TempRepo::new("ki_subclass");
    if !repo.has_module("anyio") {
        eprintln!("skipping KeyboardInterrupt subclass test: anyio not installed");
        return;
    }
    repo.write(
        "pyproject.toml",
        r#"
[tool.pytest.ini_options]
anyio_mode = "auto"
"#,
    );
    repo.write(
        "tests/conftest.py",
        r#"
import pytest

@pytest.fixture(params=["asyncio"])
def anyio_backend(request):
    return request.param
"#,
    );
    repo.write(
        "tests/test_ki_sub.py",
        r#"
import asyncio


class CustomKI(KeyboardInterrupt):
    pass


async def test_raises_custom_ki():
    await asyncio.sleep(0.01)
    raise CustomKI("subclass_ki")


async def test_sibling_still_passes():
    await asyncio.sleep(0.01)
    assert True
"#,
    );

    let rj = repo.run_ryjin(&[
        "--cold",
        "--python",
        &repo.python,
        "-n",
        "2",
        "--llm",
        "tests/test_ki_sub.py",
    ]);
    let rj_out = String::from_utf8_lossy(&rj.stdout);
    let rj_err = String::from_utf8_lossy(&rj.stderr);
    assert_eq!(
        rj.status.code(),
        Some(1),
        "uncaught KeyboardInterrupt subclass must fail item cleanly without os._exit(2):\nstdout:\n{rj_out}\nstderr:\n{rj_err}"
    );
    let summary = parse_llm_summary(&rj_out);
    assert_eq!(summary["passed"].as_u64(), Some(1), "{summary}");
    assert_eq!(summary["failed"].as_u64(), Some(1), "{summary}");
}

#[test]
fn io_lanes_excludes_signal_subinterpreter_and_to_process_tests_from_batching() {
    let repo = TempRepo::new("io_lanes_non_hermetic");
    repo.write(
        "tests/test_hermetic.py",
        r#"
import asyncio

async def test_plain_sleep():
    await asyncio.sleep(0.01)
"#,
    );
    repo.write(
        "tests/test_os_kill.py",
        r#"
import asyncio, os, signal

async def test_kill():
    await asyncio.sleep(0.01)
    os.kill(os.getpid(), signal.SIGUSR1)
"#,
    );
    repo.write(
        "tests/test_raise_signal.py",
        r#"
import asyncio, signal

async def test_raise():
    await asyncio.sleep(0.01)
    signal.raise_signal(signal.SIGUSR1)
"#,
    );
    repo.write(
        "tests/test_signal_handler.py",
        r#"
import asyncio, signal

async def test_sig():
    await asyncio.sleep(0.01)
    signal.signal(signal.SIGUSR1, signal.SIG_DFL)
"#,
    );
    repo.write(
        "tests/test_open_sig_recv.py",
        r#"
import asyncio
from anyio import open_signal_receiver

async def test_recv():
    await asyncio.sleep(0.01)
    _ = open_signal_receiver
"#,
    );
    repo.write(
        "tests/test_to_interp.py",
        r#"
import asyncio
from anyio import to_interpreter

async def test_interp():
    await asyncio.sleep(0.01)
    _ = to_interpreter
"#,
    );
    repo.write(
        "tests/test_to_proc.py",
        r#"
import asyncio
from anyio import to_process

async def test_proc():
    await asyncio.sleep(0.01)
    _ = to_process
"#,
    );

    let files: Vec<String> = [
        "tests/test_hermetic.py",
        "tests/test_os_kill.py",
        "tests/test_raise_signal.py",
        "tests/test_signal_handler.py",
        "tests/test_open_sig_recv.py",
        "tests/test_to_interp.py",
        "tests/test_to_proc.py",
    ]
    .into_iter()
    .map(String::from)
    .collect();

    let summary = classify_surviving_test_files(&repo.path, &files, &FxHashMap::default());
    assert_eq!(
        summary.hermetic_async_files,
        vec!["tests/test_hermetic.py".to_string()],
        "only plain async I/O file should be marked hermetic; signal/subinterp/to_process files must never batch"
    );
}

#[cfg(unix)]
#[test]
fn unraisable_warning_during_unconfigure_does_not_crash_forked_worker() {
    let repo = TempRepo::new("unconfigure_unraisable");
    repo.write(
        "pyproject.toml",
        r#"
[tool.pytest.ini_options]
filterwarnings = ["error"]
"#,
    );
    // Create a reference cycle holding an unclosed socket so GC during pytest_unconfigure
    // triggers ResourceWarning -> PytestUnraisableExceptionWarning under filterwarnings=["error"].
    repo.write(
        "tests/test_leaked_cycle.py",
        r#"
import socket

def test_socket_cycle_and_pass():
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    cycle = [s]
    cycle.append(cycle)
    del s, cycle
    assert True

def test_other_worker_pass():
    assert 2 + 2 == 4
"#,
    );

    let rj = repo.run_ryjin(&[
        "--cold",
        "--python",
        &repo.python,
        "-n",
        "2",
        "--llm",
        "tests/test_leaked_cycle.py",
    ]);
    let rj_out = String::from_utf8_lossy(&rj.stdout);
    let rj_err = String::from_utf8_lossy(&rj.stderr);
    assert!(
        rj.status.success(),
        "unraisable warning during cfg._ensure_unconfigure must not crash worker with os._exit(2):\nstdout:\n{rj_out}\nstderr:\n{rj_err}"
    );
    let summary = parse_llm_summary(&rj_out);
    assert_eq!(summary["passed"].as_u64(), Some(2), "{summary}");
    assert_eq!(summary["failed"].as_u64(), Some(0), "{summary}");
}

#[cfg(unix)]
#[test]
fn subprocess_zygote_honors_pythonunbuffered_env_and_flag_semantics() {
    let repo = TempRepo::new("pythonunbuffered");
    repo.write(
        "tests/test_unbuffered.py",
        r#"
import os
import select
import subprocess
import sys
import pytest


@pytest.mark.parametrize(
    ("flags", "env_override", "expect_unbuf"),
    [
        (["-u"], {"PYTHONUNBUFFERED": ""}, True),
        ([], {"PYTHONUNBUFFERED": "1"}, True),
        (["-u", "-E"], {"PYTHONUNBUFFERED": ""}, True),
        (["-u", "-I"], {"PYTHONUNBUFFERED": ""}, True),
        (["-E"], {"PYTHONUNBUFFERED": "1"}, False),
        (["-I"], {"PYTHONUNBUFFERED": "1"}, False),
        ([], {"PYTHONUNBUFFERED": ""}, False),
    ],
)
def test_unbuffered_mode_matches_cpython(flags, env_override, expect_unbuf):
    env = {**os.environ, **env_override}
    code = (
        "import sys; "
        "print(f'{type(sys.stdout.buffer).__name__}:{sys.stdout.line_buffering}:{sys.stdout.write_through}')"
    )
    res = subprocess.run(
        [sys.executable, *flags, "-c", code],
        capture_output=True,
        text=True,
        env=env,
        check=True,
    )
    buf_name, line_buf, write_through = res.stdout.strip().split(":")
    if expect_unbuf:
        assert (buf_name, line_buf, write_through) == ("FileIO", "False", "True")
    else:
        assert (buf_name, write_through) == ("BufferedWriter", "False")


@pytest.mark.parametrize(
    ("flags", "env_override"),
    [
        (["-u"], {}),
        ([], {"PYTHONUNBUFFERED": "1"}),
    ],
    ids=["flag", "env"],
)
def test_line_and_partial_output_arrive_while_child_runs(flags, env_override):
    env = {**os.environ, **env_override}
    code = "import sys, time; print('Watching ...'); sys.stdout.write('ready'); time.sleep(4)"
    proc = subprocess.Popen(
        [sys.executable, *flags, "-c", code],
        stdout=subprocess.PIPE,
        env=env,
    )
    try:
        assert proc.stdout is not None
        ready = select.select([proc.stdout], [], [], 2.5)[0]
        assert ready, "nothing arrived while child kept running"
        chunk = os.read(proc.stdout.fileno(), 128)
        assert b"Watching ..." in chunk
    finally:
        proc.kill()
        proc.communicate()
"#,
    );

    let rj = repo.run_ryjin(&[
        "--cold",
        "--python",
        &repo.python,
        "-n",
        "1",
        "--llm",
        "tests/test_unbuffered.py",
    ]);
    let rj_out = String::from_utf8_lossy(&rj.stdout);
    let rj_err = String::from_utf8_lossy(&rj.stderr);
    assert!(
        rj.status.success(),
        "PYTHONUNBUFFERED regression test failed:\nstdout:\n{rj_out}\nstderr:\n{rj_err}"
    );
    let summary = parse_llm_summary(&rj_out);
    assert_eq!(summary["passed"].as_u64(), Some(9), "{summary}");
    assert_eq!(summary["failed"].as_u64(), Some(0), "{summary}");
}
