//! Integration tests for transitive I/O lane scaling, pre-fork native extension
//! prewarming, concurrent async batch execution, and direct-call fixture handling.

use ryjin::cli::RunConfig;
use ryjin::cli_flags::parse_worker_spec;
use ryjin::prefetch::compute_prewarm_cexts;
use ryjin::pure_opt::audit_and_prune_test_files;
use ryjin::runner::compute_io_worker_scaling;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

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
            "ryjin_async_io_fix_{prefix}_{}_{id}",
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

fn parse_llm_summary(stdout: &str) -> Value {
    stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|v| v.get("t").and_then(Value::as_str) == Some("summary"))
        .unwrap_or_else(|| panic!("missing --llm summary line in stdout:\n{stdout}"))
}

fn parse_pytest_counts(output: &str) -> (usize, usize, usize) {
    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut skipped = 0usize;
    for line in output.lines().rev() {
        let trimmed = line.trim();
        if !trimmed.contains(" in ") {
            continue;
        }
        if !trimmed.contains("passed")
            && !trimmed.contains("failed")
            && !trimmed.contains("error")
            && !trimmed.contains("skipped")
        {
            continue;
        }
        let parts: Vec<&str> = trimmed.split(|c: char| !c.is_alphanumeric()).collect();
        for win in parts.windows(2) {
            let Ok(n) = win[0].parse::<usize>() else {
                continue;
            };
            match win[1] {
                "passed" => passed += n,
                "failed" | "error" | "errors" => failed += n,
                "skipped" | "xfailed" | "xpassed" => skipped += n,
                _ => {}
            }
        }
        break;
    }
    (passed, failed, skipped)
}

#[test]
fn parse_worker_spec_tracks_auto_and_explicit_modes() {
    let (auto_n, is_auto) = parse_worker_spec("auto").unwrap();
    assert!(is_auto);
    assert!(auto_n >= 1);

    let (logical_n, is_logical) = parse_worker_spec("logical").unwrap();
    assert!(is_logical);
    assert!(logical_n >= 1);

    assert_eq!(parse_worker_spec("3").unwrap(), (3, false));
    assert_eq!(parse_worker_spec("0").unwrap(), (1, false));
    assert!(parse_worker_spec("-1").is_err());
    assert!(parse_worker_spec("invalid").is_err());
}

#[test]
fn transitive_io_lane_classification_and_memory_aware_scaling() {
    let repo = TempRepo::new("io_lanes");
    repo.write(
        "conftest.py",
        r#"
import pytest

@pytest.fixture
def env_dirty(monkeypatch):
    monkeypatch.setenv("RYJIN_SAMPLE", "1")
    return "dirty"
"#,
    );
    repo.write(
        "tests/helpers.py",
        r#"
import httpx

def make_mock_client():
    return httpx.ASGITransport(app=None)
"#,
    );
    repo.write(
        "tests/net_helper.py",
        r#"
import asyncio

async def wait_remote():
    await asyncio.sleep(0.05)
"#,
    );
    repo.write(
        "tests/test_hermetic_async.py",
        r#"
from tests.net_helper import wait_remote

async def test_remote_a():
    await wait_remote()
    assert True

async def test_remote_b():
    await wait_remote()
    assert True
"#,
    );
    repo.write(
        "tests/test_dirty_fixture.py",
        r#"
from tests.net_helper import wait_remote

async def test_dirty(env_dirty):
    await wait_remote()
    assert env_dirty == "dirty"
"#,
    );
    repo.write(
        "tests/test_mocked.py",
        r#"
from tests.helpers import make_mock_client

async def test_mock():
    assert make_mock_client() is not None
"#,
    );
    repo.write(
        "tests/test_coop_yield.py",
        r#"
import asyncio

async def test_yield_zero():
    await asyncio.sleep(0)
    assert True
"#,
    );
    repo.write(
        "tests/test_sync_io.py",
        r#"
import time

def test_sync_wait():
    time.sleep(0.05)
    assert True
"#,
    );

    let audit = audit_and_prune_test_files(&repo.path, &[], None, None);
    assert!(
        audit
            .hermetic_async_files
            .contains(&"tests/test_hermetic_async.py".to_string()),
        "expected hermetic async file in {:?}",
        audit.hermetic_async_files
    );
    assert!(
        !audit
            .hermetic_async_files
            .contains(&"tests/test_dirty_fixture.py".to_string()),
        "fixture using monkeypatch must exclude file from hermetic async lane: {:?}",
        audit.hermetic_async_files
    );
    assert!(
        !audit
            .hermetic_async_files
            .contains(&"tests/test_mocked.py".to_string()),
        "ASGITransport helper must exclude file from hermetic async lane: {:?}",
        audit.hermetic_async_files
    );
    assert!(
        !audit
            .hermetic_async_files
            .contains(&"tests/test_coop_yield.py".to_string()),
        "sleep(0) cooperative yield must stay out of hermetic async lane: {:?}",
        audit.hermetic_async_files
    );
    assert!(
        audit.sync_io_test_count >= 1,
        "expected sync_io_test_count >= 1, got {:?}",
        audit
    );
    assert!(
        audit.non_hermetic_async_io_test_count >= 1,
        "expected non_hermetic_async_io_test_count >= 1, got {:?}",
        audit
    );

    // Verify scaling caps cleanly on memory and preserves explicit -n.
    let mut cfg = RunConfig {
        workers: 2,
        workers_auto: true,
        ..RunConfig::default()
    };

    let mut sync_audit = audit.clone();
    sync_audit.sync_io_test_count = 16;
    sync_audit.async_io_test_count = 0;
    sync_audit.non_hermetic_async_io_test_count = 0;
    sync_audit.hermetic_async_files.clear();

    assert_eq!(
        compute_io_worker_scaling(&cfg, &sync_audit, Some(4096)),
        (8, 1)
    );
    assert_eq!(
        compute_io_worker_scaling(&cfg, &sync_audit, Some(800)),
        (3, 1)
    );

    let mut async_only = audit.clone();
    async_only.sync_io_test_count = 0;
    async_only.non_hermetic_async_io_test_count = 0;
    async_only.async_io_test_count = 20;
    async_only.hermetic_async_files = vec!["tests/test_hermetic_async.py".to_string()];
    assert_eq!(
        compute_io_worker_scaling(&cfg, &async_only, Some(4096)),
        (4, 8)
    );

    // Explicit -n 2 must never be expanded.
    cfg.workers_auto = false;
    assert_eq!(
        compute_io_worker_scaling(&cfg, &sync_audit, Some(4096)),
        (2, 1)
    );
    assert_eq!(
        compute_io_worker_scaling(&cfg, &async_only, Some(4096)),
        (2, 8)
    );

    // Pure cooperative yield stays at base cores and concurrency 1.
    cfg.workers_auto = true;
    let mut cpu_only = audit.clone();
    cpu_only.sync_io_test_count = 0;
    cpu_only.async_io_test_count = 0;
    cpu_only.non_hermetic_async_io_test_count = 0;
    cpu_only.hermetic_async_files.clear();
    assert_eq!(
        compute_io_worker_scaling(&cfg, &cpu_only, Some(4096)),
        (2, 1)
    );
}

