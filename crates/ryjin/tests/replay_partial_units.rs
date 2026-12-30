//! Integration tests for partial hermetic slice replay inside mixed test files.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempRepo {
    path: PathBuf,
    probe_dir: PathBuf,
    python: String,
}

impl TempRepo {
    fn new(prefix: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("ryjin_rp_{prefix}_{pid}_{id}"));
        let probe_dir = std::env::temp_dir().join(format!("ryjin_rp_probe_{prefix}_{pid}_{id}"));
        let _ = fs::remove_dir_all(&path);
        let _ = fs::remove_dir_all(&probe_dir);
        fs::create_dir_all(&path).unwrap();
        fs::create_dir_all(&probe_dir).unwrap();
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
            probe_dir,
            python,
        }
    }

    fn write(&self, rel: &str, content: &str) {
        let full = self.path.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(full, content).unwrap();
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_ryjin"))
            .arg("run")
            .arg("--python")
            .arg(&self.python)
            .args(args)
            .current_dir(&self.path)
            .output()
            .expect("failed to execute ryjin")
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
        let _ = fs::remove_dir_all(&self.probe_dir);
    }
}

fn read_lines(path: &Path) -> Vec<String> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

#[test]
fn static_subprocess_test_splits_file_and_replays_pure_slice_with_exact_coverage() {
    let repo = TempRepo::new("static_split");
    let pure_log = repo.probe_dir.join("pure.log");
    let sub_log = repo.probe_dir.join("sub.log");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"demo\"\nversion = \"0\"\n",
    );
    repo.write("pkg/__init__.py", "");
    repo.write(
        "pkg/calc.py",
        r#"
def pure_branch(x: int) -> int:
    if x > 0:
        return x * 2
    return 0

def cli_branch(x: int) -> int:
    if x == 7:
        return 70
    return 1
"#,
    );
    repo.write(
        "tests/conftest.py",
        r#"
import pytest

@pytest.fixture(scope="session", autouse=True)
def pure_session_fixture():
    yield "ok"
"#,
    );
    repo.write(
        "tests/test_mixed.py",
        &format!(
            r#"
import subprocess
import sys
from pathlib import Path
from pkg.calc import cli_branch, pure_branch

PURE_LOG = Path({pure_log:?})
SUB_LOG = Path({sub_log:?})

def test_pure_pos():
    with PURE_LOG.open("a", encoding="utf-8") as fh:
        fh.write("pos\n")
    assert pure_branch(2) == 4

def test_pure_zero():
    with PURE_LOG.open("a", encoding="utf-8") as fh:
        fh.write("zero\n")
    assert pure_branch(0) == 0

def test_cli_subproc():
    with SUB_LOG.open("a", encoding="utf-8") as fh:
        fh.write("cli\n")
    res = subprocess.run([sys.executable, "-c", "print(7)"], check=True, capture_output=True, text=True)
    assert cli_branch(int(res.stdout.strip())) == 70
"#
        ),
    );

    let cov_json_1 = repo.probe_dir.join("cov1.json");
    let cov_json_2 = repo.probe_dir.join("cov2.json");

    // Run 1: records partial hermetic slice (pure tests) and runs subprocess test live.
    let r1 = repo.run(&[
        "--cold",
        "--backend",
        "fork",
        "-n",
        "1",
        "--replay-cache",
        "--cov",
        "pkg",
        "--cov-branch",
        "--cov-report",
        &format!("json:{}", cov_json_1.display()),
        "tests/test_mixed.py",
    ]);
    assert_eq!(
        r1.status.code(),
        Some(0),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&r1.stdout),
        String::from_utf8_lossy(&r1.stderr)
    );
    assert_eq!(read_lines(&pure_log).len(), 2);
    assert_eq!(read_lines(&sub_log).len(), 1);

    // Run 2: replays the pure slice without executing pure tests, runs only test_cli_subproc.
    let _ = fs::remove_file(&pure_log);
    let _ = fs::remove_file(&sub_log);
    let r2 = repo.run(&[
        "--cold",
        "--backend",
        "fork",
        "-n",
        "1",
        "--replay-cache",
        "--cov",
        "pkg",
        "--cov-branch",
        "--cov-report",
        &format!("json:{}", cov_json_2.display()),
        "tests/test_mixed.py",
    ]);
    assert_eq!(
        r2.status.code(),
        Some(0),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&r2.stdout),
        String::from_utf8_lossy(&r2.stderr)
    );
    let r2_out = String::from_utf8_lossy(&r2.stdout);
    assert!(
        r2_out.contains("3 passed"),
        "expected 3 passed on replay run, got:\n{r2_out}"
    );
    let cache_dump = fs::read_to_string(repo.path.join(".ryjin_cache").join("replay_v1.json"))
        .unwrap_or_else(|_| "<missing>".to_string());
    assert!(
        read_lines(&pure_log).is_empty(),
        "pure slice should be replayed, not re-executed: {:?}\nr1={}\nr2={}\ncache={}",
        read_lines(&pure_log),
        String::from_utf8_lossy(&r1.stdout),
        r2_out,
        cache_dump
    );
    assert_eq!(
        read_lines(&sub_log),
        vec!["cli"],
        "subprocess test must still execute live on replay run"
    );

    let j1: serde_json::Value = serde_json::from_slice(&fs::read(&cov_json_1).unwrap()).unwrap();
    let j2: serde_json::Value = serde_json::from_slice(&fs::read(&cov_json_2).unwrap()).unwrap();
    assert_eq!(
        j1["files"]["pkg/calc.py"]["executed_lines"], j2["files"]["pkg/calc.py"]["executed_lines"],
        "line coverage must match between record and partial replay"
    );
    assert_eq!(
        j1["files"]["pkg/calc.py"]["executed_branches"],
        j2["files"]["pkg/calc.py"]["executed_branches"],
        "branch coverage must match between record and partial replay"
    );
}

