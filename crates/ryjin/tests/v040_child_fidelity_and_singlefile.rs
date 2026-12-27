//! Integration tests for subprocess fork-server child process fidelity and
//! single-file parallel worker splitting (cold and with cached durations).

use serde_json::Value;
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
            "ryjin_child_singlefile_{prefix}_{}_{id}",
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
                } else if Command::new("python3")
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
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ryjin"));
        cmd.arg("--root")
            .arg(&self.path)
            .args(args)
            .current_dir(&self.path)
            .env_remove("PYTEST_ADDOPTS")
            .stdin(Stdio::null());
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

#[cfg(unix)]
#[test]
fn fork_server_child_fidelity_matches_real_python_subprocesses() {
    let mut repo = TempRepo::new("child_fidelity");
    repo.stop_daemon = true;
    repo.write(
        "pyproject.toml",
        r#"[project]
name = "cpkg"
version = "0.1.0"

[project.scripts]
cpkg = "cpkg.main:main"
"#,
    );
    repo.write("src/cpkg/__init__.py", "");
    repo.write(
        "src/cpkg/main.py",
        r#"import warnings

def main():
    warnings.warn("deprecated", DeprecationWarning)
"#,
    );
    repo.write(
        "tests/test_child.py",
        r#"import os
import resource
import signal
import subprocess
import sys

ENV = {**os.environ, "PYTHONPATH": "src"}


def child(code, *flags, env=ENV, **kwargs):
    return subprocess.run(
        [sys.executable, *flags, "-c", code],
        capture_output=True,
        text=True,
        env=env,
        check=False,
        **kwargs,
    )


def test_hash_seed_differs_between_children():
    env = {k: v for k, v in ENV.items() if k != "PYTHONHASHSEED"}
    assert len({child("print(hash('a'))", env=env).stdout for _ in range(4)}) == 4


def test_package_is_not_loaded_before_the_child_asks():
    assert child("import sys; print(sorted(m for m in sys.modules if m.startswith('cpkg')))").stdout == "[]\n"


def test_default_warning_filters():
    result = child("from cpkg.main import main; main()")
    assert result.stderr == ""


def test_traceback_names_only_the_child_code():
    result = child("raise ValueError('x')")
    assert result.stderr.count("  File ") == 1, result.stderr


def test_non_daemon_thread_finishes():
    code = "import threading,time\nthreading.Thread(target=lambda: (time.sleep(0.1), print('done', flush=True))).start()"
    assert child(code).stdout == "done\n"


def test_closed_pipe_raises():
    code = "import os,sys\nr,w=os.pipe(); os.close(r)\ntry: os.write(w,b'x')\nexcept BrokenPipeError: print('broken pipe')"
    result = child(code)
    assert (result.returncode, result.stdout) == (0, "broken pipe\n")


def test_interrupt_raises_keyboard_interrupt():
    code = "import os,signal,time\ntry:\n os.kill(os.getpid(),signal.SIGINT); time.sleep(1)\nexcept KeyboardInterrupt: print('interrupted')"
    assert child(code).stdout == "interrupted\n"


def test_umask_is_inherited():
    old = os.umask(0o077)
    try:
        assert child("import os; print(oct(os.umask(0)))").stdout == "0o77\n"
    finally:
        os.umask(old)


def test_resource_limit_is_inherited():
    soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
    resource.setrlimit(resource.RLIMIT_NOFILE, (200, hard))
    try:
        assert child("import resource; print(resource.getrlimit(resource.RLIMIT_NOFILE)[0])").stdout == "200\n"
    finally:
        resource.setrlimit(resource.RLIMIT_NOFILE, (soft, hard))


def test_no_bytecode_flag():
    assert child("import sys; print(sys.dont_write_bytecode)", "-B").stdout == "True\n"


def test_dev_mode_variable():
    assert child("import sys; print(sys.flags.dev_mode)", env={**ENV, "PYTHONDEVMODE": "1"}).stdout == "True\n"


def test_parent_is_the_test_process():
    assert child("import os; print(os.getppid())").stdout == f"{os.getpid()}\n"


def test_path_starts_with_the_current_directory():
    assert child("import sys; print(repr(sys.path[0]))").stdout == "''\n"


def test_unencodable_output_fails():
    assert child(r"print('\ud800')").returncode == 1


def test_command_line_of_the_interpreter():
    assert child("import sys; print(sys.orig_argv[1:2])").stdout == "['-c']\n"


def test_isolated_child_has_a_fresh_seed_too():
    assert len({child("print(hash('a'))", "-I").stdout for _ in range(4)}) == 4


def test_signal_exit_code():
    assert child("import os,signal; os.kill(os.getpid(), signal.SIGTERM)").returncode == -signal.SIGTERM
"#,
    );

    for mode in ["--cold", "--warm"] {
        let out = repo.run(&[mode, "--llm", "--python", &repo.python]);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(0),
            "{mode} child fidelity failed:\nstdout={stdout}\nstderr={stderr}"
        );
        let summary = parse_summary(&out.stdout);
        assert_eq!(summary["passed"].as_u64(), Some(17));
        assert_eq!(summary["failed"].as_u64(), Some(0));
    }
}

