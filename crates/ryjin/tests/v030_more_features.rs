//! Integration tests for async direct-call isolation, pure session `autouse` direct-call
//! allowance, clean background daemon prewarming, `--diff-cov`, `[tool.uv.workspace]` isolation,
//! and `--durations` reporting.

use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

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
            std::env::temp_dir().join(format!("ryjin_v030m_{prefix}_{}_{id}", std::process::id()));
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

    fn git(&self, args: &[&str]) {
        let out = Command::new("git")
            .args(args)
            .current_dir(&self.path)
            .stdin(Stdio::null())
            .output()
            .expect("failed to run git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn has_module(&self, mod_name: &str) -> bool {
        Command::new(&self.python)
            .args([
                "-c",
                &format!("import importlib.util, sys; sys.exit(0 if importlib.util.find_spec({mod_name:?}) else 1)"),
            ])
            .status()
            .is_ok_and(|s| s.success())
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

fn parse_jsonl(bytes: &[u8]) -> Vec<Value> {
    String::from_utf8_lossy(bytes)
        .lines()
        .filter_map(|ln| serde_json::from_str::<Value>(ln).ok())
        .collect()
}

#[test]
fn session_autouse_non_generator_runs_once_and_impure_autouse_falls_back() {
    let repo = TempRepo::new("sess_autouse");
    repo.write(
        "tests/test_autouse.py",
        r#"
import unittest
import pytest

EVENTS = []

@pytest.fixture(scope="session", autouse=True)
def pure_session_setup():
    EVENTS.append("sess")
    return "ready"

@pytest.fixture(scope="function")
def val(tmp_path):
    p = tmp_path / "f.txt"
    p.write_text("ok")
    return p.read_text()

def test_a(val):
    assert val == "ok"
    assert EVENTS.count("sess") == 1

def test_b(val):
    assert val == "ok"
    assert EVENTS.count("sess") == 1

class TestUnit(unittest.TestCase):
    def test_unit_kept(self):
        self.assertEqual(2 + 2, 4)
"#,
    );
    repo.write(
        "tests/test_impure_autouse.py",
        r#"
import pytest

LOG = []

@pytest.fixture(scope="function", autouse=True)
def fn_au():
    LOG.append("enter")
    yield
    LOG.append("exit")

def test_first():
    assert LOG == ["enter"]

def test_second():
    assert LOG == ["enter", "exit", "enter"]
"#,
    );
    let out = repo.run(&["--cold", "-n", "1", "--llm", "--python", &repo.python]);
    assert!(
        out.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let evs = parse_jsonl(&out.stdout);
    let sum = evs.iter().find(|e| e["t"] == "summary").unwrap();
    assert_eq!(sum["passed"].as_u64(), Some(5));
    assert_eq!(sum["failed"].as_u64(), Some(0));

    // Also verify `_compile_direct_item_plan` accepts pure session and function yield autouse
    // fixtures while keeping unsupported ones on the standard protocol path.
    let probe = Command::new(&repo.python)
        .args([
            "-c",
            r#"
import importlib.util, pathlib, sys
spec = importlib.util.spec_from_file_location("zh", sys.argv[1])
zh = importlib.util.module_from_spec(spec)
spec.loader.exec_module(zh)
p = pathlib.Path(sys.argv[2])
plan = zh._build_session_and_plan(p, ["tests"], None, None, [], 1)
by_name = {it.name: bool(plan["direct_single"][i]) for i, it in enumerate(plan["all_items"])}
assert by_name["test_a"] is True, by_name
assert by_name["test_b"] is True, by_name
assert by_name["test_unit_kept"] is False, by_name
assert by_name["test_first"] is True, by_name
assert by_name["test_second"] is True, by_name
"#,
            &Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("src/zygote_host.py")
                .to_string_lossy(),
            &repo.path.to_string_lossy(),
        ])
        .output()
        .unwrap();
    assert!(
        probe.status.success(),
        "probe stderr={}",
        String::from_utf8_lossy(&probe.stderr)
    );
}

#[test]
fn async_direct_call_isolates_contextvars_and_drains_tasks() {
    let repo = TempRepo::new("async_direct");
    let has_anyio = repo.has_module("anyio");
    let has_pytest_asyncio = repo.has_module("pytest_asyncio");
    if !has_anyio && !has_pytest_asyncio {
        return;
    }

    let mut content = String::from(
        r#"
import asyncio
import contextvars
import pytest

VAR = contextvars.ContextVar("ryjin_test_var", default="clean")
FIX_VAR = contextvars.ContextVar("ryjin_fix_var", default="unset")
LEAKED_CANCELLED = []

@pytest.fixture(scope="session", autouse=True)
def pure_sess():
    return True

@pytest.fixture(scope="function")
def helper(tmp_path):
    FIX_VAR.set("from_fixture")
    p = tmp_path / "f.txt"
    p.write_text("ok")
    return str(p.name)

async def _bg_task():
    try:
        await asyncio.sleep(30)
    except asyncio.CancelledError:
        LEAKED_CANCELLED.append(True)
        raise
"#,
    );
    if has_anyio {
        content.push_str(
            r#"
@pytest.mark.anyio
async def test_anyio_first(helper, anyio_backend):
    assert VAR.get() == "clean"
    assert FIX_VAR.get() == "from_fixture"
    VAR.set("dirty")
    if anyio_backend == "asyncio":
        loop = asyncio.get_running_loop()
        loop.set_debug(True)
        loop.set_exception_handler(lambda _l, _c: None)
        asyncio.create_task(_bg_task())
        await asyncio.sleep(0)
    assert helper

@pytest.mark.anyio
async def test_anyio_second(helper, anyio_backend):
    assert VAR.get() == "clean"
    assert FIX_VAR.get() == "from_fixture"
    if anyio_backend == "asyncio":
        loop = asyncio.get_running_loop()
        assert loop.get_debug() is False
        assert loop.get_exception_handler() is None
    assert helper
"#,
        );
    }
    if has_pytest_asyncio {
        content.push_str(
            r#"
PREV_LOOPS = []

@pytest.mark.asyncio
async def test_asyncio_first(helper):
    assert VAR.get() == "clean"
    VAR.set("dirty")
    PREV_LOOPS.append(asyncio.get_running_loop())
    asyncio.create_task(_bg_task())
    await asyncio.sleep(0)
    assert helper

@pytest.mark.asyncio
async def test_asyncio_second(helper):
    assert VAR.get() == "clean"
    assert len(PREV_LOOPS) == 1
    assert PREV_LOOPS[0].is_closed() is True
    assert helper
"#,
        );
    }
    content.push_str(
        r#"
def test_after_async_saw_cancelled_tasks():
    assert len(LEAKED_CANCELLED) >= 1
"#,
    );
    repo.write("pyproject.toml", "[project]\nname = \"async_demo\"\n");
    repo.write("tests/test_async.py", &content);

    let out = repo.run(&["--cold", "-n", "1", "--llm", "--python", &repo.python]);
    assert!(
        out.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let evs = parse_jsonl(&out.stdout);
    let sum = evs.iter().find(|e| e["t"] == "summary").unwrap();
    assert_eq!(sum["failed"].as_u64(), Some(0));
    assert!(sum["passed"].as_u64().unwrap() >= 2);

    // Confirm asyncio direct-call compiled while trio stayed on standard protocol.
    let probe = Command::new(&repo.python)
        .args([
            "-c",
            r#"
import importlib.util, pathlib, sys
spec = importlib.util.spec_from_file_location("zh", sys.argv[1])
zh = importlib.util.module_from_spec(spec)
spec.loader.exec_module(zh)
p = pathlib.Path(sys.argv[2])
plan = zh._build_session_and_plan(p, ["tests"], None, None, [], 1, has_async_tests=True)
by_id = {it.name: bool(plan["direct_single"][i]) for i, it in enumerate(plan["all_items"])}
if "test_anyio_first[asyncio]" in by_id:
    assert by_id["test_anyio_first[asyncio]"] is True, by_id
if "test_anyio_first[trio]" in by_id:
    assert by_id["test_anyio_first[trio]"] is False, by_id
if "test_asyncio_first" in by_id:
    assert by_id["test_asyncio_first"] is True, by_id
"#,
            &Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("src/zygote_host.py")
                .to_string_lossy(),
            &repo.path.to_string_lossy(),
        ])
        .output()
        .unwrap();
    assert!(
        probe.status.success(),
        "async probe stderr={}",
        String::from_utf8_lossy(&probe.stderr)
    );
}

#[test]
fn session_autouse_failure_is_cached_and_global_timeout_disables_bypass() {
    let repo = TempRepo::new("sess_fail_timeout");
    repo.write(
        "tests/test_sess_fail.py",
        r#"
import pytest

CALLS = []

@pytest.fixture(scope="session", autouse=True)
def failing_sess():
    CALLS.append(1)
    raise RuntimeError("boom_once")

def test_one():
    assert True

def test_two():
    assert True
"#,
    );
    let out = repo.run(&["--cold", "-n", "1", "--llm", "--python", &repo.python]);
    assert_eq!(out.status.code(), Some(1));

    let probe = Command::new(&repo.python)
        .args([
            "-c",
            r#"
import importlib.util, pathlib, sys, types
spec = importlib.util.spec_from_file_location("zh", sys.argv[1])
zh = importlib.util.module_from_spec(spec)
spec.loader.exec_module(zh)

# Verify failing session autouse fixture runs once and caches its exception.
p = pathlib.Path(sys.argv[2])
plan = zh._build_session_and_plan(p, ["tests"], None, None, [], 1)
assert all(bool(plan["direct_single"][i]) for i in range(len(plan["all_items"])))
import _pytest.outcomes as _po
it0, it1 = plan["all_items"][0], plan["all_items"][1]
dp0, dp1 = plan["direct_plans"][0], plan["direct_plans"][1]
o0, f0 = zh._run_direct_item(
    it0, dp0, plan["cfg"], plan["sess"], None, it1, [], [], str(p),
    False, False, False, 0.0, _po.Skipped, _po.XFailed,
)
o1, f1 = zh._run_direct_item(
    it1, dp1, plan["cfg"], plan["sess"], None, plan["sess"], [], [], str(p),
    False, False, False, 0.0, _po.Skipped, _po.XFailed,
)
assert o0 == "setup_error" and len(f0) == 1 and o1 == "setup_error" and len(f1) == 1, (o0, f0, o1, f1)
mod = it0.module
assert len(mod.CALLS) == 1, f"expected 1 call, got {mod.CALLS}"

# Verify global timeout ini / option detection.
def _mk_cfg(opt_timeout=None, ini_timeout=""):
    class _H:
        def get_hookimpls(self):
            return []
    class _Hooks:
        pytest_timeout_set_timer = _H()
    class _Cfg:
        hook = _Hooks()
        option = types.SimpleNamespace(timeout=opt_timeout)
        def getini(self, name):
            if name == "timeout":
                return ini_timeout
            raise KeyError(name)
    return _Cfg()

assert zh._has_active_pytest_timeout(_mk_cfg()) is False
assert zh._has_active_pytest_timeout(_mk_cfg(opt_timeout=0)) is False
assert zh._has_active_pytest_timeout(_mk_cfg(opt_timeout=5)) is True
assert zh._has_active_pytest_timeout(_mk_cfg(ini_timeout="2.5")) is True
assert zh._has_active_pytest_timeout(_mk_cfg(ini_timeout="0")) is False
"#,
            &Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("src/zygote_host.py")
                .to_string_lossy(),
            &repo.path.to_string_lossy(),
        ])
        .output()
        .unwrap();
    assert!(
        probe.status.success(),
        "probe stdout={} stderr={}",
        String::from_utf8_lossy(&probe.stdout),
        String::from_utf8_lossy(&probe.stderr)
    );
}

#[test]
fn warm_daemon_background_prewarm_avoids_duplicate_register_on_edit() {
    let mut repo = TempRepo::new("bg_prewarm");
    repo.stop_daemon = true;
    repo.write(
        "reg.py",
        r#"
REGISTRY = []

def register(name):
    def deco(fn):
        if name in REGISTRY:
            raise RuntimeError(f"duplicate registration: {name}")
        REGISTRY.append(name)
        return fn
    return deco

@register("alpha")
def alpha():
    return 1
"#,
    );
    repo.write(
        "tests/test_reg.py",
        r#"
import reg

def test_one():
    assert reg.alpha() == 1
    assert reg.REGISTRY == ["alpha"]

def test_two():
    assert len(reg.REGISTRY) == 1
"#,
    );

    let r1 = repo.run(&["-n", "2", "--llm", "--python", &repo.python]);
    assert!(
        r1.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&r1.stdout),
        String::from_utf8_lossy(&r1.stderr)
    );
    let evs1 = parse_jsonl(&r1.stdout);
    let sum1 = evs1.iter().find(|e| e["t"] == "summary").unwrap();
    assert_eq!(sum1["passed"].as_u64(), Some(2));
    if sum1["backend"].as_str() != Some("pep734-subinterp") {
        return;
    }

    let r1_reg_mtime = fs::metadata(repo.path.join("reg.py"))
        .unwrap()
        .modified()
        .unwrap();

    // Edit the @register module with identical size and same integer-second mtime
    // so CPython's timestamp-based .pyc header collides unless stale bytecode is unlinked.
    repo.write(
        "reg.py",
        r#"
REGISTRY = []

def register(name):
    def deco(fn):
        if name in REGISTRY:
            raise RuntimeError(f"duplicate registration: {name}")
        REGISTRY.append(name)
        return fn
    return deco

@register("alpha")
def alpha():
    return 2
"#,
    );
    let r1_dur = r1_reg_mtime.duration_since(std::time::UNIX_EPOCH).unwrap();
    let same_sec_ns = if r1_dur.subsec_nanos() < 500_000_000 {
        r1_dur + Duration::from_nanos(1_000_000)
    } else {
        r1_dur - Duration::from_nanos(1_000_000)
    };
    fs::OpenOptions::new()
        .write(true)
        .open(repo.path.join("reg.py"))
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + same_sec_ns)
        .unwrap();
    repo.write(
        "tests/test_reg.py",
        r#"
import reg

def test_one():
    assert reg.alpha() == 2
    assert reg.REGISTRY == ["alpha"]

def test_two():
    assert len(reg.REGISTRY) == 1
"#,
    );

    let deadline = Instant::now() + Duration::from_secs(6);
    let mut ready = false;
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(250));
        let st = repo.run(&["daemon", "status", "--python", &repo.python]);
        if let Ok(v) = serde_json::from_slice::<Value>(&st.stdout)
            && v["bg_prewarm_ready"].as_bool() == Some(true)
        {
            ready = true;
            break;
        }
    }
    assert!(
        ready,
        "daemon did not finish clean background prewarm after edit"
    );

    let r2 = repo.run(&["-n", "2", "--llm", "--python", &repo.python]);
    assert!(
        r2.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&r2.stdout),
        String::from_utf8_lossy(&r2.stderr)
    );
    let evs2 = parse_jsonl(&r2.stdout);
    let sum2 = evs2.iter().find(|e| e["t"] == "summary").unwrap();
    assert_eq!(sum2["passed"].as_u64(), Some(2));
    assert_eq!(sum2["failed"].as_u64(), Some(0));

    let st_after = repo.run(&["daemon", "status", "--python", &repo.python]);
    let sv: Value = serde_json::from_slice(&st_after.stdout).unwrap();
    assert!(
        sv["bg_prewarm_hits"].as_u64().unwrap_or(0) >= 1,
        "expected bg_prewarm_hits >= 1, got {sv}"
    );

    // Introducing a process-global hazard skips idle background prewarming.
    std::thread::sleep(Duration::from_millis(50));
    repo.write(
        "tests/test_reg.py",
        r#"
import os
import reg

def test_one():
    old = os.umask(0o022)
    os.umask(old)
    assert reg.alpha() == 2
"#,
    );
    std::thread::sleep(Duration::from_millis(500));
    let st_haz = repo.run(&["daemon", "status", "--python", &repo.python]);
    let hz: Value = serde_json::from_slice(&st_haz.stdout).unwrap();
    assert_eq!(
        hz["bg_prewarm_ready"].as_bool(),
        Some(false),
        "expected hazard edit to skip background prewarm, got {hz}"
    );
    assert_eq!(
        hz["bg_prewarm_running"].as_bool(),
        Some(false),
        "expected hazard edit not to start background prewarm, got {hz}"
    );

    // A subsequent benign edit must not re-arm prewarm on the hazard-bearing suite.
    std::thread::sleep(Duration::from_millis(50));
    repo.write(
        "reg.py",
        r#"
REGISTRY = []

def register(name):
    def deco(fn):
        if name in REGISTRY:
            raise RuntimeError(f"duplicate registration: {name}")
        REGISTRY.append(name)
        return fn
    return deco

@register("alpha")
def alpha():
    return 3
"#,
    );
    std::thread::sleep(Duration::from_millis(500));
    let st_after_benign = repo.run(&["daemon", "status", "--python", &repo.python]);
    let ab: Value = serde_json::from_slice(&st_after_benign.stdout).unwrap();
    assert_eq!(
        ab["bg_prewarm_ready"].as_bool(),
        Some(false),
        "expected disarmed daemon to stay idle after benign edit, got {ab}"
    );
    assert_eq!(
        ab["bg_prewarm_running"].as_bool(),
        Some(false),
        "expected disarmed daemon not to start background prewarm, got {ab}"
    );

    // Re-arm on benign code, then introduce a helper hazard alongside a collection error.
    // Fixing only the test file must not trigger background prewarming on the hazard-bearing helper.
    repo.write(
        "tests/test_reg.py",
        r#"
import reg

def test_one():
    assert reg.alpha() == 3
    assert reg.REGISTRY == ["alpha"]

def test_two():
    assert len(reg.REGISTRY) == 1
"#,
    );
    let r_rearm = repo.run(&["-n", "2", "--llm", "--python", &repo.python]);
    assert!(
        r_rearm.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&r_rearm.stdout),
        String::from_utf8_lossy(&r_rearm.stderr)
    );
    let rearm_evs = parse_jsonl(&r_rearm.stdout);
    let rearm_sum = rearm_evs.iter().find(|e| e["t"] == "summary").unwrap();
    assert_eq!(rearm_sum["backend"].as_str(), Some("pep734-subinterp"));

    std::thread::sleep(Duration::from_millis(50));
    repo.write(
        "reg.py",
        r#"
import os
os.environ["RYJIN_R3_HAZ"] = "1"
REGISTRY = []

def register(name):
    def deco(fn):
        if name in REGISTRY:
            raise RuntimeError(f"duplicate registration: {name}")
        REGISTRY.append(name)
        return fn
    return deco

@register("alpha")
def alpha():
    return 3
"#,
    );
    repo.write("tests/test_reg.py", "def test_syntax_err(:\n    pass\n");
    let col_err = repo.run(&["-n", "2", "--llm", "--python", &repo.python]);
    assert!(
        !col_err.status.success(),
        "expected collection error to fail: stdout={} stderr={}",
        String::from_utf8_lossy(&col_err.stdout),
        String::from_utf8_lossy(&col_err.stderr)
    );

    std::thread::sleep(Duration::from_millis(50));
    repo.write(
        "tests/test_reg.py",
        r#"
import reg

def test_one():
    assert reg.alpha() == 3
"#,
    );
    std::thread::sleep(Duration::from_millis(500));
    let st_after_col_err = repo.run(&["daemon", "status", "--python", &repo.python]);
    let ce: Value = serde_json::from_slice(&st_after_col_err.stdout).unwrap();
    assert_eq!(
        ce["bg_prewarm_ready"].as_bool(),
        Some(false),
        "expected collection error run to disarm background prewarm, got {ce}"
    );
    assert_eq!(
        ce["bg_prewarm_running"].as_bool(),
        Some(false),
        "expected collection error run not to restart background prewarm, got {ce}"
    );
}