#[test]
fn runtime_hidden_subprocess_converges_to_partial_replay_by_run_three() {
    let repo = TempRepo::new("runtime_hidden");
    let pure_log = repo.probe_dir.join("pure.log");
    let sub_log = repo.probe_dir.join("sub.log");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"demo\"\nversion = \"0\"\n",
    );
    repo.write("pkg/__init__.py", "");
    repo.write(
        "pkg/invoker.py",
        r#"
import subprocess
import sys

def run_helper() -> str:
    return subprocess.run([sys.executable, "-c", "print('ok')"], check=True, capture_output=True, text=True).stdout.strip()
"#,
    );
    repo.write(
        "tests/test_indirect.py",
        &format!(
            r#"
from pathlib import Path
from pkg.invoker import run_helper

PURE_LOG = Path({pure_log:?})
SUB_LOG = Path({sub_log:?})

def test_pure_one():
    with PURE_LOG.open("a", encoding="utf-8") as fh:
        fh.write("one\n")
    assert 1 + 1 == 2

def test_pure_two():
    with PURE_LOG.open("a", encoding="utf-8") as fh:
        fh.write("two\n")
    assert 2 + 2 == 4

def test_hidden_subproc():
    with SUB_LOG.open("a", encoding="utf-8") as fh:
        fh.write("sub\n")
    assert run_helper() == "ok"
"#
        ),
    );

    // Run 1 discovers test_hidden_subproc at runtime and persists live_nodes.
    let r1 = repo.run(&[
        "--cold",
        "--backend",
        "fork",
        "-n",
        "1",
        "--replay-cache",
        "tests/test_indirect.py",
    ]);
    assert_eq!(r1.status.code(), Some(0));

    // Run 2 splits test_hidden_subproc out and records a clean hermetic partial slice.
    let r2 = repo.run(&[
        "--cold",
        "--backend",
        "fork",
        "-n",
        "1",
        "--replay-cache",
        "tests/test_indirect.py",
    ]);
    assert_eq!(r2.status.code(), Some(0));

    // Run 3 replays the two pure tests and executes only test_hidden_subproc live.
    let _ = fs::remove_file(&pure_log);
    let _ = fs::remove_file(&sub_log);
    let r3 = repo.run(&[
        "--cold",
        "--backend",
        "fork",
        "-n",
        "1",
        "--replay-cache",
        "tests/test_indirect.py",
    ]);
    assert_eq!(r3.status.code(), Some(0));
    let r3_out = String::from_utf8_lossy(&r3.stdout);
    assert!(r3_out.contains("3 passed"), "got:\n{r3_out}");
    assert!(
        read_lines(&pure_log).is_empty(),
        "expected pure tests replayed on run 3, got {:?}",
        read_lines(&pure_log)
    );
    assert_eq!(read_lines(&sub_log), vec!["sub"]);
}

