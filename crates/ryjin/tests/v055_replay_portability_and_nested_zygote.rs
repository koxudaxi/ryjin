//! Regression tests for CI-portable `--replay-cache`, `tests/data/` tracking,
//! negative-existence probes, virtualenv read ignoring, and nested `_subproc_zygote`.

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
            "ryjin_v055_replay_{prefix}_{}_{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        let python = std::env::var("RYJIN_TEST_PYTHON")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
                for rel in [
                    ".venv/bin/python",
                    ".venv/Scripts/python.exe",
                    "/tmp/dcg-ryjin-test/.venv/bin/python",
                ] {
                    let cand = if Path::new(rel).is_absolute() {
                        PathBuf::from(rel)
                    } else {
                        repo_root.join(rel)
                    };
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
        Self { path, python }
    }

    fn write(&self, rel: &str, contents: &str) {
        let full = self.path.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(full, contents).unwrap();
    }

    fn run_at(
        &self,
        dir: &Path,
        args: &[&str],
        extra_env: &[(&str, &str)],
    ) -> std::process::Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ryjin"));
        cmd.arg("--root")
            .arg(dir)
            .arg("--python")
            .arg(&self.python)
            .args(args)
            .current_dir(dir)
            .env_remove("PYTEST_ADDOPTS")
            .stdin(Stdio::null());
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.output().unwrap()
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn copy_dir_recursive(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap().flatten() {
        let s = entry.path();
        let d = dst.join(entry.file_name());
        if s.is_dir() {
            copy_dir_recursive(&s, &d);
        } else {
            fs::copy(&s, &d).unwrap();
        }
    }
}

#[test]
fn replay_ignores_venv_reads_tracks_missing_and_tests_data_py_files() {
    let repo = TempRepo::new("hermetic_data");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    );
    repo.write(".venv/pyvenv.cfg", "home = /usr/bin\n");
    repo.write(
        ".venv/lib/python3.14/site-packages/demo_pkg-1.0.dist-info/entry_points.txt",
        "[console_scripts]\n",
    );
    repo.write("tests/env/config.json", "{\"mode\": \"a\"}\n");
    repo.write("tests/data/fixture_mod.py", "VALUE = 42\n");
    let count_log = std::env::temp_dir().join(format!(
        "ryjin_v055_replay_exec_count_{}.log",
        std::process::id()
    ));
    let _ = fs::remove_file(&count_log);
    repo.write(
        "tests/test_replay_data.py",
        &format!(
            r#"
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
LOG = Path({count_log:?})

def test_reads_venv_missing_and_data_py() -> None:
    with LOG.open("a", encoding="utf-8") as fh:
        fh.write("run\n")
    ep = ROOT / ".venv/lib/python3.14/site-packages/demo_pkg-1.0.dist-info/entry_points.txt"
    assert ep.read_text(encoding="utf-8").startswith("[console_scripts]")
    missing_ep = ROOT / ".venv/lib/python3.14/site-packages/missing-1.0.dist-info/entry_points.txt"
    assert not missing_ep.exists()
    env_cfg = (ROOT / "tests/env/config.json").read_text(encoding="utf-8")
    assert "mode" in env_cfg
    opt = ROOT / "optional.toml"
    if opt.exists():
        assert "present" in opt.read_text(encoding="utf-8")
    else:
        try:
            opt.read_text(encoding="utf-8")
        except FileNotFoundError:
            pass
    data_py = (ROOT / "tests/data/fixture_mod.py").read_text(encoding="utf-8")
    assert "VALUE" in data_py
"#
        ),
    );

    // Run 1: record hermetic capsule.
    let r1 = repo.run_at(
        &repo.path,
        &["--cold", "--replay-cache", "-n", "1", "tests"],
        &[],
    );
    assert!(
        r1.status.success(),
        "run1 failed: {}",
        String::from_utf8_lossy(&r1.stderr)
    );
    assert_eq!(fs::read_to_string(&count_log).unwrap().lines().count(), 1);

    // Run 2: replay hit (exec_count stays 1).
    let r2 = repo.run_at(
        &repo.path,
        &["--cold", "--replay-cache", "-n", "1", "tests"],
        &[],
    );
    assert!(
        r2.status.success(),
        "run2 failed: {}",
        String::from_utf8_lossy(&r2.stderr)
    );
    let out2 = String::from_utf8_lossy(&r2.stdout);
    assert!(
        out2.contains("replay-cache")
            || fs::read_to_string(&count_log).unwrap().lines().count() == 1,
        "expected replay hit on run2: {out2}"
    );
    assert_eq!(fs::read_to_string(&count_log).unwrap().lines().count(), 1);

    // Edit tests/data/fixture_mod.py: MUST invalidate even though tests/data is skipped by AST scan.
    repo.write("tests/data/fixture_mod.py", "VALUE = 99\n");
    let r3 = repo.run_at(
        &repo.path,
        &["--cold", "--replay-cache", "-n", "1", "tests"],
        &[],
    );
    assert!(
        r3.status.success(),
        "run3 failed: {}",
        String::from_utf8_lossy(&r3.stderr)
    );
    assert_eq!(fs::read_to_string(&count_log).unwrap().lines().count(), 2);

    // Create previously missing optional.toml: MUST invalidate fail-closed negative-existence entry.
    repo.write("optional.toml", "present = true\n");
    let r4 = repo.run_at(
        &repo.path,
        &["--cold", "--replay-cache", "-n", "1", "tests"],
        &[],
    );
    assert!(
        r4.status.success(),
        "run4 failed: {}",
        String::from_utf8_lossy(&r4.stderr)
    );
    assert_eq!(fs::read_to_string(&count_log).unwrap().lines().count(), 3);

    // Edit ordinary data under tests/env/: MUST invalidate because tests/env has no pyvenv.cfg.
    repo.write("tests/env/config.json", "{\"mode\": \"b\"}\n");
    let r5 = repo.run_at(
        &repo.path,
        &["--cold", "--replay-cache", "-n", "1", "tests"],
        &[],
    );
    assert!(
        r5.status.success(),
        "run5 failed: {}",
        String::from_utf8_lossy(&r5.stderr)
    );
    assert_eq!(fs::read_to_string(&count_log).unwrap().lines().count(), 4);
    let _ = fs::remove_file(&count_log);
}

