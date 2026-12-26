//! End-to-end integration tests for `ryjin v0.3.0` features:
//! parallel `-x`/`--maxfail` abort, `--lf`/`--ff`/`--lfnf`/`--cache-clear` with bidirectional
//! `.pytest_cache` interoperability, extended direct call fast path for pure `scope="function"`
//! fixtures and `tmp_path`, sound fallback to standard `pytest_runtest_protocol`, and cold
//! `.pyc` page-cache prefetch execution.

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
        let path =
            std::env::temp_dir().join(format!("ryjin_v030_{prefix}_{}_{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        let python = std::env::var("RYJIN_TEST_PYTHON")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                let dcg_py = Path::new("/Users/koudai/dcg-remote/bench/.venv/bin/python");
                if dcg_py.exists() && Command::new(dcg_py).arg("--version").output().is_ok() {
                    dcg_py.to_string_lossy().to_string()
                } else if cfg!(windows) {
                    "python".to_string()
                } else {
                    "python3".to_string()
                }
            });
        Self {
            path,
            python,
            stop_daemon: false,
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

    fn run_pytest(&self, args: &[&str]) -> std::process::Output {
        Command::new(&self.python)
            .args(["-m", "pytest"])
            .args(args)
            .current_dir(&self.path)
            .stdin(Stdio::null())
            .output()
            .expect("failed to run pytest")
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        if self.stop_daemon {
            let _ = Command::new(Self::bin())
                .arg("--root")
                .arg(&self.path)
                .args(["daemon", "stop", "--python", &self.python])
                .output();
        }
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn parse_jsonl(stdout: &[u8]) -> Vec<Value> {
    String::from_utf8_lossy(stdout)
        .lines()
        .filter_map(|ln| serde_json::from_str::<Value>(ln).ok())
        .collect()
}

fn summary_of(stdout: &[u8]) -> Value {
    parse_jsonl(stdout)
        .into_iter()
        .rev()
        .find(|v| v["t"] == "summary")
        .unwrap_or_else(|| {
            panic!(
                "missing summary JSONL in: {}",
                String::from_utf8_lossy(stdout)
            )
        })
}

fn active_backends() -> Vec<&'static str> {
    if cfg!(unix) {
        vec!["subinterp", "fork", "spawn"]
    } else {
        vec!["subinterp", "spawn"]
    }
}

#[test]
fn exitfirst_and_maxfail_stop_early_with_clean_teardown_and_reports() {
    for backend in active_backends() {
        let repo = TempRepo::new(&format!("maxfail_{backend}"));
        repo.write(
            "pyproject.toml",
            "[project]\nname = \"mf\"\nversion = \"0.0.0\"\n",
        );
        repo.write("app.py", "def add(a, b):\n    return a + b\n");
        repo.write(
            "tests/test_fail_fast.py",
            r#"from pathlib import Path
import pytest
from app import add

LOG = Path(__file__).resolve().parent.parent / "teardown.log"


@pytest.fixture(scope="module")
def mod_res():
    yield "active"
    with LOG.open("a", encoding="utf-8") as f:
        f.write("mod_teardown\n")


def test_01_fail(mod_res):
    assert add(1, 1) == 3


def test_02_fail(mod_res):
    assert add(2, 2) == 5


def test_03_fail(mod_res):
    assert add(3, 3) == 7


def test_04_pass(mod_res):
    assert add(4, 4) == 8


def test_05_pass(mod_res):
    assert add(5, 5) == 10
"#,
        );

        let junit = repo.path.join("junit.xml");
        let ctrf = repo.path.join("ctrf.json");
        let junit_s = junit.to_string_lossy().to_string();
        let ctrf_s = ctrf.to_string_lossy().to_string();
        let out_x = repo.run(&[
            "-x",
            "--backend",
            backend,
            "--cold",
            "-n",
            "1",
            "--cov",
            "--junitxml",
            &junit_s,
            "--ctrf",
            &ctrf_s,
            "--llm",
            "--python",
            &repo.python,
        ]);
        assert!(
            !out_x.status.success(),
            "expected failure under -x ({backend}): {}",
            String::from_utf8_lossy(&out_x.stderr)
        );
        let sum_x = summary_of(&out_x.stdout);
        assert_eq!(
            sum_x["failed"].as_u64(),
            Some(1),
            "backend={backend} sum={sum_x}"
        );
        assert_eq!(
            sum_x["passed"].as_u64(),
            Some(0),
            "backend={backend} sum={sum_x}"
        );
        assert_eq!(
            sum_x["maxfail_reached"].as_bool(),
            Some(true),
            "backend={backend} sum={sum_x}"
        );
        assert!(
            sum_x["cov_lines_hit"].as_u64().unwrap_or(0) > 0,
            "coverage missing under -x ({backend}): {sum_x}"
        );
        let td = fs::read_to_string(repo.path.join("teardown.log"))
            .expect("module fixture teardown must run on -x abort");
        assert!(td.contains("mod_teardown"), "backend={backend} td={td:?}");
        assert!(
            fs::read_to_string(&junit).unwrap().contains("<testsuite"),
            "missing JUnit XML under -x ({backend})"
        );
        let ctrf_val: Value = serde_json::from_str(&fs::read_to_string(&ctrf).unwrap()).unwrap();
        assert_eq!(
            ctrf_val["results"]["summary"]["failed"].as_u64(),
            Some(1),
            "backend={backend} ctrf={ctrf_val}"
        );

        let _ = fs::remove_file(repo.path.join("teardown.log"));
        let out_m2 = repo.run(&[
            "--maxfail=2",
            "--backend",
            backend,
            "--cold",
            "-n",
            "1",
            "--llm",
            "--python",
            &repo.python,
        ]);
        assert!(!out_m2.status.success());
        let sum_m2 = summary_of(&out_m2.stdout);
        assert_eq!(
            sum_m2["failed"].as_u64(),
            Some(2),
            "backend={backend} sum={sum_m2}"
        );
        assert_eq!(
            sum_m2["passed"].as_u64(),
            Some(0),
            "backend={backend} sum={sum_m2}"
        );
        assert_eq!(
            sum_m2["maxfail_reached"].as_bool(),
            Some(true),
            "backend={backend} sum={sum_m2}"
        );
        assert!(
            fs::read_to_string(repo.path.join("teardown.log"))
                .unwrap()
                .contains("mod_teardown"),
            "module fixture teardown must run on --maxfail=2 ({backend})"
        );
    }
}

#[test]
fn exitfirst_does_not_abort_when_flaky_retry_passes() {
    let repo = TempRepo::new("maxfail_reruns");
    repo.write(
        "tests/test_flaky.py",
        r#"from pathlib import Path

STATE = Path(__file__).with_name("count.txt")


def test_01_flaky():
    n = int(STATE.read_text()) if STATE.exists() else 0
    STATE.write_text(str(n + 1))
    assert n >= 1


def test_02_ok():
    assert True
"#,
    );
    let out = repo.run(&[
        "-x",
        "--reruns",
        "1",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--python",
        &repo.python,
    ]);
    assert!(
        out.status.success(),
        "retry pass must not trigger -x abort: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let sum = summary_of(&out.stdout);
    assert_eq!(sum["passed"].as_u64(), Some(2));
    assert_eq!(sum["failed"].as_u64(), Some(0));
    assert_eq!(sum["reruns"].as_u64(), Some(1));
    assert!(sum["maxfail_reached"].is_null());
}

#[test]
fn last_failed_failed_first_lfnf_cache_clear_and_pytest_interop() {
    let repo = TempRepo::new("lf_ff_interop");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"lfproj\"\nversion = \"0.0.0\"\n",
    );
    repo.write(
        "tests/test_one.py",
        "def test_ok_one():\n    assert True\n\ndef test_bad_one():\n    assert False\n",
    );
    repo.write(
        "tests/test_two.py",
        "def test_bad_two():\n    assert False\n",
    );

    // 1. Upstream pytest records both failures in `.pytest_cache/v/cache/lastfailed`.
    let py1 = repo.run_pytest(&["-q"]);
    assert!(!py1.status.success());
    assert!(repo.path.join(".pytest_cache/v/cache/lastfailed").is_file());

    // 2. Replace unrelated test file with a top-level import trap to prove ryjin --lf skips it.
    std::thread::sleep(std::time::Duration::from_millis(20));
    repo.write(
        "tests/test_three.py",
        "raise RuntimeError('must not import unrelated file under --lf')\n",
    );
    let ry_lf = repo.run(&[
        "--lf",
        "tests/test_one.py",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--python",
        &repo.python,
    ]);
    assert!(!ry_lf.status.success());
    let sum_lf = summary_of(&ry_lf.stdout);
    assert_eq!(sum_lf["failed"].as_u64(), Some(1));
    assert_eq!(sum_lf["passed"].as_u64(), Some(0));

    // Partial fix of test_one.py preserves test_two.py::test_bad_two in both caches.
    std::thread::sleep(std::time::Duration::from_millis(20));
    repo.write(
        "tests/test_one.py",
        "def test_ok_one():\n    assert True\n\ndef test_bad_one():\n    assert True\n",
    );
    let ry_fix_one = repo.run(&[
        "--lf",
        "tests/test_one.py",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--python",
        &repo.python,
    ]);
    assert!(ry_fix_one.status.success());
    let lf_json: Value = serde_json::from_str(
        &fs::read_to_string(repo.path.join(".ryjin_cache/lastfailed.json")).unwrap(),
    )
    .unwrap();
    let py_lf_json: Value = serde_json::from_str(
        &fs::read_to_string(repo.path.join(".pytest_cache/v/cache/lastfailed")).unwrap(),
    )
    .unwrap();
    assert_eq!(lf_json, py_lf_json);
    assert!(lf_json["tests/test_two.py::test_bad_two"].as_bool() == Some(true));
    assert!(lf_json.get("tests/test_one.py::test_bad_one").is_none());

    // 3. Remove import trap; verify `ryjin --ff -x` runs test_two::test_bad_two first and aborts before test_one passes.
    repo.write(
        "tests/test_three.py",
        "def test_ok_three():\n    assert True\n",
    );
    let ry_ff = repo.run(&[
        "--ff",
        "-x",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--python",
        &repo.python,
    ]);
    assert!(!ry_ff.status.success());
    let evs_ff = parse_jsonl(&ry_ff.stdout);
    let fail_id = evs_ff
        .iter()
        .find(|v| v["t"] == "fail")
        .and_then(|v| v["id"].as_str())
        .unwrap_or("");
    assert_eq!(fail_id, "tests/test_two.py::test_bad_two");
    assert_eq!(summary_of(&ry_ff.stdout)["passed"].as_u64(), Some(0));

    // 4. Upstream `pytest --lf` picks up ryjin's updated `.pytest_cache/v/cache/lastfailed`.
    let py_lf = repo.run_pytest(&["--lf", "-q"]);
    assert!(!py_lf.status.success());
    let py_lf_out = String::from_utf8_lossy(&py_lf.stdout);
    assert!(py_lf_out.contains("test_bad_two"), "stdout={py_lf_out}");
    assert!(py_lf_out.contains("1 failed"), "stdout={py_lf_out}");

    // 5. Fix test_two.py and run upstream pytest full green suite -> clears lastfailed for `ryjin --lf --lfnf=none`.
    std::thread::sleep(std::time::Duration::from_millis(20));
    repo.write(
        "tests/test_two.py",
        "def test_bad_two():\n    assert True\n",
    );
    let py_ok = repo.run_pytest(&["-q"]);
    assert!(py_ok.status.success());
    let ry_none = repo.run(&[
        "--lf",
        "--lfnf=none",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--python",
        &repo.python,
    ]);
    assert!(ry_none.status.success());
    let sum_none = summary_of(&ry_none.stdout);
    assert_eq!(sum_none["passed"].as_u64(), Some(0));
    assert_eq!(sum_none["failed"].as_u64(), Some(0));

    // `--lfnf=all` runs the whole suite when cache is empty.
    let ry_all = repo.run(&[
        "--lf",
        "--lfnf=all",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--python",
        &repo.python,
    ]);
    assert!(ry_all.status.success());
    assert_eq!(summary_of(&ry_all.stdout)["passed"].as_u64(), Some(4));

    // 6. Verify `--cache-clear` removes both lastfailed caches before running.
    std::thread::sleep(std::time::Duration::from_millis(20));
    repo.write(
        "tests/test_two.py",
        "def test_bad_two():\n    assert False\n",
    );
    let _ = repo.run(&["--cold", "-n", "1", "--llm", "--python", &repo.python]);
    assert!(repo.path.join(".ryjin_cache/lastfailed.json").is_file());
    let ry_clr = repo.run(&[
        "--cache-clear",
        "--lf",
        "--lfnf=none",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--python",
        &repo.python,
    ]);
    assert!(ry_clr.status.success());
    assert_eq!(summary_of(&ry_clr.stdout)["passed"].as_u64(), Some(0));
    assert!(!repo.path.join(".ryjin_cache/lastfailed.json").exists());
    assert!(!repo.path.join(".pytest_cache/v/cache/lastfailed").exists());
}

#[test]
fn pure_function_fixtures_diamond_tmp_path_and_sound_fallbacks() {
    for backend in active_backends() {
        let repo = TempRepo::new(&format!("fixtures_{backend}"));
        repo.write(
            "pyproject.toml",
            "[project]\nname = \"fx\"\nversion = \"0.0.0\"\n",
        );
        repo.write(
            "tests/test_pure_fixtures.py",
            r#"import pytest
import uuid
from pathlib import Path

_BASE_CALLS = 0
_CREATED_DIR = Path(__file__).resolve().parent.parent / "tmp_paths_dir"


def _record_tmp(path):
    _CREATED_DIR.mkdir(exist_ok=True)
    (_CREATED_DIR / f"{uuid.uuid4().hex}.txt").write_text(str(path), encoding="utf-8")


@pytest.fixture
def base():
    global _BASE_CALLS
    _BASE_CALLS += 1
    return {"n": _BASE_CALLS}


@pytest.fixture
def left(base):
    return ("L", base)


@pytest.fixture
def right(base, tmp_path):
    return ("R", base, tmp_path)


def test_diamond_and_tmp(left, right, tmp_path):
    assert left[1] is right[1]
    assert right[2] == tmp_path
    p = tmp_path / "data.txt"
    p.write_text("ok", encoding="utf-8")
    assert p.read_text(encoding="utf-8") == "ok"
    _record_tmp(tmp_path)


def test_plain_tmp(tmp_path):
    assert tmp_path.is_dir()
    _record_tmp(tmp_path)
"#,
        );
        repo.write(
            "tests/test_fallbacks.py",
            r#"import pytest
import uuid
from pathlib import Path

LOG_DIR = Path(__file__).resolve().parent.parent / "events_dir"


def _log(msg):
    LOG_DIR.mkdir(exist_ok=True)
    (LOG_DIR / f"{uuid.uuid4().hex}.txt").write_text(msg, encoding="utf-8")


@pytest.fixture(autouse=True)
def auto_fx():
    _log("autouse_setup")
    yield
    _log("autouse_teardown")


@pytest.fixture
def yield_fx():
    _log("yield_setup")
    yield 7
    _log("yield_teardown")


@pytest.fixture
def fin_fx(request):
    request.addfinalizer(lambda: _log("req_fin"))
    return 9


@pytest.fixture(params=[1, 2])
def param_fx(request):
    return request.param


def test_yield(yield_fx):
    assert yield_fx == 7


def test_fin(fin_fx):
    assert fin_fx == 9


def test_param_fx(param_fx):
    assert param_fx in (1, 2)


class TestMethodHooks:
    def setup_method(self):
        self.v = 11
        _log("setup_method")

    def teardown_method(self):
        _log("teardown_method")

    def test_hooked(self):
        assert self.v == 11
"#,
        );

        let out = repo.run(&[
            "--backend",
            backend,
            "-o",
            "tmp_path_retention_policy=failed",
            "--cold",
            "-n",
            "2",
            "--llm",
            "--python",
            &repo.python,
        ]);
        assert!(
            out.status.success(),
            "backend={backend} failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        let sum = summary_of(&out.stdout);
        assert_eq!(
            sum["passed"].as_u64(),
            Some(7),
            "backend={backend} sum={sum}"
        );
        assert_eq!(
            sum["failed"].as_u64(),
            Some(0),
            "backend={backend} sum={sum}"
        );

        // Passed tmp_path directories must be cleaned up under tmp_path_retention_policy=failed.
        let mut tmp_paths = Vec::new();
        for entry in fs::read_dir(repo.path.join("tmp_paths_dir")).unwrap() {
            let entry = entry.unwrap();
            tmp_paths.push(fs::read_to_string(entry.path()).unwrap().trim().to_string());
        }
        assert_eq!(
            tmp_paths.len(),
            2,
            "expected 2 recorded tmp_paths ({backend}): {tmp_paths:?}"
        );
        for line in &tmp_paths {
            assert!(
                !Path::new(line).exists(),
                "expected passed tmp_path to be removed ({backend}): {line}"
            );
        }

        let mut events = Vec::new();
        for entry in fs::read_dir(repo.path.join("events_dir")).unwrap() {
            let entry = entry.unwrap();
            events.push(fs::read_to_string(entry.path()).unwrap().trim().to_string());
        }
        for expected in [
            "autouse_setup",
            "autouse_teardown",
            "yield_setup",
            "yield_teardown",
            "req_fin",
            "setup_method",
            "teardown_method",
        ] {
            assert!(
                events.iter().any(|e| e == expected),
                "missing fallback lifecycle event {expected} ({backend}): {events:?}"
            );
        }
    }

    // Custom pytest_fixture_setup hook in conftest.py must also fall back to standard protocol.
    let hook_repo = TempRepo::new("custom_fixture_hook");
    hook_repo.write(
        "conftest.py",
        r#"from pathlib import Path


def pytest_fixture_setup(fixturedef, request):
    if fixturedef.argname == "val":
        with (Path(__file__).parent / "hook.log").open("a", encoding="utf-8") as f:
            f.write("fixture_hook\n")
"#,
    );
    hook_repo.write(
        "tests/test_hook_fx.py",
        r#"import pytest


@pytest.fixture
def val():
    return 42


def test_val(val):
    assert val == 42
"#,
    );
    let out_h = hook_repo.run(&["--cold", "-n", "1", "--llm", "--python", &hook_repo.python]);
    assert!(out_h.status.success());
    assert!(
        fs::read_to_string(hook_repo.path.join("hook.log"))
            .unwrap()
            .contains("fixture_hook")
    );
}

#[test]
fn cold_run_succeeds_with_precompiled_pycache_prefetch() {
    let repo = TempRepo::new("cold_prefetch");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"pf\"\nversion = \"0.0.0\"\n",
    );
    repo.write("pkg/__init__.py", "");
    repo.write("pkg/math_ops.py", "def double(x):\n    return x * 2\n");
    repo.write(
        "tests/test_math.py",
        "from pkg.math_ops import double\n\ndef test_double():\n    assert double(21) == 42\n",
    );
    let comp = Command::new(&repo.python)
        .args(["-m", "compileall", "-q", "pkg", "tests"])
        .current_dir(&repo.path)
        .output()
        .expect("compileall failed");
    assert!(comp.status.success());

    let out = repo.run(&["--cold", "-n", "1", "--llm", "--python", &repo.python]);
    assert!(
        out.status.success(),
        "cold prefetch run failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert_eq!(summary_of(&out.stdout)["passed"].as_u64(), Some(1));
}

#[test]
fn xdist_group_marker_keeps_cross_file_items_on_same_worker() {
    for backend in active_backends() {
        let repo = TempRepo::new(&format!("xdist_group_{backend}"));
        repo.write(
            "tests/test_group_a.py",
            r#"from pathlib import Path
import time
import pytest

SHARED = Path(__file__).resolve().parent.parent / "shared_static"


@pytest.mark.xdist_group("shared_static_dir")
def test_group_a_exclusive_dir():
    SHARED.mkdir(exist_ok=False)
    try:
        time.sleep(0.05)
        assert SHARED.is_dir()
    finally:
        SHARED.rmdir()
"#,
        );
        repo.write(
            "tests/test_group_b.py",
            r#"from pathlib import Path
import time
import pytest

SHARED = Path(__file__).resolve().parent.parent / "shared_static"


@pytest.mark.xdist_group(name="shared_static_dir")
def test_group_b_exclusive_dir():
    SHARED.mkdir(exist_ok=False)
    try:
        time.sleep(0.05)
        assert SHARED.is_dir()
    finally:
        SHARED.rmdir()
"#,
        );
        let out = repo.run(&[
            "--backend",
            backend,
            "--cold",
            "-n",
            "2",
            "--llm",
            "--python",
            &repo.python,
        ]);
        assert!(
            out.status.success(),
            "xdist_group race detected ({backend}): stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        let sum = summary_of(&out.stdout);
        assert_eq!(
            sum["passed"].as_u64(),
            Some(2),
            "backend={backend} sum={sum}"
        );
        assert_eq!(
            sum["failed"].as_u64(),
            Some(0),
            "backend={backend} sum={sum}"
        );
    }
}

#[test]
fn expect_red_distinguishes_valid_red_unexpected_green_bad_red_and_feeds_lf() {
    for backend in active_backends() {
        let repo = TempRepo::new(&format!("expect_red_{backend}"));
        repo.write(
            "pyproject.toml",
            "[project]\nname = \"er\"\nversion = \"0.0.0\"\n",
        );
        repo.write("src/calc/__init__.py", "");
        repo.write(
            "src/calc/ops.py",
            "def apply_discount(price, pct):\n    return price\n",
        );
        repo.write(
            "tests/test_valid_red.py",
            r#"import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent / "src"))
from calc.ops import apply_discount


def test_discount_applies_percentage():
    price = 100
    pct = 20
    got = apply_discount(price, pct)
    assert got == 80
"#,
        );

        let red = repo.run(&[
            "tests/test_valid_red.py",
            "--expect-red",
            "--backend",
            backend,
            "--cold",
            "-n",
            "1",
            "--llm",
            "--locals",
            "--python",
            &repo.python,
        ]);
        assert!(
            red.status.success(),
            "expected valid_red exit 0 ({backend}): stdout={} stderr={}",
            String::from_utf8_lossy(&red.stdout),
            String::from_utf8_lossy(&red.stderr),
        );
        let red_events = parse_jsonl(&red.stdout);
        let fail_ev = red_events
            .iter()
            .find(|v| v["t"] == "fail")
            .unwrap_or_else(|| panic!("missing fail event ({backend}): {red_events:?}"));
        assert_eq!(fail_ev["stage"], "call", "backend={backend} ev={fail_ev}");
        assert_eq!(
            fail_ev["exc_type"], "AssertionError",
            "backend={backend} ev={fail_ev}"
        );
        assert_eq!(
            fail_ev["hit_project_code"], true,
            "backend={backend} ev={fail_ev}"
        );
        assert!(
            fail_ev["locals"].is_object(),
            "expected --locals in valid_red ({backend}): {fail_ev}"
        );
        let red_sum = summary_of(&red.stdout);
        assert_eq!(
            red_sum["red_status"], "valid_red",
            "backend={backend} sum={red_sum}"
        );
        assert!(
            red_sum.get("red_hint").is_none(),
            "unexpected hint on valid_red ({backend}): {red_sum}"
        );

        // Fix implementation and confirm `ryjin --lf --llm` immediately turns green.
        repo.write(
            "src/calc/ops.py",
            "def apply_discount(price, pct):\n    return price - (price * pct // 100)\n",
        );
        let green = repo.run(&[
            "--lf",
            "--backend",
            backend,
            "--cold",
            "-n",
            "1",
            "--llm",
            "--python",
            &repo.python,
        ]);
        assert!(
            green.status.success(),
            "expected --lf green ({backend}): stdout={} stderr={}",
            String::from_utf8_lossy(&green.stdout),
            String::from_utf8_lossy(&green.stderr),
        );
        let green_sum = summary_of(&green.stdout);
        assert_eq!(green_sum["passed"].as_u64(), Some(1));
        assert_eq!(green_sum["failed"].as_u64(), Some(0));

        // Passing target under `--expect-red` -> exit 1 + unexpected_green.
        let ug = repo.run(&[
            "tests/test_valid_red.py",
            "--expect-red",
            "--backend",
            backend,
            "--cold",
            "-n",
            "1",
            "--llm",
            "--python",
            &repo.python,
        ]);
        assert!(!ug.status.success(), "unexpected_green must exit non-zero");
        assert_eq!(summary_of(&ug.stdout)["red_status"], "unexpected_green");

        // Bad Red (a): ImportError at collection.
        repo.write(
            "tests/test_bad_import.py",
            "import definitely_missing_ryjin_module\n\ndef test_nope():\n    assert False\n",
        );
        let bad_imp = repo.run(&[
            "tests/test_bad_import.py",
            "--expect-red",
            "--backend",
            backend,
            "--cold",
            "-n",
            "1",
            "--llm",
            "--python",
            &repo.python,
        ]);
        assert!(!bad_imp.status.success(), "import error must be bad_red");
        let imp_ev = parse_jsonl(&bad_imp.stdout)
            .into_iter()
            .find(|v| v["t"] == "fail")
            .unwrap();
        assert_eq!(imp_ev["stage"], "collect");
        assert_eq!(imp_ev["exc_type"], "ModuleNotFoundError");
        assert_eq!(imp_ev["hit_project_code"], false);
        assert_eq!(summary_of(&bad_imp.stdout)["red_status"], "bad_red");

        // Bad Red (b): undefined fixture during setup.
        repo.write(
            "tests/test_bad_fixture.py",
            "def test_missing_fx(no_such_fixture_xyz):\n    assert no_such_fixture_xyz\n",
        );
        let bad_fx = repo.run(&[
            "tests/test_bad_fixture.py",
            "--expect-red",
            "--backend",
            backend,
            "--cold",
            "-n",
            "1",
            "--llm",
            "--python",
            &repo.python,
        ]);
        assert!(!bad_fx.status.success(), "missing fixture must be bad_red");
        let fx_ev = parse_jsonl(&bad_fx.stdout)
            .into_iter()
            .find(|v| v["t"] == "fail")
            .unwrap();
        assert_eq!(fx_ev["stage"], "setup");
        assert_eq!(fx_ev["exc_type"], "FixtureLookupError");
        assert_eq!(fx_ev["hit_project_code"], false);
        assert_eq!(summary_of(&bad_fx.stdout)["red_status"], "bad_red");

        // Bad Red (c): test assertion fails without reaching any project code.
        repo.write(
            "tests/test_bad_unreached.py",
            "def helper_in_test():\n    return 1\n\ndef test_never_hits_src():\n    assert helper_in_test() == 2\n",
        );
        let bad_unr = repo.run(&[
            "tests/test_bad_unreached.py",
            "--expect-red",
            "--backend",
            backend,
            "--cold",
            "-n",
            "1",
            "--llm",
            "--python",
            &repo.python,
        ]);
        assert!(!bad_unr.status.success(), "unreached src must be bad_red");
        let unr_ev = parse_jsonl(&bad_unr.stdout)
            .into_iter()
            .find(|v| v["t"] == "fail")
            .unwrap();
        assert_eq!(unr_ev["stage"], "call");
        assert_eq!(unr_ev["exc_type"], "AssertionError");
        assert_eq!(unr_ev["hit_project_code"], false);
        assert_eq!(summary_of(&bad_unr.stdout)["red_status"], "bad_red");
    }

    // Verify `ryjin.pydantic_ai` wrapper forwards `expect_red` and `last_failed` cleanly.
    let mut cap_repo = TempRepo::new("expect_red_capability");
    cap_repo.stop_daemon = true;
    cap_repo.write("src/pkg/__init__.py", "");
    cap_repo.write("src/pkg/val.py", "def get_val():\n    return 1\n");
    cap_repo.write(
        "tests/test_val.py",
        "import sys\nfrom pathlib import Path\nsys.path.insert(0, str(Path(__file__).resolve().parent.parent / 'src'))\nfrom pkg.val import get_val\n\ndef test_val():\n    assert get_val() == 2\n",
    );
    let py_src = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../python")
        .canonicalize()
        .unwrap();
    let bin_path = TempRepo::bin();
    let py_out = Command::new(&cap_repo.python)
        .args([
            "-c",
            "import json, sys; from ryjin.pydantic_ai import RyjinCapability, ryjin_test; cap = RyjinCapability(root=sys.argv[1], python=sys.argv[2], binary=sys.argv[3]); assert 'valid_red' in cap.get_instructions(); _ts = cap.get_toolset(); evs = ryjin_test(paths=['tests/test_val.py'], expect_red=True, root=sys.argv[1], python=sys.argv[2], binary=sys.argv[3]); print(json.dumps(evs))",
            cap_repo.path.to_str().unwrap(),
            &cap_repo.python,
            bin_path.to_str().unwrap(),
        ])
        .env("PYTHONPATH", &py_src)
        .output()
        .expect("failed to test ryjin.pydantic_ai");
    assert!(
        py_out.status.success(),
        "pydantic_ai check failed: stdout={} stderr={}",
        String::from_utf8_lossy(&py_out.stdout),
        String::from_utf8_lossy(&py_out.stderr),
    );
    let evs: Vec<Value> = serde_json::from_slice(&py_out.stdout).unwrap();
    assert!(
        evs.iter()
            .any(|e| e["t"] == "summary" && e["red_status"] == "valid_red")
    );
}

#[test]
fn pre_commit_isolated_venv_prefers_project_venv_and_exits_zero_on_unaffected_or_cutoff() {
    let repo = TempRepo::new("pre_commit_venv");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"pc\"\nversion = \"0.0.0\"\n",
    );
    repo.write("src/pkg/__init__.py", "");
    repo.write("src/pkg/app.py", "def value():\n    return 7\n");
    repo.write("src/pkg/untested.py", "def lonely():\n    return 1\n");
    repo.write(
        "tests/test_app.py",
        "import sys\nfrom pathlib import Path\nsys.path.insert(0, str(Path(__file__).resolve().parent.parent / 'src'))\nfrom pkg.app import value\n\ndef test_value():\n    assert value() == 7\n",
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Create a poisoned isolated pre-commit hook environment that fails if invoked.
        let fake_pc_bin = repo
            .path
            .join(".cache")
            .join("pre-commit")
            .join("repo_hook")
            .join("py_env-python3")
            .join("bin");
        fs::create_dir_all(&fake_pc_bin).unwrap();
        let fake_pc_venv = fake_pc_bin.parent().unwrap();
        for exe in ["python", "python3"] {
            let shim = fake_pc_bin.join(exe);
            fs::write(
                &shim,
                "#!/bin/sh\necho wrong pre-commit python >&2\nexit 99\n",
            )
            .unwrap();
            fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
        }

        // Link project `.venv` to the test interpreter's virtualenv so `pyvenv.cfg` stays intact.
        let py_path = Path::new(&repo.python);
        let resolved_py = if py_path.components().count() == 1 {
            std::env::var_os("PATH")
                .into_iter()
                .flat_map(|raw| std::env::split_paths(&raw).collect::<Vec<_>>())
                .map(|dir| dir.join(py_path))
                .find(|cand| cand.is_file())
                .map(|cand| std::path::absolute(&cand).unwrap_or(cand))
                .unwrap_or_else(|| py_path.to_path_buf())
        } else {
            std::path::absolute(py_path).unwrap_or_else(|_| py_path.to_path_buf())
        };
        let real_venv = resolved_py.parent().and_then(|p| p.parent());
        if let Some(rv) = real_venv
            && rv.join("pyvenv.cfg").is_file()
        {
            std::os::unix::fs::symlink(rv, repo.path.join(".venv")).unwrap();
        } else {
            let vbin = repo.path.join(".venv").join("bin");
            fs::create_dir_all(&vbin).unwrap();
            std::os::unix::fs::symlink(&resolved_py, vbin.join("python")).unwrap();
        }
        assert!(
            repo.path.join(".venv").join("bin").join("python").is_file(),
            "expected executable project .venv/bin/python symlink"
        );

        let base_path = std::env::var_os("PATH").unwrap_or_default();
        let poisoned_path = std::env::join_paths(
            std::iter::once(fake_pc_bin.clone()).chain(std::env::split_paths(&base_path)),
        )
        .unwrap();

        // 1. Unaffected staged file exits 0 without invoking pre-commit python.
        let unaffected = Command::new(TempRepo::bin())
            .args([
                "--root",
                repo.path.to_str().unwrap(),
                "--affected",
                "src/pkg/untested.py",
            ])
            .env("VIRTUAL_ENV", fake_pc_venv)
            .env("PATH", &poisoned_path)
            .stdin(Stdio::null())
            .output()
            .expect("failed to run ryjin --affected on untested file");
        assert!(
            unaffected.status.success(),
            "unaffected file must exit 0: stdout={} stderr={}",
            String::from_utf8_lossy(&unaffected.stdout),
            String::from_utf8_lossy(&unaffected.stderr),
        );

        // 2. Flags between `--affected` and staged files still bind staged files and prefer `./.venv`.
        let run_app = Command::new(TempRepo::bin())
            .args([
                "--root",
                repo.path.to_str().unwrap(),
                "--affected",
                "--cold",
                "-n",
                "1",
                "--llm",
                "src/pkg/app.py",
            ])
            .env("VIRTUAL_ENV", fake_pc_venv)
            .env("PATH", &poisoned_path)
            .stdin(Stdio::null())
            .output()
            .expect("failed to run ryjin --affected --cold src/app.py");
        assert!(
            run_app.status.success(),
            "project ./.venv must win over pre-commit venv: stdout={} stderr={}",
            String::from_utf8_lossy(&run_app.stdout),
            String::from_utf8_lossy(&run_app.stderr),
        );
        assert_eq!(summary_of(&run_app.stdout)["passed"].as_u64(), Some(1));

        // 3. Comment-only edit hits semantic early cutoff and exits 0.
        repo.write(
            "src/pkg/app.py",
            "# comment only\ndef value():\n    return 7\n",
        );
        let cutoff = Command::new(TempRepo::bin())
            .args([
                "--root",
                repo.path.to_str().unwrap(),
                "--affected",
                "src/pkg/app.py",
                "--llm",
            ])
            .env("VIRTUAL_ENV", fake_pc_venv)
            .env("PATH", &poisoned_path)
            .stdin(Stdio::null())
            .output()
            .expect("failed to run ryjin --affected early cutoff");
        assert!(
            cutoff.status.success(),
            "early cutoff must exit 0: stdout={} stderr={}",
            String::from_utf8_lossy(&cutoff.stdout),
            String::from_utf8_lossy(&cutoff.stderr),
        );
        assert_eq!(
            summary_of(&cutoff.stdout)["early_cutoff"].as_bool(),
            Some(true)
        );
    }
}