#[cfg(unix)]
#[test]
fn single_file_with_balanced_sys_modules_and_monkeypatch_splits_across_workers() {
    let repo = TempRepo::new("single_file_split");
    repo.write(
        "tests/test_single_large.py",
        r#"import os
import sys
import time
from pathlib import Path
from types import ModuleType
import pytest


def _record_pid(marker_dir: Path, idx: int) -> None:
    (marker_dir / f"item_{idx}.pid").write_text(str(os.getpid()), encoding="utf-8")


@pytest.mark.parametrize("idx", list(range(6)))
def test_concurrent_work(idx: int, monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
    monkeypatch.setenv("SINGLE_FILE_TEST_IDX", str(idx))
    monkeypatch.chdir(tmp_path)
    marker_dir = Path(os.environ["RYJIN_PID_MARKER_DIR"])
    _record_pid(marker_dir, idx)
    time.sleep(0.15)
    assert os.environ["SINGLE_FILE_TEST_IDX"] == str(idx)


def test_balanced_dynamic_sys_modules(tmp_path: Path) -> None:
    mod_name = f"ephemeral_mod_{os.getpid()}"
    sys.modules[mod_name] = ModuleType(mod_name)
    try:
        assert mod_name in sys.modules
    finally:
        sys.modules.pop(mod_name, None)


def test_finally_only_sys_modules_cleanup(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    pkg_name = f"ephemeral_pkg_{os.getpid()}"
    (tmp_path / f"{pkg_name}.py").write_text("VALUE = 1\n", encoding="utf-8")
    monkeypatch.syspath_prepend(str(tmp_path))
    try:
        __import__(pkg_name)
        assert pkg_name in sys.modules
    finally:
        sys.modules.pop(pkg_name, None)
"#,
    );

    // Static plan must not lock the single file as stateful-order-locked.
    let plan = repo.run(&["plan", "--json", "-n", "3", "tests/test_single_large.py"]);
    assert_eq!(plan.status.code(), Some(0));
    let plan_val: Value = serde_json::from_slice(&plan.stdout).unwrap();
    assert_eq!(plan_val["stateful_order_locked_files"].as_u64(), Some(0));

    // Cold run with `-n 3` uses all 3 workers concurrently.
    let marker_cold = repo.path.join("markers_cold");
    fs::create_dir_all(&marker_cold).unwrap();
    let cold_out = Command::new(env!("CARGO_BIN_EXE_ryjin"))
        .arg("--root")
        .arg(&repo.path)
        .args([
            "--cold",
            "--python",
            &repo.python,
            "-n",
            "3",
            "tests/test_single_large.py",
        ])
        .current_dir(&repo.path)
        .env("RYJIN_PID_MARKER_DIR", &marker_cold)
        .env_remove("PYTEST_ADDOPTS")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let cold_stdout = String::from_utf8_lossy(&cold_out.stdout);
    let cold_stderr = String::from_utf8_lossy(&cold_out.stderr);
    assert_eq!(
        cold_out.status.code(),
        Some(0),
        "cold single-file split failed:\nstdout={cold_stdout}\nstderr={cold_stderr}"
    );
    assert!(
        cold_stdout.contains("8 passed, 0 failed") && cold_stdout.contains("workers=3"),
        "expected 8 passed and workers=3 in cold output:\n{cold_stdout}"
    );
    let cold_pids: std::collections::BTreeSet<String> = fs::read_dir(&marker_cold)
        .unwrap()
        .filter_map(|e| fs::read_to_string(e.ok()?.path()).ok())
        .collect();
    assert!(
        cold_pids.len() >= 2,
        "expected items to execute across multiple worker PIDs, got {cold_pids:?}"
    );

    // Seed fast cached durations (< 150ms total, len(rem) <= dominant_thresh) and re-verify
    // that `-n 3` still splits across all 3 workers instead of collapsing into a single chunk.
    repo.write(
        ".ryjin_cache/unit_durations_v1.json",
        r#"{"tests/test_single_large.py": 20.0}"#,
    );
    let marker_cached = repo.path.join("markers_cached");
    fs::create_dir_all(&marker_cached).unwrap();
    let cached_out = Command::new(env!("CARGO_BIN_EXE_ryjin"))
        .arg("--root")
        .arg(&repo.path)
        .args([
            "--cold",
            "--python",
            &repo.python,
            "-n",
            "3",
            "tests/test_single_large.py",
        ])
        .current_dir(&repo.path)
        .env("RYJIN_PID_MARKER_DIR", &marker_cached)
        .env_remove("PYTEST_ADDOPTS")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let cached_stdout = String::from_utf8_lossy(&cached_out.stdout);
    let cached_stderr = String::from_utf8_lossy(&cached_out.stderr);
    assert_eq!(
        cached_out.status.code(),
        Some(0),
        "cached-duration single-file split failed:\nstdout={cached_stdout}\nstderr={cached_stderr}"
    );
    assert!(
        cached_stdout.contains("8 passed, 0 failed") && cached_stdout.contains("workers=3"),
        "expected 8 passed and workers=3 in cached-duration output:\n{cached_stdout}"
    );
    let cached_pids: std::collections::BTreeSet<String> = fs::read_dir(&marker_cached)
        .unwrap()
        .filter_map(|e| fs::read_to_string(e.ok()?.path()).ok())
        .collect();
    assert!(
        cached_pids.len() >= 2,
        "expected cached-duration run to execute across multiple worker PIDs, got {cached_pids:?}"
    );
}