#[test]
fn replay_cache_is_portable_across_checkout_paths_and_ci_env() {
    let repo = TempRepo::new("portable_src");
    let moved_dir =
        std::env::temp_dir().join(format!("ryjin_v055_replay_moved_{}", std::process::id()));
    let _ = fs::remove_dir_all(&moved_dir);

    repo.write(
        "pyproject.toml",
        "[project]\nname = \"pkg\"\nversion = \"0.1.0\"\n",
    );
    repo.write(
        "src/pkg/__init__.py",
        "def add(a: int, b: int) -> int:\n    return a + b\n",
    );
    repo.write(
        "tests/test_pkg.py",
        r#"
from pkg import add

def test_add() -> None:
    assert add(2, 3) == 5
"#,
    );

    let r1 = repo.run_at(
        &repo.path,
        &["--cold", "--replay-cache", "--cov=pkg", "-n", "1", "tests"],
        &[("HOME", "/tmp/home_a"), ("GITHUB_RUN_ID", "101")],
    );
    assert!(
        r1.status.success(),
        "run1 failed: {}",
        String::from_utf8_lossy(&r1.stderr)
    );

    copy_dir_recursive(&repo.path, &moved_dir);
    let r2 = repo.run_at(
        &moved_dir,
        &["--cold", "--replay-cache", "--cov=pkg", "-n", "1", "tests"],
        &[("HOME", "/tmp/home_b"), ("GITHUB_RUN_ID", "202")],
    );
    let out2 = String::from_utf8_lossy(&r2.stdout);
    let err2 = String::from_utf8_lossy(&r2.stderr);
    let _ = fs::remove_dir_all(&moved_dir);
    assert!(
        r2.status.success(),
        "run2 failed: stdout={out2} stderr={err2}"
    );
    assert!(
        out2.contains("replay-cache"),
        "expected portable replay-cache hit in moved checkout: stdout={out2} stderr={err2}"
    );
}