#[test]
fn symbolic_parametrize_canonical_ids_match_pytest_and_lf() {
    let repo = TempRepo::new("sym_ids");
    repo.write(
        "tests/test_sym_ids.py",
        r#"
import pytest

@pytest.mark.parametrize("a", [1, 2])
@pytest.mark.parametrize("b", [3, 4])
def test_stacked(a, b):
    assert not (a == 2 and b == 3)

@pytest.mark.parametrize("c", [5])
class TestC:
    @pytest.mark.parametrize("a", [1])
    @pytest.mark.parametrize("b", [3])
    def test_m(self, a, b, c):
        assert False

@pytest.mark.parametrize("x", ["a", "a"])
def test_dup(x):
    assert False

OBJ = object()

@pytest.mark.parametrize("o", [OBJ, OBJ])
def test_obj(o):
    assert False
"#,
    );
    let r1 = repo.run(&["--cold", "-n", "1", "--llm", "--python", &repo.python]);
    assert_eq!(r1.status.code(), Some(1));
    let fail_ids: Vec<String> = parse_jsonl(&r1.stdout)
        .into_iter()
        .filter(|e| e["t"] == "fail")
        .filter_map(|e| e["id"].as_str().map(str::to_string))
        .collect();
    for expected in [
        "tests/test_sym_ids.py::test_stacked[3-2]",
        "tests/test_sym_ids.py::TestC::test_m[3-1-5]",
        "tests/test_sym_ids.py::test_dup[a0]",
        "tests/test_sym_ids.py::test_dup[a1]",
        "tests/test_sym_ids.py::test_obj[o0]",
        "tests/test_sym_ids.py::test_obj[o1]",
    ] {
        assert!(
            fail_ids.iter().any(|id| id == expected),
            "missing {expected} in {fail_ids:?}"
        );
    }

    // Re-running with --lf selects all 6 failing cases cleanly.
    let r2 = repo.run(&[
        "--cold",
        "-n",
        "1",
        "--lf",
        "--llm",
        "--python",
        &repo.python,
    ]);
    assert_eq!(r2.status.code(), Some(1));
    let sum2 = parse_jsonl(&r2.stdout)
        .into_iter()
        .find(|e| e["t"] == "summary")
        .unwrap();
    assert_eq!(sum2["passed"].as_u64(), Some(0));
    assert_eq!(sum2["failed"].as_u64(), Some(6));

    // Deselecting an earlier duplicate parameter via -m must preserve pytest's suffix.
    repo.write(
        "pyproject.toml",
        "[tool.pytest.ini_options]\nmarkers = [\"slow\"]\n",
    );
    repo.write(
        "tests/test_sym_mark_dup.py",
        r#"
import pytest

@pytest.mark.parametrize("m", [pytest.param("a", marks=pytest.mark.slow), "a"])
def test_marked_dup(m):
    assert False
"#,
    );
    let r3 = repo.run(&[
        "tests/test_sym_mark_dup.py",
        "--cold",
        "-n",
        "1",
        "-m",
        "not slow",
        "--llm",
        "--python",
        &repo.python,
    ]);
    assert_eq!(r3.status.code(), Some(1));
    let fail_ids3: Vec<String> = parse_jsonl(&r3.stdout)
        .into_iter()
        .filter(|e| e["t"] == "fail")
        .filter_map(|e| e["id"].as_str().map(str::to_string))
        .collect();
    assert_eq!(
        fail_ids3,
        vec!["tests/test_sym_mark_dup.py::test_marked_dup[a1]"]
    );

    let r4 = repo.run(&[
        "tests/test_sym_mark_dup.py",
        "--cold",
        "-n",
        "1",
        "--lf",
        "--llm",
        "--python",
        &repo.python,
    ]);
    assert_eq!(r4.status.code(), Some(1));
    let evs4 = parse_jsonl(&r4.stdout);
    let sum4 = evs4.iter().find(|e| e["t"] == "summary").unwrap();
    assert_eq!(sum4["passed"].as_u64(), Some(0));
    assert_eq!(sum4["failed"].as_u64(), Some(1));
    let fail_ids4: Vec<String> = evs4
        .into_iter()
        .filter(|e| e["t"] == "fail")
        .filter_map(|e| e["id"].as_str().map(str::to_string))
        .collect();
    assert_eq!(
        fail_ids4,
        vec!["tests/test_sym_mark_dup.py::test_marked_dup[a1]"]
    );
}