#[test]
fn non_hermetic_module_fixture_poisons_whole_file_instead_of_partial_replay() {
    let repo = TempRepo::new("module_fixture_poison");
    let pure_log = repo.probe_dir.join("pure.log");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"demo\"\nversion = \"0\"\n",
    );
    repo.write(
        "tests/test_mod_fx.py",
        &format!(
            r#"
import subprocess
import sys
from pathlib import Path
import pytest

PURE_LOG = Path({pure_log:?})

@pytest.fixture(scope="module", autouse=True)
def mod_subproc():
    subprocess.run([sys.executable, "-c", "pass"], check=True)
    yield

def test_a():
    with PURE_LOG.open("a", encoding="utf-8") as fh:
        fh.write("a\n")
    assert True

def test_b():
    with PURE_LOG.open("a", encoding="utf-8") as fh:
        fh.write("b\n")
    assert True
"#
        ),
    );

    for run_idx in 0..3 {
        let _ = fs::remove_file(&pure_log);
        let out = repo.run(&[
            "--cold",
            "--backend",
            "fork",
            "-n",
            "1",
            "--replay-cache",
            "tests/test_mod_fx.py",
        ]);
        assert_eq!(out.status.code(), Some(0));
        assert_eq!(
            read_lines(&pure_log).len(),
            2,
            "run {run_idx}: non-hermetic module fixture must poison the entire file"
        );
    }
}

#[test]
fn parallel_workers_split_mixed_file_and_replay_pure_slice() {
    let repo = TempRepo::new("parallel_split");
    let pure_dir = repo.probe_dir.join("pure_hits");
    let sub_log = repo.probe_dir.join("sub.log");
    fs::create_dir_all(&pure_dir).unwrap();
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"demo\"\nversion = \"0\"\n",
    );
    let mut body = format!(
        r#"
import subprocess
import sys
import time
from pathlib import Path

PURE_DIR = Path({pure_dir:?})
SUB_LOG = Path({sub_log:?})

def test_cli_subproc():
    with SUB_LOG.open("a", encoding="utf-8") as fh:
        fh.write("cli\n")
    subprocess.run([sys.executable, "-c", "pass"], check=True)
"#
    );
    for i in 0..16 {
        body.push_str(&format!(
            "\ndef test_pure_{i}():\n    time.sleep(0.01)\n    (PURE_DIR / 'p{i}.txt').write_text('1', encoding='utf-8')\n    assert {i} >= 0\n"
        ));
    }
    repo.write("tests/test_par_mixed.py", &body);

    let r1 = repo.run(&[
        "--cold",
        "--backend",
        "fork",
        "-n",
        "2",
        "--replay-cache",
        "tests/test_par_mixed.py",
    ]);
    assert_eq!(
        r1.status.code(),
        Some(0),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&r1.stdout),
        String::from_utf8_lossy(&r1.stderr)
    );
    assert_eq!(fs::read_dir(&pure_dir).unwrap().count(), 16);
    assert_eq!(read_lines(&sub_log).len(), 1);

    let _ = fs::remove_dir_all(&pure_dir);
    fs::create_dir_all(&pure_dir).unwrap();
    let _ = fs::remove_file(&sub_log);
    let r2 = repo.run(&[
        "--cold",
        "--backend",
        "fork",
        "-n",
        "2",
        "--replay-cache",
        "tests/test_par_mixed.py",
    ]);
    assert_eq!(
        r2.status.code(),
        Some(0),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&r2.stdout),
        String::from_utf8_lossy(&r2.stderr)
    );
    let r2_out = String::from_utf8_lossy(&r2.stdout);
    assert!(r2_out.contains("17 passed"), "got:\n{r2_out}");
    let cache_dump = fs::read_to_string(repo.path.join(".ryjin_cache").join("replay_v1.json"))
        .unwrap_or_else(|_| "<missing>".to_string());
    let pure_hits: Vec<_> = fs::read_dir(&pure_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert!(
        pure_hits.is_empty(),
        "parallel pure slice should replay cleanly, got {pure_hits:?}\nr1={}\nr2={}\ncache={}",
        String::from_utf8_lossy(&r1.stdout),
        r2_out,
        cache_dump
    );
    assert_eq!(read_lines(&sub_log), vec!["cli"]);
}

#[test]
fn dynamic_parametrize_glob_disables_partial_replay_and_sees_new_case() {
    let repo = TempRepo::new("dyn_param_glob");
    let pure_log = repo.probe_dir.join("pure.log");
    let case_log = repo.probe_dir.join("cases.log");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"demo\"\nversion = \"0\"\n",
    );
    repo.write("cases/a.txt", "alpha");
    repo.write(
        "tests/test_cases.py",
        &format!(
            r#"
import subprocess
import sys
from pathlib import Path
import pytest

PURE_LOG = Path({pure_log:?})
CASE_LOG = Path({case_log:?})

def test_pure():
    with PURE_LOG.open("a", encoding="utf-8") as fh:
        fh.write("pure\n")
    assert True

@pytest.mark.parametrize("case_path", sorted(Path("cases").glob("*.txt")))
def test_cli_case(case_path):
    with CASE_LOG.open("a", encoding="utf-8") as fh:
        fh.write(f"{{case_path.name}}\n")
    subprocess.run([sys.executable, "-c", "pass"], check=True)
"#
        ),
    );

    let r1 = repo.run(&[
        "--cold",
        "--backend",
        "fork",
        "-n",
        "1",
        "--replay-cache",
        "tests/test_cases.py",
    ]);
    assert_eq!(r1.status.code(), Some(0));
    assert_eq!(read_lines(&case_log), vec!["a.txt"]);

    // Adding a new data file must be discovered on the next run (not silently omitted).
    repo.write("cases/b.txt", "beta");
    let _ = fs::remove_file(&pure_log);
    let _ = fs::remove_file(&case_log);
    let r2 = repo.run(&[
        "--cold",
        "--backend",
        "fork",
        "-n",
        "1",
        "--replay-cache",
        "tests/test_cases.py",
    ]);
    assert_eq!(r2.status.code(), Some(0));
    assert_eq!(read_lines(&case_log), vec!["a.txt", "b.txt"]);
    assert_eq!(read_lines(&pure_log), vec!["pure"]);
}