#[cfg(unix)]
#[test]
fn nested_subproc_zygote_accelerates_grandchild_without_env_pollution() {
    let repo = TempRepo::new("nested_sz");
    let py_src = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../python")
        .canonicalize()
        .unwrap();
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    );
    repo.write(
        "child_worker.py",
        &format!(
            r#"
import os, subprocess, sys
assert not any(k.startswith("RYJIN_SUBPROC_ZYGOTE") for k in os.environ)
sys.path.insert(0, {py_src:?})
with subprocess.Popen(
    [sys.executable, "-I", "-c", "print('grandchild-ok')"],
    stdout=subprocess.PIPE,
    stderr=subprocess.PIPE,
    text=True,
) as proc:
    out, err = proc.communicate(timeout=15)
    assert proc.returncode == 0, err
    assert out.strip() == "grandchild-ok"
    assert getattr(proc, "_zygote_mode", False) is True
print("child-ok")
"#
        ),
    );
    repo.write(
        "tests/test_nested.py",
        r#"
import subprocess, sys
from pathlib import Path

def test_nested_grandchild_uses_fork_server() -> None:
    child = Path(__file__).resolve().parents[1] / "child_worker.py"
    p = subprocess.run([sys.executable, str(child)], capture_output=True, text=True, check=True)
    assert p.stdout.strip() == "child-ok"
"#,
    );
    let out = repo.run_at(
        &repo.path,
        &["--cold", "-n", "1", "tests/test_nested.py"],
        &[],
    );
    assert!(
        out.status.success(),
        "nested subproc zygote test failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(unix)]
#[test]
fn replay_preserves_hermeticity_across_shutil_rmtree_dir_fd() {
    let repo = TempRepo::new("dir_fd_rmtree");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    );
    repo.write("tests/data/payload.txt", "alpha\n");
    let count_log = std::env::temp_dir().join(format!(
        "ryjin_v055_dir_fd_count_{}.log",
        std::process::id()
    ));
    let _ = fs::remove_file(&count_log);
    repo.write(
        "tests/test_dir_fd.py",
        &format!(
            r#"
import os
import shutil
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
LOG = Path({count_log:?})

def test_rmtree_and_dir_fd_open(tmp_path: Path) -> None:
    with LOG.open("a", encoding="utf-8") as fh:
        fh.write("run\n")
    nested = tmp_path / "nested" / "sub"
    nested.mkdir(parents=True)
    (nested / "file.txt").write_text("temp", encoding="utf-8")
    shutil.rmtree(tmp_path / "nested")
    assert not nested.exists()

    data_dir = ROOT / "tests" / "data"
    dir_fd = os.open(data_dir, os.O_RDONLY)
    try:
        fd = os.open("payload.txt", os.O_RDONLY, dir_fd=dir_fd)
        try:
            content = os.read(fd, 64).decode("utf-8")
        finally:
            os.close(fd)
    finally:
        os.close(dir_fd)
    assert "alpha" in content or "beta" in content
"#
        ),
    );

    let r1 = repo.run_at(
        &repo.path,
        &["--cold", "--replay-cache", "-n", "1", "tests"],
        &[],
    );
    assert!(
        r1.status.success(),
        "run1 failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&r1.stdout),
        String::from_utf8_lossy(&r1.stderr)
    );
    assert_eq!(fs::read_to_string(&count_log).unwrap().lines().count(), 1);

    let r2 = repo.run_at(
        &repo.path,
        &["--cold", "--replay-cache", "-n", "1", "tests"],
        &[],
    );
    let out2 = String::from_utf8_lossy(&r2.stdout);
    assert!(
        r2.status.success(),
        "run2 failed:\nstdout={out2}\nstderr={}",
        String::from_utf8_lossy(&r2.stderr)
    );
    assert!(
        out2.contains("replay-cache"),
        "expected replay-cache hit on run2: {out2}"
    );
    assert_eq!(fs::read_to_string(&count_log).unwrap().lines().count(), 1);

    repo.write("tests/data/payload.txt", "beta\n");
    let r3 = repo.run_at(
        &repo.path,
        &["--cold", "--replay-cache", "-n", "1", "tests"],
        &[],
    );
    let out3 = String::from_utf8_lossy(&r3.stdout);
    assert!(
        r3.status.success(),
        "run3 failed:\nstdout={out3}\nstderr={}",
        String::from_utf8_lossy(&r3.stderr)
    );
    assert!(
        !out3.contains("replay-cache"),
        "expected replay miss after editing dir_fd-read file: {out3}"
    );
    assert_eq!(fs::read_to_string(&count_log).unwrap().lines().count(), 2);
    let _ = fs::remove_file(&count_log);
}