#[test]
fn diff_cov_reports_changed_lines_and_enforces_threshold() {
    let repo = TempRepo::new("diff_cov");
    repo.write("src/calc.py", "def add(a, b):\n    return a + b\n");
    repo.write(
        "tests/test_calc.py",
        "from src.calc import add\n\ndef test_add():\n    assert add(1, 2) == 3\n",
    );
    repo.git(&["init", "-q"]);
    repo.git(&["config", "user.email", "test@example.com"]);
    repo.git(&["config", "user.name", "Test"]);
    repo.git(&["add", "."]);
    repo.git(&["commit", "-q", "-m", "initial"]);

    // Modify calc.py with 2 new executable lines, only 1 covered by test_calc.py.
    repo.write(
        "src/calc.py",
        "def add(a, b):\n    return a + b\n\ndef branchy(x):\n    if x > 0:\n        return x\n    return -x\n",
    );
    repo.write(
        "tests/test_calc.py",
        "from src.calc import add, branchy\n\ndef test_add():\n    assert add(1, 2) == 3\n    assert branchy(5) == 5\n",
    );

    let fail_out = repo.run(&[
        "--cold",
        "-n",
        "1",
        "--cov=src",
        "--diff-cov",
        "--diff-cov-fail-under=95",
        "--llm",
        "--python",
        &repo.python,
    ]);
    assert_eq!(
        fail_out.status.code(),
        Some(1),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&fail_out.stdout),
        String::from_utf8_lossy(&fail_out.stderr)
    );
    let evs = parse_jsonl(&fail_out.stdout);
    let sum = evs.iter().find(|e| e["t"] == "summary").unwrap();
    assert_eq!(sum["diff_cov_fail_under_failed"].as_bool(), Some(true));
    assert!(sum["diff_cov_pct"].as_f64().unwrap() < 95.0);
    assert!(sum["diff_cov_missing"]["src/calc.py"].is_array());

    let ok_out = repo.run(&[
        "--cold",
        "-n",
        "1",
        "--cov=src",
        "--diff-cov",
        "HEAD",
        "--diff-cov-fail-under=50",
        "--python",
        &repo.python,
    ]);
    assert!(
        ok_out.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&ok_out.stdout),
        String::from_utf8_lossy(&ok_out.stderr)
    );
    assert!(String::from_utf8_lossy(&ok_out.stdout).contains("Diff coverage (vs HEAD):"));
}

