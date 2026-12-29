//! Integration tests for installed-wheel precedence, external `--cov` targets,
//! `.pth` subprocess coverage, `--dist=worksteal` unlocking, xdist/snapshot
//! config options, worker crash recovery, and native `[run] branch = true`.

use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);
static COV_PTH_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct TempRepo {
    path: PathBuf,
    python: String,
}

impl TempRepo {
    fn new(prefix: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "ryjin_v050_dcg_ci_{prefix}_{}_{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        let python = std::env::var("RYJIN_TEST_PYTHON")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                let dcg_py = Path::new("/tmp/dcg-ryjin-test/.venv/bin/python");
                if dcg_py.exists() {
                    dcg_py.to_string_lossy().to_string()
                } else {
                    let bench_py = Path::new("/Users/koudai/dcg-remote/bench/.venv/bin/python");
                    if bench_py.exists() {
                        bench_py.to_string_lossy().to_string()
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

    fn run_with_env(&self, args: &[&str], envs: &[(&str, &str)]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ryjin"));
        cmd.current_dir(&self.path).args(args);
        for (k, v) in envs {
            cmd.env(k, v);
        }
        cmd.output().unwrap()
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_with_env(args, &[])
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn parse_summary(stdout: &[u8]) -> Value {
    let text = String::from_utf8_lossy(stdout);
    for line in text.lines().rev() {
        let t = line.trim();
        if t.starts_with('{') && t.ends_with('}') {
            return serde_json::from_str(t).expect("valid summary json");
        }
    }
    panic!("missing json summary in stdout:\n{text}");
}

#[test]
fn installed_wheel_precedence_and_external_cov_source() {
    let _guard = COV_PTH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let repo = TempRepo::new("wheel_cov");
    let ext_root = repo.path.join("ext_site_packages");
    let ext_pkg = ext_root.join("demowheel");
    fs::create_dir_all(&ext_pkg).unwrap();
    fs::write(
        ext_pkg.join("__init__.py"),
        "WHERE = 'wheel'\n\ndef calc(flag: bool) -> int:\n    if flag:\n        return 10\n    return 20\n",
    )
    .unwrap();
    repo.write(
        "src/demowheel/__init__.py",
        "WHERE = 'src'\n\ndef calc(flag: bool) -> int:\n    if flag:\n        return 1\n    return 2\n",
    );
    repo.write(
        "tests/test_origin.py",
        "import demowheel\n\ndef test_uses_wheel() -> None:\n    assert demowheel.WHERE == 'wheel'\n    assert demowheel.calc(True) == 10\n    assert demowheel.calc(False) == 20\n",
    );

    let ext_sp_str = ext_root.to_string_lossy().to_string();
    let ext_pkg_str = ext_pkg.to_string_lossy().to_string();
    let out = repo.run_with_env(
        &[
            "--cold",
            "-n",
            "1",
            "--cov",
            &ext_pkg_str,
            "--cov-branch",
            "--cov-report=term-missing",
            "--cov-report=json",
            "--python",
            &repo.python,
            "tests/test_origin.py",
        ],
        &[("PYTHONPATH", &ext_sp_str)],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout={stdout} stderr={stderr}"
    );
    assert!(
        !stderr.contains("no-data-collected"),
        "unexpected no-data-collected warning: stdout={stdout} stderr={stderr}"
    );
    let cov_json: Value = serde_json::from_str(
        &fs::read_to_string(repo.path.join("coverage.json")).expect("coverage.json written"),
    )
    .unwrap();
    let pct = cov_json["totals"]["percent_covered"]
        .as_f64()
        .unwrap_or(0.0);
    assert!(
        pct >= 99.0,
        "expected full coverage of external wheel package, got {pct}%: {cov_json}"
    );

    // Explicit `--no-src-path` also preserves external package resolution.
    let no_src = repo.run_with_env(
        &[
            "--cold",
            "-n",
            "1",
            "--no-src-path",
            "--python",
            &repo.python,
            "tests/test_origin.py",
        ],
        &[("PYTHONPATH", &ext_sp_str)],
    );
    assert_eq!(
        no_src.status.code(),
        Some(0),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&no_src.stdout),
        String::from_utf8_lossy(&no_src.stderr)
    );

    // Unmatched `--cov` target emits `no-data-collected`.
    let empty_cov = repo.run_with_env(
        &[
            "--cold",
            "-n",
            "1",
            "--cov=nonexistent_pkg_xyz",
            "--python",
            &repo.python,
            "tests/test_origin.py",
        ],
        &[("PYTHONPATH", &ext_sp_str)],
    );
    let empty_stderr = String::from_utf8_lossy(&empty_cov.stderr);
    assert!(
        empty_stderr.contains("CoverageWarning: No data was collected. (no-data-collected)"),
        "expected no-data-collected warning, stderr={empty_stderr}"
    );

    // Data-only PEP 420 namespace dir (no `__init__.py`) must NOT suppress `<root>/src`.
    let ns_root = repo.path.join("ns_site_packages");
    fs::create_dir_all(ns_root.join("demowheel").join("resources")).unwrap();
    repo.write(
        "tests/test_ns_uses_src.py",
        "import demowheel\n\ndef test_uses_src() -> None:\n    assert demowheel.WHERE == 'src'\n",
    );
    let ns_sp_str = ns_root.to_string_lossy().to_string();
    let ns_out = repo.run_with_env(
        &[
            "--cold",
            "-n",
            "1",
            "--python",
            &repo.python,
            "tests/test_ns_uses_src.py",
        ],
        &[("PYTHONPATH", &ns_sp_str)],
    );
    assert_eq!(
        ns_out.status.code(),
        Some(0),
        "data-only namespace dir suppressed src/: stdout={} stderr={}",
        String::from_utf8_lossy(&ns_out.stdout),
        String::from_utf8_lossy(&ns_out.stderr)
    );
}

#[cfg(unix)]
#[test]
fn subprocess_pth_coverage_survives_clean_env_isolated_pools_and_os_exit() {
    let _guard = COV_PTH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let repo = TempRepo::new("subproc_pth");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"pthdemo\"\nversion = \"0.1.0\"\n",
    );
    repo.write(
        "src/pthdemo/__init__.py",
        "def fn_clean() -> int:\n    return 1\n\ndef fn_iso() -> int:\n    return 2\n\ndef fn_grand() -> int:\n    return 3\n\ndef fn_pool() -> int:\n    return 4\n\ndef fn_exit() -> int:\n    return 5\n\ndef fn_term() -> int:\n    return 6\n",
    );
    repo.write(
        "tests/test_subproc_pth.py",
        r#"
import multiprocessing
import os
import signal
import subprocess
import sys
from pathlib import Path

SRC = str(Path("src").resolve())

def _pool_work(_: int) -> int:
    import pthdemo
    return pthdemo.fn_pool()

def test_all_subproc_modes() -> None:
    # clean env={}
    p1 = subprocess.run(
        [sys.executable, "-c", f"import sys; sys.path.insert(0, {SRC!r}); import pthdemo; assert pthdemo.fn_clean() == 1"],
        env={},
        check=True,
    )
    assert p1.returncode == 0
    # isolated -I
    p2 = subprocess.run(
        [sys.executable, "-I", "-c", f"import sys; sys.path.insert(0, {SRC!r}); import pthdemo; assert pthdemo.fn_iso() == 2"],
        env={"PATH": os.environ.get("PATH", "")},
        check=True,
    )
    assert p2.returncode == 0
    # custom PYTHONPATH + grandchild
    inner = f"import sys; sys.path.insert(0, {SRC!r}); import pthdemo; assert pthdemo.fn_grand() == 3"
    outer = f"import subprocess, sys; subprocess.run([sys.executable, '-c', {inner!r}], env={{}}, check=True)"
    subprocess.run([sys.executable, "-c", outer], env={"PYTHONPATH": SRC}, check=True)
    # multiprocessing spawn pool
    with multiprocessing.get_context("spawn").Pool(1) as pool:
        assert pool.map(_pool_work, [1]) == [4]
    # os._exit(0)
    subprocess.run(
        [sys.executable, "-c", f"import os, sys; sys.path.insert(0, {SRC!r}); import pthdemo; assert pthdemo.fn_exit() == 5; os._exit(0)"],
        env={},
        check=True,
    )
    # SIGTERM
    p_term = subprocess.run(
        [sys.executable, "-c", f"import os, signal, sys; sys.path.insert(0, {SRC!r}); import pthdemo; assert pthdemo.fn_term() == 6; os.kill(os.getpid(), signal.SIGTERM)"],
        env={},
        check=False,
    )
    assert p_term.returncode == -signal.SIGTERM
"#,
    );

    let out = repo.run(&[
        "--cold",
        "--no-subproc-zygote",
        "--cov=pthdemo",
        "--cov-report=json",
        "--python",
        &repo.python,
        "tests/test_subproc_pth.py",
    ]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout={stdout} stderr={stderr}"
    );
    let cov_json: Value =
        serde_json::from_str(&fs::read_to_string(repo.path.join("coverage.json")).unwrap())
            .unwrap();
    let pct = cov_json["totals"]["percent_covered"]
        .as_f64()
        .unwrap_or(0.0);
    assert!(
        pct >= 99.0,
        "expected all subprocess modes covered via .pth hook, got {pct}%: {cov_json}"
    );
    // Verify no `zzz_ryjin_cov_*.pth` file was left behind in target site-packages.
    let sp_check = Command::new(&repo.python)
        .args([
            "-c",
            "import glob, os, sysconfig; dirs={sysconfig.get_paths().get('purelib',''), sysconfig.get_paths().get('platlib','')}; hits=[p for d in dirs if d for p in glob.glob(os.path.join(d, 'zzz_ryjin_cov_*.pth'))]; assert not hits, f'leftover pth files: {hits}'",
        ])
        .output()
        .unwrap();
    assert!(
        sp_check.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&sp_check.stderr)
    );
}

#[test]
fn worksteal_unlocks_sys_modules_file_and_plan_lists_locked_paths() {
    let repo = TempRepo::new("worksteal_unlock");
    let mut body = String::from(
        "import sys\nimport time\nfrom pathlib import Path\nfrom types import ModuleType\n\nWORKER_LOG = Path('workers.txt')\n\ndef _rec(wid: str) -> None:\n    time.sleep(0.08)\n    with WORKER_LOG.open('a') as fh:\n        fh.write(f'{wid}\\n')\n\ndef test_mutates_sys_modules(worker_id: str) -> None:\n    sys.modules['unbalanced_ws_mod'] = ModuleType('unbalanced_ws_mod')\n    _rec(worker_id)\n",
    );
    for i in 0..8 {
        body.push_str(&format!(
            "\ndef test_item_{i}(worker_id: str) -> None:\n    _rec(worker_id)\n"
        ));
    }
    repo.write("tests/test_ws.py", &body);

    let plan = repo.run(&["plan", "--json", "-n", "2", "tests"]);
    assert_eq!(plan.status.code(), Some(0));
    let plan_val: Value = serde_json::from_slice(&plan.stdout).unwrap();
    let locked_paths = plan_val["stateful_order_locked_paths"]
        .as_array()
        .expect("stateful_order_locked_paths array in plan json");
    assert!(
        locked_paths
            .iter()
            .any(|v| v.as_str().is_some_and(|s| s.ends_with("test_ws.py"))),
        "expected test_ws.py in stateful_order_locked_paths: {plan_val}"
    );

    // Bare `ryjin` (no explicit `-n` or `--dist`) stays order-locked on 1 worker and prints a reason note.
    let _ = fs::remove_file(repo.path.join("workers.txt"));
    let locked_run = repo.run(&["--cold", "--python", &repo.python, "tests"]);
    assert_eq!(locked_run.status.code(), Some(0));
    let locked_stderr = String::from_utf8_lossy(&locked_run.stderr);
    assert!(
        locked_stderr.contains("running with workers=1 (order-locked file(s)"),
        "expected worker cap reason note on stderr, got: {locked_stderr}"
    );
    let locked_workers: std::collections::BTreeSet<String> =
        fs::read_to_string(repo.path.join("workers.txt"))
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
    assert_eq!(
        locked_workers.len(),
        1,
        "bare ryjin should keep locked file on 1 worker: {locked_workers:?}"
    );

    // Explicit `-n 2` (without `--dist`) matches pytest-xdist default `load` and splits across 2 workers.
    let _ = fs::remove_file(repo.path.join("workers.txt"));
    let n2_run = repo.run(&["--cold", "-n", "2", "--python", &repo.python, "tests"]);
    assert_eq!(n2_run.status.code(), Some(0));
    let n2_workers: std::collections::BTreeSet<String> =
        fs::read_to_string(repo.path.join("workers.txt"))
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
    assert_eq!(
        n2_workers.len(),
        2,
        "explicit -n 2 should split locked file across 2 workers: {n2_workers:?}"
    );

    // Explicit `--dist=loadfile` stays on 1 worker and prints the `--dist=loadfile` reason note.
    let _ = fs::remove_file(repo.path.join("workers.txt"));
    let lf_run = repo.run(&[
        "--cold",
        "-n",
        "2",
        "--dist=loadfile",
        "--python",
        &repo.python,
        "tests",
    ]);
    assert_eq!(lf_run.status.code(), Some(0));
    let lf_stderr = String::from_utf8_lossy(&lf_run.stderr);
    assert!(
        lf_stderr.contains("running with workers=1 (--dist=loadfile"),
        "expected --dist=loadfile reason note on stderr, got: {lf_stderr}"
    );
    let lf_workers: std::collections::BTreeSet<String> =
        fs::read_to_string(repo.path.join("workers.txt"))
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
    assert_eq!(
        lf_workers.len(),
        1,
        "--dist=loadfile should keep single file on 1 worker: {lf_workers:?}"
    );

    // Explicit `--dist=worksteal` unlocks the file across 2 workers.
    let _ = fs::remove_file(repo.path.join("workers.txt"));
    let ws_run = repo.run(&[
        "--cold",
        "-n",
        "2",
        "--dist=worksteal",
        "--python",
        &repo.python,
        "tests",
    ]);
    assert_eq!(ws_run.status.code(), Some(0));
    let ws_workers: std::collections::BTreeSet<String> =
        fs::read_to_string(repo.path.join("workers.txt"))
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
    assert_eq!(
        ws_workers.len(),
        2,
        "expected --dist=worksteal to split locked file across 2 workers: {ws_workers:?}"
    );
}

#[test]
fn conftest_sees_numprocesses_inline_snapshot_and_testrunuid() {
    let repo = TempRepo::new("opts_parity");
    repo.write(
        "conftest.py",
        r#"
def pytest_configure(config):
    assert config.option.numprocesses == 2, f"got {config.option.numprocesses!r}"
    assert config.getoption("inline_snapshot") == "disable", f"got {config.getoption('inline_snapshot')!r}"
"#,
    );
    repo.write(
        "tests/test_a.py",
        r#"
import os
from pathlib import Path

def test_a():
    uid = os.environ.get("PYTEST_XDIST_TESTRUNUID", "")
    assert uid
    with Path("uids.txt").open("a") as fh:
        fh.write(f"{uid}\n")
"#,
    );
    repo.write(
        "tests/test_b.py",
        r#"
import os
from pathlib import Path

def test_b():
    uid = os.environ.get("PYTEST_XDIST_TESTRUNUID", "")
    assert uid
    with Path("uids.txt").open("a") as fh:
        fh.write(f"{uid}\n")
"#,
    );

    let out = repo.run(&[
        "--cold",
        "-n",
        "2",
        "--backend",
        "fork",
        "--inline-snapshot=disable",
        "--python",
        &repo.python,
        "tests",
    ]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let uids: std::collections::BTreeSet<String> = fs::read_to_string(repo.path.join("uids.txt"))
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        uids.len(),
        1,
        "expected identical PYTEST_XDIST_TESTRUNUID across workers: {uids:?}"
    );
}

#[cfg(unix)]
#[test]
fn worker_os_exit_crash_attributes_nodeid_runs_remaining_and_writes_junit() {
    let repo = TempRepo::new("worker_crash");
    repo.write(
        "tests/test_a.py",
        "import os\n\ndef test_dies():\n    os._exit(3)\n",
    );
    repo.write("tests/test_b.py", "def test_ok():\n    assert True\n");

    for backend in ["fork", "spawn"] {
        let _ = fs::remove_file(repo.path.join("out.xml"));
        let out = repo.run(&[
            "--cold",
            "-n",
            "2",
            "--backend",
            backend,
            "--junitxml=out.xml",
            "--python",
            &repo.python,
            "tests",
        ]);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(1),
            "backend={backend} expected exit code 1 on crashed test: stdout={stdout} stderr={stderr}"
        );
        assert!(
            stdout.contains("test_dies") || stderr.contains("test_dies"),
            "backend={backend} expected crashed test nodeid in output: stdout={stdout} stderr={stderr}"
        );
        let xml = fs::read_to_string(repo.path.join("out.xml")).expect("junit xml written");
        assert!(
            xml.contains("test_dies"),
            "backend={backend} junit missing test_dies: {xml}"
        );
        assert!(
            xml.contains("test_ok"),
            "backend={backend} junit missing test_ok: {xml}"
        );
    }
}

#[cfg(unix)]
#[test]
fn repeated_fork_worker_crashes_preserve_unclaimed_units() {
    let repo = TempRepo::new("repeated_fork_crash");
    for i in 0..4 {
        repo.write(
            &format!("tests/test_0{i}_crash.py"),
            &format!("import os\n\ndef test_crash_{i}():\n    os._exit(3)\n"),
        );
    }
    for i in 4..10 {
        repo.write(
            &format!("tests/test_0{i}_ok.py"),
            &format!("def test_ok_{i}():\n    assert True\n"),
        );
    }

    let out = repo.run(&[
        "--cold",
        "-n",
        "2",
        "--backend",
        "fork",
        "--llm",
        "--junitxml=out.xml",
        "--python",
        &repo.python,
        "tests",
    ]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(1),
        "expected exit code 1 with 4 crashed tests: stdout={stdout} stderr={stderr}"
    );
    let sum = parse_summary(stdout.as_bytes());
    assert_eq!(sum["failed"].as_u64(), Some(4), "summary={sum}");
    assert_eq!(sum["passed"].as_u64(), Some(6), "summary={sum}");
    let xml = fs::read_to_string(repo.path.join("out.xml")).expect("junit xml written");
    for i in 0..4 {
        assert!(
            xml.contains(&format!("test_crash_{i}")),
            "junit missing test_crash_{i}: {xml}"
        );
    }
    for i in 4..10 {
        assert!(
            xml.contains(&format!("test_ok_{i}")),
            "junit missing test_ok_{i}: {xml}"
        );
    }
}

#[test]
fn native_branch_config_tmpdir_cleanup_and_trailing_summary_hygiene() {
    let _guard = COV_PTH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let repo = TempRepo::new("branch_tmpdir_hint");
    let custom_tmp = repo.path.join("short_tmp");
    fs::create_dir_all(&custom_tmp).unwrap();
    repo.write(
        "pyproject.toml",
        "[tool.coverage.run]\nbranch = true\nsource = [\"pkg\"]\n",
    );
    repo.write("pkg/__init__.py", "");
    repo.write(
        "pkg/mod.py",
        "def f(x):\n    if x:\n        return 1\n    return 2\n",
    );
    repo.write(
        "tests/test_fail.py",
        "from pkg.mod import f\n\ndef test_f():\n    assert f(True) == 999\n",
    );

    let out = repo.run_with_env(
        &[
            "--cold",
            "-n",
            "2",
            "--cov",
            "--llm",
            "--python",
            &repo.python,
            "tests",
        ],
        &[("TMPDIR", custom_tmp.to_str().unwrap())],
    );
    assert_eq!(out.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("completed via pytest passthrough"),
        "expected native branch coverage without passthrough: stderr={stderr}"
    );
    let _sum = parse_summary(stdout.as_bytes());
    let last_stderr_line = stderr.lines().rfind(|l| !l.trim().is_empty()).unwrap_or("");
    assert!(
        !last_stderr_line.contains("ryjin: hint:"),
        "hint must appear before the final summary line, stderr={stderr}"
    );
    let leftovers: Vec<_> = fs::read_dir(&custom_tmp)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("ryj_"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "expected zero leftover ryj_* dirs in TMPDIR: {leftovers:?}"
    );
}