#[test]
fn replay_nondet_buckets_classify_symbols_and_time_freezers() {
    let fp = ryjin::replay_cache::fingerprint_module_source(
        r#"
import random
import time
import time_machine
import pytest
from datetime import datetime

_STATS: list[float] = []

def record_timing() -> None:
    t0 = time.perf_counter()
    _STATS.append(time.perf_counter() - t0)

def elapsed() -> float:
    t0 = time.perf_counter()
    return time.perf_counter() - t0

def assert_fast() -> None:
    t0 = time.perf_counter()
    assert time.perf_counter() - t0 < 10.0

def make_rand() -> float:
    return random.random()

def wall_now() -> datetime:
    return datetime.now()

@pytest.fixture(autouse=True)
def freeze_all():
    with time_machine.travel("2025-01-01", tick=False):
        yield

@pytest.fixture(autouse=True)
def ticking_clock():
    with time_machine.travel("2025-01-01", tick=True):
        yield

@pytest.fixture(autouse=True)
def conditional_freeze(request):
    if request.node.get_closest_marker("frozen"):
        with time_machine.travel("2025-01-01", tick=False):
            yield
    else:
        yield

@pytest.fixture(autouse=True)
def early_return_freeze(request):
    if not request.node.get_closest_marker("frozen"):
        return
    with time_machine.travel("2025-01-01", tick=False):
        yield
"#,
    );
    assert!(fp.uses_unmocked_nondeterminism);
    assert!(fp.nondet.defines_time_freezer);
    assert!(fp.nondet.nondet_timer_symbols.contains("record_timing"));
    assert!(
        !fp.nondet
            .nondet_timer_assert_symbols
            .contains("record_timing")
    );
    assert!(fp.nondet.nondet_timer_assert_symbols.contains("elapsed"));
    assert!(!fp.nondet.nondet_timer_symbols.contains("elapsed"));
    assert!(
        fp.nondet
            .nondet_timer_assert_symbols
            .contains("assert_fast")
    );
    assert!(fp.nondet.nondet_rng_symbols.contains("make_rand"));
    assert!(fp.nondet.nondet_wallclock_symbols.contains("wall_now"));
    assert!(
        fp.nondet
            .autouse_time_freeze_fixtures
            .contains("freeze_all")
    );
    assert!(
        !fp.nondet
            .autouse_time_freeze_fixtures
            .contains("ticking_clock")
    );
    assert!(
        !fp.nondet
            .autouse_time_freeze_fixtures
            .contains("conditional_freeze")
    );
    assert!(
        !fp.nondet
            .autouse_time_freeze_fixtures
            .contains("early_return_freeze")
    );
}