#[test]
fn uv_workspace_isolates_colliding_members_and_aggregates_reports() {
    let repo = TempRepo::new("uv_ws");
    repo.write(
        "pyproject.toml",
        "[tool.uv.workspace]\nmembers = [\"packages/*\"]\n",
    );
    repo.write(
        "packages/alpha/pyproject.toml",
        "[project]\nname = \"alpha\"\nversion = \"0.1.0\"\n",
    );
    repo.write("packages/alpha/app/__init__.py", "");
    repo.write(
        "packages/alpha/app/service.py",
        "def who():\n    return 'alpha'\n",
    );
    repo.write("packages/alpha/tests/conftest.py", "LABEL = 'alpha'\n");
    repo.write(
        "packages/alpha/tests/test_service.py",
        "from app.service import who\n\ndef test_alpha():\n    assert who() == 'alpha'\n",
    );

    repo.write(
        "packages/beta/pyproject.toml",
        "[project]\nname = \"beta\"\nversion = \"0.1.0\"\ndependencies = [\"alpha>=0.1.0\"]\n",
    );
    repo.write("packages/beta/app/__init__.py", "");
    repo.write(
        "packages/beta/app/service.py",
        "def who():\n    return 'beta'\n",
    );
    repo.write("packages/beta/tests/conftest.py", "LABEL = 'beta'\n");
    repo.write(
        "packages/beta/tests/test_service.py",
        "from app.service import who\n\ndef test_beta():\n    assert who() == 'beta'\n",
    );

    let out = repo.run(&[
        "--cold",
        "-n",
        "1",
        "--cov",
        "--junitxml=junit.xml",
        "--ctrf=ctrf.json",
        "--llm",
        "--python",
        &repo.python,
    ]);
    assert!(
        out.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let evs = parse_jsonl(&out.stdout);
    let sum = evs.iter().find(|e| e["t"] == "summary").unwrap();
    assert_eq!(sum["passed"].as_u64(), Some(2));
    assert_eq!(sum["failed"].as_u64(), Some(0));
    assert_eq!(
        sum["workspace_members"],
        serde_json::json!(["packages/alpha", "packages/beta"])
    );
    let junit = fs::read_to_string(repo.path.join("junit.xml")).unwrap();
    assert!(
        junit.contains("packages/alpha/tests/test_service.py"),
        "{junit}"
    );
    assert!(
        junit.contains("packages/beta/tests/test_service.py"),
        "{junit}"
    );
    let ctrf: Value =
        serde_json::from_str(&fs::read_to_string(repo.path.join("ctrf.json")).unwrap()).unwrap();
    assert_eq!(ctrf["results"]["summary"]["passed"].as_u64(), Some(2));
}

#[test]
fn uv_workspace_includes_root_tests_and_defers_seed_green_hashes() {
    let repo = TempRepo::new("uv_ws_root_defer");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"ws-root\"\nversion = \"0.1.0\"\n[tool.uv.workspace]\nmembers = [\"packages/*\"]\n",
    );
    repo.write("tests/test_root.py", "def test_root():\n    assert True\n");
    repo.write(
        "packages/lib/pyproject.toml",
        "[project]\nname = \"ws-lib\"\nversion = \"0.1.0\"\n",
    );
    repo.write(
        "packages/lib/wslib/__init__.py",
        "def val():\n    return 1\n",
    );
    repo.write(
        "packages/lib/tests/test_lib.py",
        "def test_lib_unrelated():\n    assert True\n",
    );
    repo.write(
        "packages/app/pyproject.toml",
        "[project]\nname = \"ws-app\"\nversion = \"0.1.0\"\ndependencies = [\"ws-lib>=0.1.0\"]\n",
    );
    repo.write(
        "packages/app/tests/test_app.py",
        "import sys, pathlib\nsys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[2] / 'lib'))\nfrom wslib import val\n\ndef test_app():\n    assert val() == 1\n",
    );

    // Full run includes root AND both descendant members without double-collecting members.
    let full = repo.run(&["--cold", "-n", "1", "--llm", "--python", &repo.python]);
    assert!(
        full.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&full.stdout),
        String::from_utf8_lossy(&full.stderr)
    );
    let fsum = parse_jsonl(&full.stdout)
        .into_iter()
        .find(|e| e["t"] == "summary")
        .unwrap();
    assert_eq!(fsum["passed"].as_u64(), Some(3));
    assert_eq!(fsum["failed"].as_u64(), Some(0));

    // Direct target pointing to root test executes only root test.
    let root_only = repo.run(&[
        "--cold",
        "-n",
        "1",
        "--llm",
        "--python",
        &repo.python,
        "tests/test_root.py",
    ]);
    assert!(root_only.status.success());
    let rsum = parse_jsonl(&root_only.stdout)
        .into_iter()
        .find(|e| e["t"] == "summary")
        .unwrap();
    assert_eq!(rsum["passed"].as_u64(), Some(1));

    // Break wslib without breaking wslib's own unrelated test: ws-app fails and wslib's green hash must NOT be cached.
    repo.write(
        "packages/lib/wslib/__init__.py",
        "def val():\n    return 2\n",
    );
    let aff1 = repo.run(&[
        "--cold",
        "-n",
        "1",
        "--llm",
        "--python",
        &repo.python,
        "--affected",
        "packages/lib/wslib/__init__.py",
    ]);
    assert_eq!(
        aff1.status.code(),
        Some(1),
        "expected reverse-dependent failure, stdout={}",
        String::from_utf8_lossy(&aff1.stdout)
    );

    // Re-running affected must NOT early-cutoff as green!
    let aff2 = repo.run(&[
        "--cold",
        "-n",
        "1",
        "--llm",
        "--python",
        &repo.python,
        "--affected",
        "packages/lib/wslib/__init__.py",
    ]);
    assert_eq!(
        aff2.status.code(),
        Some(1),
        "broken library hash was prematurely recorded green! stdout={}",
        String::from_utf8_lossy(&aff2.stdout)
    );
}