#[test]
fn cpu_library_with_subprocess_and_minor_io_keeps_base_worker_count() {
    let repo = TempRepo::new("cpu_lib_io_guard");
    repo.write(
        "src/pkg/__init__.py",
        "from pkg.tags import platform_tags\n",
    );
    repo.write(
        "src/pkg/tags.py",
        r#"
import ssl
import subprocess
import urllib.request

def platform_tags():
    return ("py3", "none", "any", bool(ssl and subprocess and urllib.request))
"#,
    );
    let mut cpu_tests = String::from("from pkg.tags import platform_tags\n\n");
    for i in 0..20 {
        cpu_tests.push_str(&format!(
            "def test_cpu_{i}():\n    assert platform_tags()[0] == 'py3'\n\n"
        ));
    }
    repo.write("tests/test_cpu.py", &cpu_tests);
    repo.write(
        "tests/test_cli.py",
        r#"
import subprocess
import sys

def test_cli_one():
    assert subprocess.run([sys.executable, "-c", "pass"]).returncode == 0

def test_cli_two():
    assert subprocess.run([sys.executable, "-c", "print(1)"], capture_output=True).returncode == 0
"#,
    );

    let cfg = RunConfig {
        workers: 4,
        workers_auto: true,
        ..RunConfig::default()
    };
    let audit = audit_and_prune_test_files(&repo.path, &[], None, None);
    assert_eq!(audit.sync_io_test_count, 0, "{audit:?}");
    assert_eq!(audit.async_io_test_count, 0, "{audit:?}");
    assert_eq!(
        compute_io_worker_scaling(&cfg, &audit, Some(4096)),
        (4, 1),
        "{audit:?}"
    );

    // One genuine sleep test out of 23 total tests must not oversubscribe workers.
    repo.write(
        "tests/test_one_sleep.py",
        "import time\n\ndef test_sleep():\n    time.sleep(0.05)\n",
    );
    let audit2 = audit_and_prune_test_files(&repo.path, &[], None, None);
    assert_eq!(audit2.sync_io_test_count, 1, "{audit2:?}");
    assert!(audit2.classified_test_count >= 23, "{audit2:?}");
    assert_eq!(
        compute_io_worker_scaling(&cfg, &audit2, Some(4096)),
        (4, 1),
        "{audit2:?}"
    );
}