#[test]
fn background_thread_subprocess_poisons_whole_file_instead_of_active_test() {
    let repo = TempRepo::new("bg_thread_poison");
    let pure_log = repo.probe_dir.join("pure.log");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"demo\"\nversion = \"0\"\n",
    );
    repo.write(
        "tests/test_bg_thread.py",
        &format!(
            r#"
import subprocess
import sys
import threading
from pathlib import Path

PURE_LOG = Path({pure_log:?})
GATE = threading.Event()
DONE = threading.Event()

def _worker():
    GATE.wait(timeout=5)
    subprocess.run([sys.executable, "-c", "pass"], check=True)
    DONE.set()

def test_a_spawns_thread():
    with PURE_LOG.open("a", encoding="utf-8") as fh:
        fh.write("a\n")
    t = threading.Thread(target=_worker, daemon=True)
    t.start()
    assert True

def test_b_unblocks_thread():
    GATE.set()
    assert DONE.wait(timeout=5)
"#
        ),
    );

    for run_idx in 0..3 {
        let _ = fs::remove_file(&pure_log);
        let out = repo.run(&[
            "--cold",
            "--backend",
            "fork",
            "-n",
            "1",
            "--replay-cache",
            "tests/test_bg_thread.py",
        ]);
        assert_eq!(out.status.code(), Some(0));
        assert_eq!(
            read_lines(&pure_log),
            vec!["a"],
            "run {run_idx}: background thread subprocess must poison whole file"
        );
    }
}

#[test]
fn shared_fixture_teardown_subprocess_after_live_item_poisons_file() {
    let repo = TempRepo::new("teardown_poison");
    let pure_log = repo.probe_dir.join("pure.log");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"demo\"\nversion = \"0\"\n",
    );
    repo.write(
        "tests/test_td_poison.py",
        &format!(
            r#"
import subprocess
import sys
from pathlib import Path
import pytest

PURE_LOG = Path({pure_log:?})

@pytest.fixture(scope="module")
def mod_td_subproc():
    yield
    subprocess.run([sys.executable, "-c", "pass"], check=True)

def test_pure_uses_fixture(mod_td_subproc):
    with PURE_LOG.open("a", encoding="utf-8") as fh:
        fh.write("pure\n")
    assert True

def test_live_subproc():
    subprocess.run([sys.executable, "-c", "pass"], check=True)
"#
        ),
    );

    for run_idx in 0..3 {
        let _ = fs::remove_file(&pure_log);
        let out = repo.run(&[
            "--cold",
            "--backend",
            "fork",
            "-n",
            "1",
            "--replay-cache",
            "tests/test_td_poison.py",
        ]);
        assert_eq!(
            out.status.code(),
            Some(0),
            "run {run_idx} stdout={}\nstderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            read_lines(&pure_log).len(),
            1,
            "run {run_idx}: shared fixture teardown subprocess must poison whole file"
        );
    }
}

#[test]
fn mixed_file_preserves_collected_order_when_live_test_mutates_module_state() {
    let repo = TempRepo::new("order_preserve");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"demo\"\nversion = \"0\"\n",
    );
    repo.write(
        "tests/test_order.py",
        r#"
import subprocess
import sys

SHARED = []

def test_first_subproc():
    subprocess.run([sys.executable, "-c", "pass"], check=True)
    SHARED.append("from_sub")

def test_second_reads_shared():
    assert SHARED == ["from_sub"]
"#,
    );

    for run_idx in 0..2 {
        let out = repo.run(&[
            "--cold",
            "--backend",
            "fork",
            "-n",
            "1",
            "--replay-cache",
            "tests/test_order.py",
        ]);
        assert_eq!(
            out.status.code(),
            Some(0),
            "run {run_idx} failed (order broken?)\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