#[test]
fn durations_prints_slowest_phases_in_term_and_llm_modes() {
    let repo = TempRepo::new("durations");
    repo.write(
        "tests/test_durs.py",
        r#"
import time

def test_fast():
    assert True

def test_slow():
    time.sleep(0.06)
    assert True
"#,
    );
    let term = repo.run(&[
        "--cold",
        "-n",
        "1",
        "--durations=3",
        "--durations-min=0",
        "--python",
        &repo.python,
    ]);
    assert!(
        term.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&term.stderr)
    );
    let stdout = String::from_utf8_lossy(&term.stdout);
    assert!(stdout.contains("slowest 3 durations"), "{stdout}");
    assert!(stdout.contains("test_slow"), "{stdout}");

    let llm = repo.run(&[
        "--cold",
        "-n",
        "1",
        "--durations=2",
        "--durations-min=0",
        "--llm",
        "--python",
        &repo.python,
    ]);
    assert!(llm.status.success());
    let evs = parse_jsonl(&llm.stdout);
    let sum = evs.iter().find(|e| e["t"] == "summary").unwrap();
    let durs = sum["durations"].as_array().unwrap();
    assert_eq!(durs.len(), 2);
    assert!(durs[0]["id"].as_str().unwrap().contains("test_slow"));
    assert_eq!(durs[0]["when"].as_str(), Some("call"));
}