#[test]
fn concurrent_async_batch_isolates_contextvars_and_guards_modes() {
    let repo = TempRepo::new("async_batch");
    if !repo.has_module("anyio") {
        return;
    }

    let mut body = String::from(
        r#"
import asyncio
import contextvars
import pytest

_CV = contextvars.ContextVar("req_id", default="unset")

@pytest.fixture(params=["asyncio"])
def anyio_backend(request):
    return request.param
"#,
    );
    for idx in 0..16 {
        body.push_str(&format!(
            r#"
@pytest.mark.anyio
async def test_async_slot_{idx}(tmp_path):
    assert _CV.get() == "unset"
    _CV.set("slot_{idx}")
    marker = tmp_path / "id.txt"
    marker.write_text("slot_{idx}", encoding="utf-8")
    await asyncio.sleep(0.12)
    assert _CV.get() == "slot_{idx}"
    assert marker.read_text(encoding="utf-8") == "slot_{idx}"
"#
        ));
    }
    repo.write("tests/test_async_batch.py", &body);

    let t0 = Instant::now();
    let out = repo.run_ryjin(&["--cold", "--python", &repo.python, "-n", "2", "--llm"]);
    let elapsed_ms = t0.elapsed().as_millis();
    assert!(
        out.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let summary = parse_llm_summary(&String::from_utf8_lossy(&out.stdout));
    assert_eq!(summary["passed"], 16);
    assert_eq!(summary["failed"], 0);
    // Verify execution time directly via the host plan so cold interpreter boot jitter cannot flake.
    let host_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let batch_probe = format!(
        r#"
import sys
from pathlib import Path
sys.path.insert(0, {host_dir:?})
import zygote_host as zh
root = Path({root:?})
hf = ["tests/test_async_batch.py"]
plan = zh._build_session_and_plan(root, [], None, None, [], 2, hermetic_async_files=hf, async_io_concurrency=8)
assert plan["direct_cases"] == 16, plan["direct_cases"]
assert all(bool(dp and dp[10]) for dp in plan["direct_plans"]), "expected all items batch_async_safe"
res = zh._execute_plan_forked(root, plan, 2, False, hermetic_async_files=hf, async_io_concurrency=8)
assert res["passed"] == 16 and res["failed"] == 0, res
# Serial time for 16 * 0.12s is 1920ms; concurrent batching finishes well under 1100ms.
assert res["exec_ms"] < 1100.0, f"expected concurrent batch exec_ms < 1100, got {{res['exec_ms']}} (cli_ms={elapsed_ms})"
"#,
        host_dir = host_dir.to_string_lossy(),
        root = repo.path.to_string_lossy(),
    );
    let probe_out = repo.run_python(&["-c", &batch_probe]);
    assert!(
        probe_out.status.success(),
        "batch probe failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&probe_out.stdout),
        String::from_utf8_lossy(&probe_out.stderr)
    );

    // Guarded modes must still produce identical outcomes.
    let junit = repo.path.join("junit.xml");
    let junit_str = junit.to_string_lossy().to_string();
    for extra in [
        vec!["--replay-cache"],
        vec!["--cov", "--cov-context=test"],
        vec!["-x"],
        vec!["--junitxml", junit_str.as_str()],
    ] {
        let mut args = vec!["--cold", "--python", &repo.python, "-n", "2", "--llm"];
        args.extend(extra.iter().copied());
        let g_out = repo.run_ryjin(&args);
        assert!(
            g_out.status.success(),
            "guarded mode {:?} failed:\nstdout:\n{}\nstderr:\n{}",
            extra,
            String::from_utf8_lossy(&g_out.stdout),
            String::from_utf8_lossy(&g_out.stderr)
        );
        let g_sum = parse_llm_summary(&String::from_utf8_lossy(&g_out.stdout));
        assert_eq!(g_sum["passed"], 16, "mode {:?}: {g_sum}", extra);
        assert_eq!(g_sum["failed"], 0, "mode {:?}: {g_sum}", extra);
    }
    assert!(junit.is_file());

    // Item-level filterwarnings marker must trigger fallback and preserve error parity.
    repo.write(
        "tests/test_warn_ret.py",
        r#"
import asyncio
import warnings
import pytest

@pytest.fixture(params=["asyncio"])
def anyio_backend(request):
    return request.param

@pytest.mark.anyio
@pytest.mark.filterwarnings("error")
async def test_return_not_none_ignored_by_anyio():
    await asyncio.sleep(0.02)
    return 123

@pytest.mark.anyio
@pytest.mark.filterwarnings("error")
async def test_warning_becomes_error():
    await asyncio.sleep(0.02)
    warnings.warn("boom", UserWarning)
"#,
    );
    let r_warn = repo.run_ryjin(&[
        "--cold",
        "--python",
        &repo.python,
        "-n",
        "2",
        "--llm",
        "tests/test_warn_ret.py",
    ]);
    let p_warn = repo.run_python(&["-m", "pytest", "-q", "tests/test_warn_ret.py"]);
    assert_eq!(r_warn.status.code(), p_warn.status.code());
    assert!(!r_warn.status.success());
    let r_sum = parse_llm_summary(&String::from_utf8_lossy(&r_warn.stdout));
    let (p_pass, p_fail, p_skip) = parse_pytest_counts(&format!(
        "{}\n{}",
        String::from_utf8_lossy(&p_warn.stdout),
        String::from_utf8_lossy(&p_warn.stderr)
    ));
    assert_eq!(r_sum["passed"].as_u64().unwrap() as usize, p_pass);
    assert_eq!(r_sum["failed"].as_u64().unwrap() as usize, p_fail);
    assert_eq!(r_sum["skipped"].as_u64().unwrap() as usize, p_skip);
}

#[test]
fn prewarm_cexts_excludes_first_party_and_preserves_import_coverage() {
    let repo = TempRepo::new("prewarm_cexts");
    repo.write(
        "pyproject.toml",
        r#"
[project]
name = "sample-app"
version = "0.1.0"
"#,
    );
    repo.write("src/sample_app/__init__.py", "FLAG = 1\n");
    repo.write(
        "src/sample_app/models.py",
        r#"
CONSTANT = "loaded"

def make_value(x):
    if x > 0:
        return x + 1
    return 0
"#,
    );
    if repo.has_module("pydantic") {
        repo.write(
            "tests/test_models.py",
            r#"
from pydantic import BaseModel
from sample_app.models import CONSTANT, make_value

class Item(BaseModel):
    name: str

def test_one():
    assert CONSTANT == "loaded"
    assert Item(name="a").name == "a"
    assert make_value(2) == 3

def test_two():
    assert make_value(0) == 0
"#,
        );
    } else {
        repo.write(
            "tests/test_models.py",
            r#"
from sample_app.models import CONSTANT, make_value

def test_one():
    assert CONSTANT == "loaded"
    assert make_value(2) == 3

def test_two():
    assert make_value(0) == 0
"#,
        );
    }

    let cexts = compute_prewarm_cexts(&repo.path, Some(Path::new(&repo.python)));
    assert!(
        !cexts.iter().any(|m| m == "sample_app"),
        "first-party package must never be prewarmed: {cexts:?}"
    );
    if repo.has_module("pydantic") && repo.has_module("pydantic_core") {
        assert!(
            cexts.iter().any(|m| m == "pydantic_core"),
            "expected pydantic_core in prewarm_cexts: {cexts:?}"
        );
    }

    let cov_json = repo.path.join("cov.json");
    let cov_arg = format!("--cov-report=json:{}", cov_json.to_string_lossy());
    let out = repo.run_ryjin(&[
        "--cold",
        "--python",
        &repo.python,
        "-n",
        "2",
        "--cov=src/sample_app",
        &cov_arg,
        "--llm",
    ]);
    assert!(
        out.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let data: Value = serde_json::from_str(&fs::read_to_string(&cov_json).unwrap()).unwrap();
    let files = data["files"].as_object().unwrap();
    let models = files
        .iter()
        .find(|(k, _)| k.replace('\\', "/").ends_with("sample_app/models.py"))
        .map(|(_, v)| v)
        .expect("missing sample_app/models.py in coverage JSON");
    let executed: Vec<u64> = models["executed_lines"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_u64)
        .collect();
    assert!(
        executed.contains(&2),
        "top-level import line 2 must be recorded under --cold --cov: {executed:?}"
    );
}

#[cfg(unix)]
#[test]
fn prewarm_fork_cexts_records_and_skips_thread_spawning_extension() {
    let repo = TempRepo::new("threaded_cext");
    let host_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let site_dir = repo.path.with_file_name(format!(
        "{}_ext_site",
        repo.path.file_name().unwrap().to_string_lossy()
    ));
    let _ = fs::remove_dir_all(&site_dir);
    fs::create_dir_all(&site_dir).unwrap();
    fs::write(
        site_dir.join("spawns_thread_ext.py"),
        r#"
import threading, time

_stop = threading.Event()
def _bg():
    _stop.wait(0.35)

t = threading.Thread(target=_bg, daemon=True)
t.start()
time.sleep(0.02)
"#,
    )
    .unwrap();
    repo.write(
        "first_party_pkg/__init__.py",
        "raise RuntimeError('must not preimport')\n",
    );

    let script = format!(
        r#"
import json, os, sys
from pathlib import Path
sys.path.insert(0, {host_dir:?})
sys.path.insert(0, {site_dir:?})
import zygote_host as zh

root = Path({root:?})
zh._prewarm_fork_cexts(root, ["first_party_pkg", "spawns_thread_ext"])
cache_path = root / ".ryjin_cache" / "threaded_cexts_v1.json"
assert cache_path.is_file(), "expected threaded_cexts_v1.json to be created"
blocked = json.loads(cache_path.read_text(encoding="utf-8"))
assert "spawns_thread_ext" in blocked, f"unexpected blocked list: {{blocked}}"
assert "first_party_pkg" not in sys.modules, "first-party package was pre-imported"
# Second invocation skips recorded module cleanly.
del sys.modules["spawns_thread_ext"]
zh._prewarm_fork_cexts(root, ["spawns_thread_ext"])
assert "spawns_thread_ext" not in sys.modules, "recorded thread-spawning module must be skipped"
"#,
        host_dir = host_dir.to_string_lossy(),
        site_dir = site_dir.to_string_lossy(),
        root = repo.path.to_string_lossy(),
    );
    let out = repo.run_python(&["-c", &script]);
    let _ = fs::remove_dir_all(&site_dir);
    assert!(
        out.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn direct_fixtures_lifo_monkeypatch_autouse_and_async_match_pytest() {
    let repo = TempRepo::new("direct_fixtures");
    let has_anyio = repo.has_module("anyio");
    let has_pydantic = repo.has_module("pydantic");

    repo.write(
        "tests/test_lifo_and_mp.py",
        r#"
import os
import sys
import pytest

EVENTS = []
STATE = {"val": "orig"}

@pytest.fixture(autouse=True)
def auto_sync():
    EVENTS.append("auto_setup")
    yield
    EVENTS.append("auto_teardown")

@pytest.fixture
def fix_a():
    EVENTS.append("setup_a")
    yield "a"
    EVENTS.append("teardown_a")

@pytest.fixture
def fix_b(fix_a):
    EVENTS.append("setup_b")
    yield f"{fix_a}+b"
    EVENTS.append("teardown_b")

@pytest.fixture
def fix_c(fix_b):
    EVENTS.append("setup_c")
    yield f"{fix_b}+c"
    EVENTS.append("teardown_c")

def test_lifo_order_part1(fix_c):
    EVENTS.clear()
    EVENTS.append("call_1")
    assert fix_c == "a+b+c"

def test_lifo_order_part2():
    assert EVENTS == [
        "call_1",
        "teardown_c",
        "teardown_b",
        "teardown_a",
        "auto_teardown",
        "auto_setup",
    ]

def test_monkeypatch_apply(monkeypatch, tmp_path):
    monkeypatch.setattr(STATE, "val", "patched") if hasattr(STATE, "val") else monkeypatch.setitem(STATE, "val", "patched")
    monkeypatch.setenv("RYJIN_MP_ENV", "on")
    monkeypatch.syspath_prepend(str(tmp_path))
    assert STATE["val"] == "patched"
    assert os.environ["RYJIN_MP_ENV"] == "on"
    assert str(tmp_path) in sys.path

def test_monkeypatch_restored():
    assert STATE["val"] == "orig"
    assert "RYJIN_MP_ENV" not in os.environ
"#,
    );

    repo.write(
        "tests/test_teardown_errors.py",
        r#"
import pytest

LOG = []

@pytest.fixture
def base_fix():
    LOG.append("base_setup")
    yield "base"
    LOG.append("base_teardown")

@pytest.fixture
def failing_setup(base_fix):
    raise RuntimeError("boom in setup")

@pytest.fixture
def teardown_err():
    yield "ok"
    raise RuntimeError("boom in teardown")

@pytest.fixture
def double_yield():
    yield 1
    yield 2

def test_mid_setup_failure(failing_setup):
    assert False

def test_after_mid_setup_unwind():
    assert LOG == ["base_setup", "base_teardown"]

def test_call_pass_teardown_fail(teardown_err):
    assert teardown_err == "ok"

def test_call_fail_teardown_fail(teardown_err):
    assert False, "call failed"

def test_double_yield(double_yield):
    assert double_yield == 1
"#,
    );

    if has_anyio {
        repo.write(
            "tests/test_async_fixtures.py",
            r#"
import asyncio
import pytest

ASYNC_LOG = []

@pytest.fixture(params=["asyncio"])
def anyio_backend(request):
    return request.param

@pytest.fixture
async def async_val():
    await asyncio.sleep(0)
    return 41

@pytest.fixture
async def async_gen(async_val):
    ASYNC_LOG.append("agen_setup")
    await asyncio.sleep(0)
    yield async_val + 1
    await asyncio.sleep(0)
    ASYNC_LOG.append("agen_teardown")

@pytest.mark.anyio
async def test_async_fixture_value(async_gen):
    ASYNC_LOG.append("acall")
    assert async_gen == 42

@pytest.mark.anyio
async def test_async_fixture_unwound():
    assert ASYNC_LOG == ["agen_setup", "acall", "agen_teardown"]
"#,
        );
    }

    if has_pydantic {
        repo.write(
            "tests/test_pydantic_fixtures.py",
            r#"
import pytest
from pydantic import BaseModel

class User(BaseModel):
    name: str
    age: int

@pytest.fixture
def user_data():
    yield {"name": "ada", "age": 36}

def test_user_model(user_data, monkeypatch):
    monkeypatch.setenv("APP_USER", user_data["name"])
    u = User(**user_data)
    assert u.name == "ada"
    assert u.age == 36
"#,
        );
    }

    // Verify all files stay on the direct-call fast path when no custom hooks exist.
    let host_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let check_plan = format!(
        r#"
import sys
from pathlib import Path
sys.path.insert(0, {host_dir:?})
import zygote_host as zh
root = Path({root:?})
plan = zh._build_session_and_plan(root, ["tests/test_lifo_and_mp.py"], None, None, [], 1)
assert not plan["collection_failed"], plan.get("collect_failures")
assert plan["direct_cases"] == len(plan["all_items"]), f"expected all items direct: {{plan['direct_cases']}} / {{len(plan['all_items'])}}"
"#,
        host_dir = host_dir.to_string_lossy(),
        root = repo.path.to_string_lossy(),
    );
    let plan_out = repo.run_python(&["-c", &check_plan]);
    assert!(
        plan_out.status.success(),
        "direct plan check failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&plan_out.stdout),
        String::from_utf8_lossy(&plan_out.stderr)
    );

    // Compare ryjin (-n 1 so stateful module globals match single-process pytest) against pytest.
    let r_out = repo.run_ryjin(&["--cold", "--python", &repo.python, "-n", "1", "--llm"]);
    let p_out = repo.run_python(&["-m", "pytest", "-q"]);
    assert_eq!(
        r_out.status.code(),
        p_out.status.code(),
        "exit code mismatch:\nryjin stdout:\n{}\nryjin stderr:\n{}\npytest stdout:\n{}\npytest stderr:\n{}",
        String::from_utf8_lossy(&r_out.stdout),
        String::from_utf8_lossy(&r_out.stderr),
        String::from_utf8_lossy(&p_out.stdout),
        String::from_utf8_lossy(&p_out.stderr)
    );
    let r_sum = parse_llm_summary(&String::from_utf8_lossy(&r_out.stdout));
    let (p_pass, p_fail, p_skip) = parse_pytest_counts(&format!(
        "{}\n{}",
        String::from_utf8_lossy(&p_out.stdout),
        String::from_utf8_lossy(&p_out.stderr)
    ));
    assert_eq!(
        r_sum["passed"].as_u64().unwrap() as usize,
        p_pass,
        "passed mismatch: ryjin={r_sum}, pytest=({p_pass},{p_fail},{p_skip})\npytest:\n{}",
        String::from_utf8_lossy(&p_out.stdout)
    );
    assert_eq!(
        r_sum["failed"].as_u64().unwrap() as usize,
        p_fail,
        "failed mismatch: ryjin={r_sum}, pytest=({p_pass},{p_fail},{p_skip})\nryjin:\n{}\npytest:\n{}",
        String::from_utf8_lossy(&r_out.stdout),
        String::from_utf8_lossy(&p_out.stdout)
    );
    assert_eq!(
        r_sum["skipped"].as_u64().unwrap() as usize,
        p_skip,
        "skipped mismatch: ryjin={r_sum}, pytest=({p_pass},{p_fail},{p_skip})"
    );
}

#[cfg(unix)]
#[test]
fn default_subprocess_children_preserve_all_17_cpython_invariants() {
    let repo = TempRepo::new("child_17");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"cpkg\"\nversion = \"0\"\nscripts.cpkg = \"cpkg.main:main\"\n[tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
    );
    repo.write("src/cpkg/__init__.py", "");
    repo.write("src/cpkg/heavy.py", "VALUE = 1\n");
    repo.write(
        "src/cpkg/main.py",
        "import warnings\nimport cpkg.heavy  # noqa: F401\n\ndef main():\n    warnings.warn('old', DeprecationWarning, stacklevel=1)\n",
    );
    repo.write(
        "tests/test_child.py",
        r#"
import os
import resource
import signal
import subprocess
import sys

ENV = {**os.environ, "PYTHONPATH": "src"}

def child(code, *flags, env=ENV, **kwargs):
    return subprocess.run([sys.executable, *flags, "-c", code], capture_output=True, text=True, env=env, check=False, **kwargs)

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
    code = "import threading,time\nthreading.Thread(target=lambda: (time.sleep(0.2), print('done', flush=True))).start()"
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

    let out = repo.run_ryjin(&[
        "--cold",
        "--no-subproc-zygote",
        "--python",
        &repo.python,
        "-n",
        "1",
        "--llm",
        "tests",
    ]);
    assert!(
        out.status.success(),
        "real-subprocess execution (--no-subproc-zygote) must pass all 17 child invariants:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let summary = parse_llm_summary(&String::from_utf8_lossy(&out.stdout));
    assert_eq!(summary["passed"], 17);
    assert_eq!(summary["failed"], 0);

    // Also verify default fork-server preserves Python-level child invariants
    // (excluding C-init-fixed hash seed, ppid, orig_argv, umask, and preloaded project scripts).
    let out_z = repo.run_ryjin(&[
        "--cold",
        "--python",
        &repo.python,
        "-n",
        "1",
        "-k",
        "not hash_seed and not fresh_seed and not parent_is_the_test_process and not command_line_of_the_interpreter and not umask_is_inherited and not package_is_not_loaded",
        "--llm",
        "tests",
    ]);
    assert!(
        out_z.status.success(),
        "default fork-server subset failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out_z.stdout),
        String::from_utf8_lossy(&out_z.stderr)
    );
    let sum_z = parse_llm_summary(&String::from_utf8_lossy(&out_z.stdout));
    assert_eq!(sum_z["passed"], 11);
    assert_eq!(sum_z["failed"], 0);
}

#[cfg(unix)]
#[test]
fn subproc_zygote_custom_pythonpath_runs_sitecustomize_seam_hook_on_deps_layer() {
    let repo = TempRepo::new("sz_sitecustomize");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"mypkg\"\nversion = \"0.1.0\"\nscripts.mypkg = \"mypkg:greet\"\n[tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
    );
    repo.write("src/mypkg/__init__.py", "def greet():\n    return 'real'\n");
    repo.write(
        "tests/checks/child/sitecustomize.py",
        r#"
import importlib.abc
import os
import sys

if os.environ.get("MYPKG_SEAM_ACTIVE") == "1":
    class _SeamFinder(importlib.abc.MetaPathFinder):
        def find_spec(self, fullname, path, target=None):
            if fullname == "mypkg":
                os.environ["MYPKG_SEAM_FIRED"] = "yes"
            return None

    sys.meta_path.insert(0, _SeamFinder())
"#,
    );
    repo.write(
        "tests/test_seam.py",
        r#"
import os, subprocess, sys
from pathlib import Path

def test_external_pythonpath_hits_deps_and_fires_sitecustomize():
    root = Path(__file__).resolve().parents[1]
    env = {
        **os.environ,
        "MYPKG_SEAM_ACTIVE": "1",
        "PYTHONPATH": os.pathsep.join([str(root / "tests" / "checks" / "child"), str(root / "src")]),
    }
    code = (
        "import os, mypkg; "
        "assert mypkg.greet() == 'real'; "
        "print(os.environ.get('MYPKG_SEAM_FIRED', 'no'))"
    )
    p = subprocess.Popen(
        [sys.executable, "-c", code],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        env=env,
    )
    out, err = p.communicate()
    assert p.returncode == 0, err
    assert getattr(p, "_zygote_mode", False) is True, "expected fork-server deps layer hit"
    assert out.strip() == "yes", f"sitecustomize seam hook did not fire: {out!r} {err!r}"
"#,
    );
    let out = repo.run_ryjin(&[
        "--cold",
        "--python",
        &repo.python,
        "-n",
        "1",
        "--llm",
        "tests",
    ]);
    assert!(
        out.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let sum = parse_llm_summary(&String::from_utf8_lossy(&out.stdout));
    assert_eq!(sum["passed"], 1);
    assert_eq!(sum["failed"], 0);
}

#[cfg(unix)]
#[test]
fn subproc_zygote_handles_hashseed_zero_warnings_bytecode_and_dash_e() {
    let repo = TempRepo::new("sz_env_hs0");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"envdemo\"\nversion = \"0.1.0\"\n[tool.pytest.ini_options]\ntestpaths = [\"tests\"]\n",
    );
    repo.write(
        "tests/test_env_flags.py",
        r#"
import os, subprocess, sys
from pathlib import Path

def test_hashseed_zero_matches_cpython_on_fork_server():
    from ryjin._subproc_zygote import _ORIG_POPEN

    env = {**os.environ, "PYTHONHASHSEED": "0"}
    ref_p = _ORIG_POPEN(
        [sys.executable, "-c", "print(hash('ryjin_det_check'))"],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        env=env,
    )
    ref_out, ref_err = ref_p.communicate()
    assert ref_p.returncode == 0, ref_err
    assert getattr(ref_p, "_zygote_mode", False) is False
    p = subprocess.Popen(
        [sys.executable, "-c", "print(hash('ryjin_det_check'))"],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        env=env,
    )
    out, err = p.communicate()
    assert p.returncode == 0, err
    assert getattr(p, "_zygote_mode", False) is True, "expected deps_hs0 fork-server hit"
    assert out == ref_out

    p2 = subprocess.Popen(
        [sys.executable, "-c", "print(hash('ryjin_det_check'))"],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        env=env,
    )
    out2, err2 = p2.communicate()
    assert p2.returncode == 0, err2
    assert getattr(p2, "_zygote_mode", False) is True
    assert out2 == ref_out

def test_pythonwarnings_and_dash_w_on_fork_server():
    code = "import warnings; warnings.warn('boom', UserWarning)"
    p_ign = subprocess.Popen(
        [sys.executable, "-c", code],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        env={**os.environ, "PYTHONWARNINGS": "ignore"},
    )
    _, err_ign = p_ign.communicate()
    assert p_ign.returncode == 0
    assert getattr(p_ign, "_zygote_mode", False) is True
    assert err_ign == "", f"expected suppressed warning, got {err_ign!r}"

    p_err = subprocess.Popen(
        [sys.executable, "-W", "error", "-c", code],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        env={**os.environ, "PYTHONWARNINGS": "ignore"},
    )
    _, err_err = p_err.communicate()
    assert p_err.returncode != 0
    assert getattr(p_err, "_zygote_mode", False) is True
    assert "UserWarning: boom" in err_err

def test_dont_write_bytecode_env_on_fork_server(tmp_path):
    mod = tmp_path / "fresh_bc_mod.py"
    mod.write_text("X = 1\n", encoding="utf-8")
    p = subprocess.Popen(
        [
            sys.executable,
            "-c",
            "import sys, fresh_bc_mod; assert sys.dont_write_bytecode is True; assert fresh_bc_mod.X == 1",
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        env={
            **os.environ,
            "PYTHONDONTWRITEBYTECODE": "1",
            "PYTHONPATH": str(tmp_path),
        },
    )
    _, err = p.communicate()
    assert p.returncode == 0, err
    assert getattr(p, "_zygote_mode", False) is True
    assert not (tmp_path / "__pycache__").exists()

def test_dash_e_ignores_python_env_vars_on_fork_server(tmp_path):
    (tmp_path / "only_via_pp.py").write_text("VALUE = 1\n", encoding="utf-8")
    code = (
        "import importlib.util, sys, warnings; "
        "assert sys.dont_write_bytecode is False; "
        "assert importlib.util.find_spec('only_via_pp') is None; "
        "warnings.warn('allowed', UserWarning)"
    )
    p = subprocess.Popen(
        [sys.executable, "-E", "-c", code],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        env={
            **os.environ,
            "PYTHONPATH": str(tmp_path),
            "PYTHONWARNINGS": "error",
            "PYTHONDONTWRITEBYTECODE": "1",
        },
    )
    _, err = p.communicate()
    assert p.returncode == 0, err
    assert getattr(p, "_zygote_mode", False) is True
"#,
    );
    let out = repo.run_ryjin(&[
        "--cold",
        "--python",
        &repo.python,
        "-n",
        "1",
        "--llm",
        "tests",
    ]);
    assert!(
        out.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let sum = parse_llm_summary(&String::from_utf8_lossy(&out.stdout));
    assert_eq!(sum["passed"], 4);
    assert_eq!(sum["failed"], 0);
}

#[test]
fn lpt_front_loads_large_indivisible_xdist_group_and_subprocess_suites() {
    let repo = TempRepo::new("lpt_front_load");
    let host_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    repo.write(
        "tests/test_compare_subproc.py",
        "import subprocess\ndef test_sp():\n    assert subprocess is not None\n",
    );
    repo.write("tests/test_light.py", "def test_l():\n    assert True\n");
    repo.write("tests/test_weighted.py", "def test_w():\n    assert True\n");
    repo.write(
        "scripts/ci_shard_weights.json",
        r#"{"files": {"tests/test_weighted.py": 900.0}}"#,
    );

    let script = format!(
        r#"
import sys
from pathlib import Path
sys.path.insert(0, {host_dir:?})
import zygote_host as zh

root = Path({root:?})
stateful = list(range(200))
subproc = list(range(200, 220))
weighted = list(range(220, 240))
light = list(range(240, 500))
item_paths = (
    ["tests/test_legacy.py"] * 200
    + ["tests/test_compare_subproc.py"] * 20
    + ["tests/test_weighted.py"] * 20
    + ["tests/test_light.py"] * 260
)
file_counts = {{
    "tests/test_legacy.py": 200,
    "tests/test_compare_subproc.py": 20,
    "tests/test_weighted.py": 20,
    "tests/test_light.py": 260,
}}
units, _ = zh._partition_fine_lpt_units(
    root=root,
    item_paths_rel=item_paths,
    file_counts=file_counts,
    item_is_async=[False] * 500,
    locked_rel_set=set(),
    stateful_buckets_list=[stateful],
    stateless_cls_list=[],
    free_by_file_list=[subproc, weighted, light],
    sym_units=[],
    w_eff=6,
    dominant_thresh=16,
)
assert units[0] == ("std", stateful), f"expected 200-item xdist_group at units[0], got {{len(units[0][1])}}"
sub_chunks = [u[1] for u in units if all(item_paths[i] == "tests/test_compare_subproc.py" for i in u[1])]
assert sub_chunks and all(1 <= len(c) <= 4 for c in sub_chunks), f"bad subproc chunk sizes: {{[len(c) for c in sub_chunks]}}"
first_sub = next(i for i, u in enumerate(units) if u[1][0] in subproc)
first_w = next(i for i, u in enumerate(units) if u[1][0] in weighted)
first_l = next(i for i, u in enumerate(units) if u[1][0] in light)
assert first_w < first_sub < first_l, f"unexpected order: w={{first_w}}, sub={{first_sub}}, light={{first_l}}"
assert not (root / ".ryjin_cache" / "durations_v1.json").exists(), "ci_shard_weights.json must be read-only"
"#,
        host_dir = host_dir.to_string_lossy(),
        root = repo.path.to_string_lossy(),
    );
    let out = repo.run_python(&["-c", &script]);
    assert!(
        out.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn direct_async_sync_fixture_usefixtures_order_teardown_skip_and_sys_exit() {
    let repo = TempRepo::new("parity_edge_cases");
    let has_anyio = repo.has_module("anyio");
    repo.write(
        "tests/test_edges.py",
        &format!(
            r#"
import asyncio
import sys
import pytest

ORDER = []

@pytest.fixture
def a():
    ORDER.append("a")
    return 1

@pytest.fixture
def b():
    ORDER.append("b")
    return 2

@pytest.mark.usefixtures("b")
def test_ab(a, b):
    assert ORDER == ["b", "a"]
    assert (a, b) == (1, 2)

@pytest.fixture
def sk_td():
    yield "ok"
    pytest.skip("td skip")

@pytest.fixture
def xf_td():
    yield "ok"
    pytest.xfail("td xfail")

def test_td_skip(sk_td):
    assert sk_td == "ok"

def test_td_xfail(xf_td):
    assert xf_td == "ok"

def test_calls_sys_exit():
    sys.exit(2)

def test_after_sys_exit():
    assert 2 + 2 == 4
{}
"#,
            if has_anyio {
                r#"
@pytest.fixture(params=["asyncio"])
def anyio_backend(request):
    return request.param

@pytest.fixture
def sync_uses_asyncio_run():
    async def _compute():
        await asyncio.sleep(0.01)
        return 42
    return asyncio.run(_compute())

@pytest.mark.anyio
async def test_async_with_sync_asyncio_run_fixture(sync_uses_asyncio_run):
    await asyncio.sleep(0.01)
    assert sync_uses_asyncio_run == 42
"#
            } else {
                ""
            }
        ),
    );

    let r_out = repo.run_ryjin(&[
        "--cold",
        "--python",
        &repo.python,
        "-n",
        "1",
        "--llm",
        "tests/test_edges.py",
    ]);
    let p_out = repo.run_python(&["-m", "pytest", "-q", "tests/test_edges.py"]);
    assert_eq!(
        r_out.status.code(),
        p_out.status.code(),
        "ryjin:\n{}\npytest:\n{}",
        String::from_utf8_lossy(&r_out.stdout),
        String::from_utf8_lossy(&p_out.stdout)
    );
    let r_sum = parse_llm_summary(&String::from_utf8_lossy(&r_out.stdout));
    let expected_passed = if has_anyio { 5 } else { 4 };
    assert_eq!(r_sum["passed"], expected_passed, "summary: {r_sum}");
    assert_eq!(r_sum["failed"], 1, "summary: {r_sum}");
    assert_eq!(r_sum["skipped"], 2, "summary: {r_sum}");
}

#[test]
fn mock_patch_excluded_batch_hits_isolated_and_diamond_dag_is_fast() {
    let repo = TempRepo::new("lanes_and_dag");
    repo.write(
        "tests/test_mock_patch.py",
        r#"
import asyncio
from unittest.mock import patch

def helper():
    return -1

async def test_patched_a():
    with patch(f"{__name__}.helper", return_value=1):
        await asyncio.sleep(0.02)
        assert helper() == 1
"#,
    );
    let mut dag_py = String::from("import pytest\n\n");
    for i in 0..35usize {
        if i == 0 {
            dag_py.push_str("@pytest.fixture\ndef f0():\n    return 1\n\n");
        } else {
            let deps: Vec<String> = (0..i).map(|j| format!("f{j}")).collect();
            dag_py.push_str(&format!(
                "@pytest.fixture\ndef f{i}({}):\n    return 1\n\n",
                deps.join(", ")
            ));
        }
    }
    dag_py.push_str("def test_dag(f34):\n    assert f34 == 1\n");
    repo.write("tests/test_diamond_dag.py", &dag_py);

    let t0 = Instant::now();
    let audit = audit_and_prune_test_files(&repo.path, &[], None, None);
    let elapsed_ms = t0.elapsed().as_millis();
    assert!(
        !audit
            .hermetic_async_files
            .contains(&"tests/test_mock_patch.py".to_string()),
        "unittest.mock.patch must exclude file from hermetic_async_files: {:?}",
        audit.hermetic_async_files
    );
    assert!(
        elapsed_ms < 500,
        "35-node dense fixture DAG classification took {elapsed_ms}ms (expected < 500ms)"
    );

    if repo.has_module("anyio") {
        repo.write("pkg/__init__.py", "");
        repo.write(
            "pkg/real.py",
            "def boom():\n    raise ValueError('from pkg')\n",
        );
        repo.write(
            "tests/test_slot_hits.py",
            r#"
import asyncio
import pytest
from pkg.real import boom

@pytest.fixture(params=["asyncio"])
def anyio_backend(request):
    return request.param

@pytest.mark.anyio
async def test_hits_project():
    await asyncio.sleep(0.01)
    boom()

@pytest.mark.anyio
async def test_no_project_hit():
    await asyncio.sleep(0.02)
    assert False
"#,
        );
        let host_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let probe = format!(
            r#"
import sys
from pathlib import Path
sys.path.insert(0, {host_dir:?})
import zygote_host as zh
root = Path({root:?})
hf = ["tests/test_slot_hits.py"]
plan = zh._build_session_and_plan(root, ["tests/test_slot_hits.py"], None, None, [], 2, hermetic_async_files=hf, async_io_concurrency=4)
res = zh._execute_plan_forked(root, plan, 2, False, llm=True, hermetic_async_files=hf, async_io_concurrency=4)
by_name = {{f["node_id"].split("::")[-1].split("[")[0]: f["hit_project_code"] for f in res["failures"]}}
assert by_name == {{"test_hits_project": True, "test_no_project_hit": False}}, by_name
"#,
            host_dir = host_dir.to_string_lossy(),
            root = repo.path.to_string_lossy(),
        );
        let out = repo.run_python(&["-c", &probe]);
        assert!(
            out.status.success(),
            "slot hit probe failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[cfg(unix)]
#[test]
fn subproc_fork_server_shadow_dash_e_bytecode_argv_and_sigint_parity() {
    let repo = TempRepo::new("sz_parity_edges");
    repo.write(
        "tests/test_sz_edges.py",
        r#"
import os
import signal
import subprocess
import sys

def test_external_pythonpath_shadowing_json_falls_back(tmp_path):
    (tmp_path / "json.py").write_text("SHADOW_MARKER = 'from_override'\n", encoding="utf-8")
    p = subprocess.Popen(
        [sys.executable, "-c", "import json; print(json.SHADOW_MARKER)"],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        env={**os.environ, "PYTHONPATH": str(tmp_path)},
    )
    out, err = p.communicate()
    assert p.returncode == 0, err
    assert getattr(p, "_zygote_mode", False) is False
    assert out.strip() == "from_override"

def test_dash_e_under_pythonoptimize_hits_deps_e():
    code = (
        "import sys; "
        "assert sys.flags.ignore_environment == 1; "
        "assert sys.flags.optimize == 0; "
        "assert __debug__ is True"
    )
    p = subprocess.Popen(
        [sys.executable, "-E", "-c", code],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        env={**os.environ, "PYTHONOPTIMIZE": "1"},
    )
    _, err = p.communicate()
    assert p.returncode == 0, err
    assert getattr(p, "_zygote_mode", False) is True

def test_dont_write_bytecode_flag_matches_cpython(tmp_path):
    p = subprocess.Popen(
        [sys.executable, "-c", "import sys; print(sys.dont_write_bytecode, sys.flags.dont_write_bytecode)"],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        env={**os.environ, "PYTHONDONTWRITEBYTECODE": "1", "PYTHONPATH": str(tmp_path)},
    )
    out, err = p.communicate()
    assert p.returncode == 0, err
    assert getattr(p, "_zygote_mode", False) is True
    assert out.strip() == "True 1"

def test_sitecustomize_sees_child_argv(tmp_path):
    (tmp_path / "sitecustomize.py").write_text(
        "import os, sys; open(os.environ['ARGV_OUT'], 'w', encoding='utf-8').write(sys.argv[0])\n",
        encoding="utf-8",
    )
    out_file = tmp_path / "argv0.txt"
    p = subprocess.Popen(
        [sys.executable, "-c", "pass"],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        env={**os.environ, "PYTHONPATH": str(tmp_path), "ARGV_OUT": str(out_file)},
    )
    _, err = p.communicate()
    assert p.returncode == 0, err
    assert getattr(p, "_zygote_mode", False) is True
    assert out_file.read_text(encoding="utf-8") == "-c"

def test_unhandled_sigint_preserves_negative_signal_returncode():
    p = subprocess.Popen(
        [sys.executable, "-c", "import os, signal; os.kill(os.getpid(), signal.SIGINT)"],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    p.communicate()
    assert getattr(p, "_zygote_mode", False) is True
    assert p.returncode == -signal.SIGINT

def test_bytes_cwd_on_fork_server(tmp_path):
    (tmp_path / "child_cwd.py").write_text("import os; print(os.getcwd())\n", encoding="utf-8")
    p = subprocess.Popen(
        [sys.executable, "child_cwd.py"],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        cwd=os.fsencode(str(tmp_path)),
    )
    out, err = p.communicate()
    assert p.returncode == 0, err
    assert getattr(p, "_zygote_mode", False) is True
    assert os.path.realpath(out.strip()) == os.path.realpath(str(tmp_path))
"#,
    );
    let out = repo.run_ryjin(&[
        "--cold",
        "--python",
        &repo.python,
        "-n",
        "1",
        "--llm",
        "tests/test_sz_edges.py",
    ]);
    assert!(
        out.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let sum = parse_llm_summary(&String::from_utf8_lossy(&out.stdout));
    assert_eq!(sum["passed"], 6);
    assert_eq!(sum["failed"], 0);
}

#[cfg(unix)]
#[test]
fn subproc_zygote_bypasses_non_isolated_sys_modules_startup_probes() {
    let repo = TempRepo::new("sz_sys_modules_probe");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"mypkg\"\nversion = \"0.1.0\"\nscripts.mypkg = \"mypkg:main\"\n[tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
    );
    repo.write(
        "src/mypkg/__init__.py",
        "import importlib.metadata\nVAL = 42\ndef main():\n    return importlib.metadata\n",
    );
    repo.write(
        "src/child_mod.py",
        "def hit():\n    x = 1 + 2\n    return x\n",
    );
    repo.write(
        "tests/test_probes.py",
        r#"
import json
import os
import subprocess
import sys

ENV = {**os.environ, "PYTHONPATH": "src"}

def test_non_isolated_sys_modules_probe_bypasses_fork_server():
    p = subprocess.Popen(
        [
            sys.executable,
            "-c",
            "import json, sys; print(json.dumps({'pkg': 'mypkg' in sys.modules, 'meta': 'importlib.metadata' in sys.modules}))",
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        env=ENV,
    )
    out, err = p.communicate()
    assert p.returncode == 0, err
    assert getattr(p, "_zygote_mode", False) is False
    assert json.loads(out) == {"meta": False, "pkg": False}

def test_alias_spellings_of_sys_modules_probe_bypass_fork_server():
    for code in (
        "import json; from sys import modules; print(json.dumps({'pkg': 'mypkg' in modules, 'meta': 'importlib.metadata' in modules}))",
        "import json, sys as s; print(json.dumps({'pkg': 'mypkg' in s.modules, 'meta': 'importlib.metadata' in s.modules}))",
        "import json, sys; m = getattr(sys, 'modules'); print(json.dumps({'pkg': 'mypkg' in m, 'meta': 'importlib.metadata' in m}))",
    ):
        p = subprocess.Popen(
            [sys.executable, "-c", code],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            env=ENV,
        )
        out, err = p.communicate()
        assert p.returncode == 0, err
        assert getattr(p, "_zygote_mode", False) is False
        assert json.loads(out) == {"meta": False, "pkg": False}

def test_isolated_sys_modules_probe_stays_on_fork_server():
    p = subprocess.Popen(
        [sys.executable, "-I", "-c", "import sys; print('mypkg' in sys.modules)"],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        env=ENV,
    )
    out, err = p.communicate()
    assert p.returncode == 0, err
    assert getattr(p, "_zygote_mode", False) is True
    assert out.strip() == "False"

def test_ordinary_non_isolated_command_uses_fork_server():
    p = subprocess.Popen(
        [sys.executable, "-c", "import mypkg; print(mypkg.VAL)"],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        env=ENV,
    )
    out, err = p.communicate()
    assert p.returncode == 0, err
    assert getattr(p, "_zygote_mode", False) is True
    assert out.strip() == "42"

def test_dash_e_sys_modules_probe_preserves_coverage():
    p = subprocess.Popen(
        [
            sys.executable,
            "-E",
            "-c",
            "import sys; sys.path.insert(0, 'src'); import child_mod; assert child_mod.hit() == 3; print('mypkg' in sys.modules)",
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        env=ENV,
    )
    out, err = p.communicate()
    assert p.returncode == 0, err
    assert out.strip() == "False"
"#,
    );
    let cov_json = repo.path.join("cov.json");
    let out = repo.run_ryjin(&[
        "--cold",
        "--python",
        &repo.python,
        "-n",
        "1",
        "--cov=child_mod",
        "--cov-report",
        &format!("json:{}", cov_json.display()),
        "--llm",
        "tests/test_probes.py",
    ]);
    assert!(
        out.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let sum = parse_llm_summary(&String::from_utf8_lossy(&out.stdout));
    assert_eq!(sum["passed"], 5);
    assert_eq!(sum["failed"], 0);
    let cov_data: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&cov_json).unwrap()).unwrap();
    let child_key = cov_data["files"]
        .as_object()
        .unwrap()
        .keys()
        .find(|k| k.ends_with("child_mod.py"))
        .expect("child_mod.py must appear in coverage JSON");
    let executed = cov_data["files"][child_key]["executed_lines"]
        .as_array()
        .unwrap();
    assert!(
        executed.iter().any(|v| v.as_i64() == Some(2)),
        "expected line 2 of child_mod.py to be covered under -E: {executed:?}"
    );
}

#[cfg(unix)]
#[test]
fn gc_state_preserved_across_collection_and_fork() {
    let repo = TempRepo::new("gc_soundness");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"gcpkg\"\nversion = \"0.1.0\"\n[tool.pytest.ini_options]\ntestpaths = [\"tests\"]\n",
    );
    repo.write(
        "tests/test_gc.py",
        r#"
import gc
import weakref

class Node:
    pass

IMPORT_GC_ENABLED = gc.isenabled()
PRE_FORK_NODE = Node()

def test_gc_enabled_and_unfrozen():
    assert IMPORT_GC_ENABLED is True
    assert gc.isenabled() is True
    assert gc.get_freeze_count() == 0
    assert any(obj is PRE_FORK_NODE for obj in gc.get_objects())

def test_cycle_with_pre_fork_object_is_collected():
    global PRE_FORK_NODE
    holder = Node()
    PRE_FORK_NODE.other = holder
    holder.other = PRE_FORK_NODE
    collected = []
    ref = weakref.ref(holder, lambda _: collected.append(True))
    PRE_FORK_NODE = None
    del holder
    gc.collect()
    assert ref() is None
    assert collected == [True]
"#,
    );
    let out = repo.run_ryjin(&[
        "--cold",
        "--python",
        &repo.python,
        "-n",
        "2",
        "--llm",
        "tests/test_gc.py",
    ]);
    assert!(
        out.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let sum = parse_llm_summary(&String::from_utf8_lossy(&out.stdout));
    assert_eq!(sum["passed"], 2);
    assert_eq!(sum["failed"], 0);
}

#[cfg(unix)]
#[test]
fn warm_lpt_preserves_order_for_in_place_module_dict_and_list_mutations() {
    let repo = TempRepo::new("mod_state_order");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"ordpkg\"\nversion = \"0.1.0\"\n[tool.pytest.ini_options]\ntestpaths = [\"tests\"]\n",
    );
    repo.write(
        "tests/test_order.py",
        r#"
import time

state = {"k": "init"}
errors = []

def test_first_checks_init():
    assert state["k"] == "init"
    state["k"] = "done"

def test_second_slow_mutates():
    time.sleep(0.06)
    state["k"] = "done"
    errors.append(1)
    assert errors == [1]
    errors.clear()
"#,
    );
    for run_idx in 0..3 {
        let out = repo.run_ryjin(&[
            "--warm",
            "--python",
            &repo.python,
            "-n",
            "2",
            "--llm",
            "tests/test_order.py",
        ]);
        assert!(
            out.status.success(),
            "warm run {run_idx} failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let sum = parse_llm_summary(&String::from_utf8_lossy(&out.stdout));
        assert_eq!(sum["passed"], 2, "warm run {run_idx}");
        assert_eq!(sum["failed"], 0, "warm run {run_idx}");
    }
}