#[test]
fn replay_symbol_scoped_nondet_allows_telemetry_and_denies_timers_and_rng() {
    let repo = TempRepo::new("sym_nondet");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    );
    repo.write(
        "tests/conftest.py",
        r#"
import random
import time

_STATS: list[float] = []

def record_timing() -> None:
    t0 = time.perf_counter()
    _STATS.append(time.perf_counter() - t0)

def elapsed() -> float:
    t0 = time.perf_counter()
    return time.perf_counter() - t0

def assert_fast() -> None:
    t0 = time.perf_counter()
    assert time.perf_counter() - t0 < 10.0

def unused_rng() -> float:
    return random.random()
"#,
    );
    repo.write(
        "tests/test_det.py",
        r#"
from conftest import record_timing

def test_det() -> None:
    record_timing()
    assert 2 + 2 == 4
"#,
    );
    repo.write(
        "tests/test_returned_timer.py",
        r#"
from conftest import elapsed

def test_returned_timer() -> None:
    assert elapsed() >= 0.0
"#,
    );
    repo.write(
        "tests/test_assert_timer.py",
        r#"
from conftest import assert_fast

def test_assert_timer() -> None:
    assert_fast()
"#,
    );
    repo.write(
        "tests/test_direct_timer.py",
        r#"
import time

def test_direct_timer() -> None:
    assert time.perf_counter() >= 0.0
"#,
    );
    repo.write(
        "tests/test_rng_call.py",
        r#"
from conftest import unused_rng

def test_rng_call() -> None:
    assert 0.0 <= unused_rng() <= 1.0
"#,
    );

    let r1 = repo.run_at(
        &repo.path,
        &["--cold", "--replay-cache", "-n", "1", "--llm", "tests"],
        &[],
    );
    assert!(
        r1.status.success(),
        "run1 failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&r1.stdout),
        String::from_utf8_lossy(&r1.stderr)
    );

    let r2 = repo.run_at(
        &repo.path,
        &["--cold", "--replay-cache", "-n", "1", "--llm", "tests"],
        &[],
    );
    let out2 = String::from_utf8_lossy(&r2.stdout);
    assert!(
        r2.status.success(),
        "run2 failed:\nstdout={out2}\nstderr={}",
        String::from_utf8_lossy(&r2.stderr)
    );
    let summary_line = out2
        .lines()
        .rev()
        .find(|l| l.contains("\"t\":\"summary\""))
        .expect("missing llm summary line");
    let sum: serde_json::Value = serde_json::from_str(summary_line).unwrap();
    assert_eq!(sum["passed"], 5, "summary={sum}");
    assert_eq!(sum["failed"], 0, "summary={sum}");
    assert_eq!(sum["replay_hits"], 1, "summary={sum}");
    assert_eq!(sum["replay_misses"], 4, "summary={sum}");
}

#[test]
fn replay_tracks_compiled_templates_and_tests_data_code_objects() {
    let repo = TempRepo::new("tpl_data_code");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    );
    repo.write("tests/data/tpl.jinja2", "VALUE = 'alpha'\n");
    repo.write("tests/data/mod_fixture.py", "NUM = 7\n");
    let count_log = std::env::temp_dir().join(format!(
        "ryjin_v055_tpl_code_count_{}.log",
        std::process::id()
    ));
    let _ = fs::remove_file(&count_log);
    repo.write(
        "tests/test_tpl_and_data.py",
        &format!(
            r#"
import importlib.util
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
LOG = Path({count_log:?})

def test_executes_template_and_data_module() -> None:
    with LOG.open("a", encoding="utf-8") as fh:
        fh.write("run\n")
    tpl = ROOT / "tests" / "data" / "tpl.jinja2"
    ns: dict[str, object] = {{}}
    exec(compile(tpl.read_text(encoding="utf-8"), str(tpl), "exec"), ns)
    assert ns["VALUE"] in ("alpha", "beta")

    mod_path = ROOT / "tests" / "data" / "mod_fixture.py"
    spec = importlib.util.spec_from_file_location("data_mod_fixture", mod_path)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    assert mod.NUM == 7
"#
        ),
    );

    let r1 = repo.run_at(
        &repo.path,
        &["--cold", "--replay-cache", "-n", "1", "--llm", "tests"],
        &[],
    );
    assert!(
        r1.status.success(),
        "run1 failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&r1.stdout),
        String::from_utf8_lossy(&r1.stderr)
    );
    assert_eq!(fs::read_to_string(&count_log).unwrap().lines().count(), 1);

    let r2 = repo.run_at(
        &repo.path,
        &["--cold", "--replay-cache", "-n", "1", "--llm", "tests"],
        &[],
    );
    let out2 = String::from_utf8_lossy(&r2.stdout);
    assert!(
        r2.status.success(),
        "run2 failed:\nstdout={out2}\nstderr={}",
        String::from_utf8_lossy(&r2.stderr)
    );
    let sum2: serde_json::Value = serde_json::from_str(
        out2.lines()
            .rev()
            .find(|l| l.contains("\"t\":\"summary\""))
            .expect("missing llm summary line"),
    )
    .unwrap();
    assert_eq!(sum2["replay_hits"], 1, "summary={sum2}");
    assert_eq!(sum2["replay_misses"], 0, "summary={sum2}");
    assert_eq!(fs::read_to_string(&count_log).unwrap().lines().count(), 1);

    repo.write("tests/data/tpl.jinja2", "VALUE = 'beta'\n");
    let r3 = repo.run_at(
        &repo.path,
        &["--cold", "--replay-cache", "-n", "1", "--llm", "tests"],
        &[],
    );
    let out3 = String::from_utf8_lossy(&r3.stdout);
    assert!(
        r3.status.success(),
        "run3 failed:\nstdout={out3}\nstderr={}",
        String::from_utf8_lossy(&r3.stderr)
    );
    let sum3: serde_json::Value = serde_json::from_str(
        out3.lines()
            .rev()
            .find(|l| l.contains("\"t\":\"summary\""))
            .expect("missing llm summary line"),
    )
    .unwrap();
    assert_eq!(sum3["replay_hits"], 0, "summary={sum3}");
    assert_eq!(sum3["replay_misses"], 1, "summary={sum3}");
    assert_eq!(fs::read_to_string(&count_log).unwrap().lines().count(), 2);
    let _ = fs::remove_file(&count_log);
}