#[test]
fn llm_direct_calls_preserve_cli_and_ini_warning_filters() {
    let repo = TempRepo::new("warn_filters");
    repo.write(
        "tests/test_warn.py",
        "import warnings\n\ndef test_emits_warning():\n    warnings.warn('boom', UserWarning)\n",
    );

    let cli_out = repo.run(&[
        "--cold",
        "-n",
        "1",
        "--llm",
        "-W",
        "error::UserWarning",
        "--python",
        &repo.python,
    ]);
    assert_eq!(
        cli_out.status.code(),
        Some(1),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&cli_out.stdout),
        String::from_utf8_lossy(&cli_out.stderr)
    );
    let cli_evs = parse_jsonl(&cli_out.stdout);
    let cli_sum = cli_evs.iter().find(|e| e["t"] == "summary").unwrap();
    assert_eq!(cli_sum["failed"].as_u64(), Some(1));

    repo.write(
        "pyproject.toml",
        "[tool.pytest.ini_options]\nfilterwarnings = [\"error::UserWarning\"]\n",
    );
    let ini_out = repo.run(&["--cold", "-n", "1", "--llm", "--python", &repo.python]);
    assert_eq!(
        ini_out.status.code(),
        Some(1),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&ini_out.stdout),
        String::from_utf8_lossy(&ini_out.stderr)
    );
    let ini_evs = parse_jsonl(&ini_out.stdout);
    let ini_sum = ini_evs.iter().find(|e| e["t"] == "summary").unwrap();
    assert_eq!(ini_sum["failed"].as_u64(), Some(1));
}

#[test]
fn wedged_background_prewarm_replaces_daemon_cleanly() {
    let mut repo = TempRepo::new("wedged_prewarm");
    repo.stop_daemon = true;
    repo.write("helper.py", "def value():\n    return 1\n");
    repo.write(
        "tests/test_helper.py",
        "import helper\n\ndef test_ok():\n    assert helper.value() == 1\n",
    );

    let r1 = repo.run(&["-n", "2", "--llm", "--python", &repo.python]);
    assert!(
        r1.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&r1.stdout),
        String::from_utf8_lossy(&r1.stderr)
    );
    let evs1 = parse_jsonl(&r1.stdout);
    let sum1 = evs1.iter().find(|e| e["t"] == "summary").unwrap();
    if sum1["backend"].as_str() != Some("pep734-subinterp") {
        return;
    }

    // Introduce a blocking import loop so idle prewarming hangs during collection.
    std::thread::sleep(Duration::from_millis(50));
    repo.write(
        "helper.py",
        "import time\nwhile True:\n    time.sleep(0.05)\n",
    );
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut running = false;
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(150));
        let st = repo.run(&["daemon", "status", "--python", &repo.python]);
        if let Ok(v) = serde_json::from_slice::<Value>(&st.stdout)
            && v["bg_prewarm_running"].as_bool() == Some(true)
        {
            running = true;
            break;
        }
    }
    assert!(running, "expected wedged background prewarm to start");

    // Restore valid code and confirm ryjin replaces the wedged daemon instead of hanging forever.
    repo.write("helper.py", "def value():\n    return 2\n");
    repo.write(
        "tests/test_helper.py",
        "import helper\n\ndef test_ok():\n    assert helper.value() == 2\n",
    );
    let r2 = repo.run(&[
        "-n",
        "2",
        "--llm",
        "--timeout",
        "10",
        "--python",
        &repo.python,
    ]);
    assert!(
        r2.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&r2.stdout),
        String::from_utf8_lossy(&r2.stderr)
    );
    let evs2 = parse_jsonl(&r2.stdout);
    let sum2 = evs2.iter().find(|e| e["t"] == "summary").unwrap();
    assert_eq!(sum2["passed"].as_u64(), Some(1));
    assert_eq!(sum2["failed"].as_u64(), Some(0));
}