#[test]
fn replay_preserves_collection_import_coverage_exact_parity() {
    let repo = TempRepo::new("col_imp_cov");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"pkg\"\nversion = \"0.1.0\"\n",
    );
    repo.write("src/pkg/__init__.py", "");
    repo.write(
        "src/pkg/imported_only.py",
        r#"
FLAG = True
if FLAG:
    VALUE = 10
else:
    VALUE = 20

def helper() -> int:
    return VALUE
"#,
    );
    repo.write(
        "tests/conftest.py",
        "from pkg import imported_only  # noqa: F401\n",
    );
    repo.write(
        "tests/test_imp.py",
        r#"
def test_basic() -> None:
    assert 2 + 2 == 4
"#,
    );

    let r1 = repo.run_at(
        &repo.path,
        &[
            "--cold",
            "--replay-cache",
            "--cov=pkg",
            "--cov-branch",
            "--cov-report=",
            "-n",
            "1",
            "--llm",
            "tests",
        ],
        &[],
    );
    let out1 = String::from_utf8_lossy(&r1.stdout);
    assert!(
        r1.status.success(),
        "run1 failed:\nstdout={out1}\nstderr={}",
        String::from_utf8_lossy(&r1.stderr)
    );
    let sum1: serde_json::Value = serde_json::from_str(
        out1.lines()
            .rev()
            .find(|l| l.contains("\"t\":\"summary\""))
            .expect("missing llm summary1"),
    )
    .unwrap();
    assert_eq!(sum1["replay_hits"], 0, "sum1={sum1}");
    assert!(sum1["cov_lines_hit"].as_u64().unwrap() > 0, "sum1={sum1}");

    let r2 = repo.run_at(
        &repo.path,
        &[
            "--cold",
            "--replay-cache",
            "--cov=pkg",
            "--cov-branch",
            "--cov-report=",
            "-n",
            "1",
            "--llm",
            "tests",
        ],
        &[],
    );
    let out2 = String::from_utf8_lossy(&r2.stdout);
    assert!(
        r2.status.success(),
        "run2 failed:\nstdout={out2}\nstderr={}",
        String::from_utf8_lossy(&r2.stderr)
    );
    let sum2: serde_json::Value = serde_json::from_str(
        out2.lines()
            .rev()
            .find(|l| l.contains("\"t\":\"summary\""))
            .expect("missing llm summary2"),
    )
    .unwrap();
    assert_eq!(sum2["replay_hits"], 1, "sum2={sum2}");
    assert_eq!(sum2["replay_misses"], 0, "sum2={sum2}");
    assert_eq!(
        sum2["cov_lines_hit"], sum1["cov_lines_hit"],
        "sum1={sum1} sum2={sum2}"
    );
    assert_eq!(sum2["cov_pct"], sum1["cov_pct"], "sum1={sum1} sum2={sum2}");
}
