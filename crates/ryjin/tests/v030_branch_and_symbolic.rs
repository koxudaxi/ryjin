//! Integration tests for legacy `BRANCH` monitoring saturation, explicit `pytest-timeout`
//! direct-call preservation, and symbolic `@pytest.mark.parametrize` `ids=` / `id=` support.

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
        let path =
            std::env::temp_dir().join(format!("ryjin_v050_{prefix}_{}_{id}", std::process::id()));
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
        Self { path, python }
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

    fn run_env(&self, args: &[&str], envs: &[(&str, &str)]) -> std::process::Output {
        let mut cmd = Command::new(Self::bin());
        cmd.arg("--root")
            .arg(&self.path)
            .args(args)
            .stdin(Stdio::null());
        for (k, v) in envs {
            cmd.env(k, v);
        }
        cmd.output().expect("failed to run ryjin")
    }

    fn has_module(&self, mod_name: &str) -> bool {
        Command::new(&self.python)
            .args([
                "-c",
                &format!(
                    "import importlib.util, sys; sys.exit(0 if importlib.util.find_spec({mod_name:?}) else 1)"
                ),
            ])
            .status()
            .is_ok_and(|s| s.success())
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn parse_jsonl(bytes: &[u8]) -> Vec<Value> {
    String::from_utf8_lossy(bytes)
        .lines()
        .filter_map(|ln| serde_json::from_str::<Value>(ln).ok())
        .collect()
}

fn zygote_host_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src/zygote_host.py")
}

#[test]
fn legacy_branch_monitoring_disables_after_both_directions_with_exact_arcs() {
    let repo = TempRepo::new("legacy_branch");
    repo.write("pyproject.toml", "[tool.pytest.ini_options]\n");
    repo.write("pkg/__init__.py", "");
    repo.write(
        "pkg/hot.py",
        r#"def step(x: int) -> int:
    if x % 2 == 0:
        return 1
    else:
        return 2
"#,
    );
    repo.write(
        "pkg/mod.py",
        r#"def classify(n: int) -> int:
    total = 0
    for i in range(n):
        if i % 2 == 0:
            total += 1
        else:
            total += 2
        if i == -1:
            total += 100
    return total
"#,
    );
    repo.write(
        "tests/test_inproc.py",
        r#"from pkg.mod import classify


def test_inproc_branches():
    assert classify(20000) == 30000
"#,
    );
    repo.write(
        "tests/test_subproc.py",
        r#"import subprocess
import sys


def test_subproc_branches():
    proc = subprocess.run(
        [sys.executable, "-c", "from pkg.mod import classify; assert classify(20000) == 30000"],
        check=True,
        capture_output=True,
        text=True,
    )
    assert proc.returncode == 0
"#,
    );

    // Direct controller check: verify legacy BRANCH saturates after both directions fire
    // while keeping exact arc parity across two-way, one-way, and loop branches.
    let probe = Command::new(&repo.python)
        .args([
            "-c",
            r#"import importlib.util, os, sys
zh_path, root = sys.argv[1], sys.argv[2]
sys.path.insert(0, root)
spec = importlib.util.spec_from_file_location("ryjin_zh_probe", zh_path)
zh = importlib.util.module_from_spec(spec)
spec.loader.exec_module(zh)
from pkg.hot import step
from pkg.mod import classify

def run_mode(force_legacy: bool, fn):
    if force_legacy:
        os.environ["RYJIN_FORCE_LEGACY_BRANCH"] = "1"
    else:
        os.environ.pop("RYJIN_FORCE_LEGACY_BRANCH", None)
    cov_hits = {}
    branch_arcs = {}
    ctrl = zh._ScopedCoverageController(
        root_real=root,
        cov_sources=["pkg"],
        enable_cov=True,
        track_dyn_reach=False,
        active_test_rel=[""],
        cov_hits=cov_hits,
        dyn_reach={},
        cov_branch=True,
        branch_arcs=branch_arcs,
    )
    assert ctrl.install() is True
    try:
        fn()
    finally:
        ctrl.uninstall()
    return ctrl._used_branch_split, ctrl.branch_cb_calls, branch_arcs, cov_hits

def run_hot():
    total = 0
    for i in range(20000):
        total += step(i)
    assert total == 30000

used_split, _, split_arcs, split_hits = run_mode(False, run_hot)
used_legacy_split, legacy_calls, legacy_arcs, legacy_hits = run_mode(True, run_hot)
assert used_split is True, "expected split branch mode by default on Python 3.14+"
assert used_legacy_split is False, "expected RYJIN_FORCE_LEGACY_BRANCH=1 to select legacy BRANCH"
assert legacy_calls < 60, f"expected two-way legacy BRANCH to saturate quickly, got {legacy_calls}"
assert legacy_arcs == split_arcs, f"hot arc mismatch: legacy={legacy_arcs} split={split_arcs}"
assert legacy_hits == split_hits, f"hot line mismatch: legacy={legacy_hits} split={split_hits}"

_, _, cls_split_arcs, cls_split_hits = run_mode(False, lambda: classify(20000))
_, _, cls_legacy_arcs, cls_legacy_hits = run_mode(True, lambda: classify(20000))
assert cls_legacy_arcs == cls_split_arcs, f"classify arc mismatch: legacy={cls_legacy_arcs} split={cls_split_arcs}"
assert cls_legacy_hits == cls_split_hits, f"classify line mismatch: legacy={cls_legacy_hits} split={cls_split_hits}"
"#,
            &zygote_host_path().to_string_lossy(),
            &repo.path.to_string_lossy(),
        ])
        .output()
        .unwrap();
    assert!(
        probe.status.success(),
        "controller probe failed: stdout={} stderr={}",
        String::from_utf8_lossy(&probe.stdout),
        String::from_utf8_lossy(&probe.stderr)
    );

    // End-to-end in-process and subprocess coverage parity against split mode.
    for (label, test_file) in [
        ("inproc", "tests/test_inproc.py"),
        ("subproc", "tests/test_subproc.py"),
    ] {
        let split_json = format!("cov_{label}_split.json");
        let legacy_json = format!("cov_{label}_legacy.json");
        let split_out = repo.run_env(
            &[
                "--cold",
                "-n",
                "1",
                "--cov=pkg",
                "--cov-branch",
                &format!("--cov-report=json:{split_json}"),
                "--python",
                &repo.python,
                test_file,
            ],
            &[("RYJIN_FORCE_LEGACY_BRANCH", "0")],
        );
        assert!(
            split_out.status.success(),
            "split {label} failed: stdout={} stderr={}",
            String::from_utf8_lossy(&split_out.stdout),
            String::from_utf8_lossy(&split_out.stderr)
        );
        let legacy_out = repo.run_env(
            &[
                "--cold",
                "-n",
                "1",
                "--cov=pkg",
                "--cov-branch",
                &format!("--cov-report=json:{legacy_json}"),
                "--python",
                &repo.python,
                test_file,
            ],
            &[("RYJIN_FORCE_LEGACY_BRANCH", "1")],
        );
        assert!(
            legacy_out.status.success(),
            "legacy {label} failed: stdout={} stderr={}",
            String::from_utf8_lossy(&legacy_out.stdout),
            String::from_utf8_lossy(&legacy_out.stderr)
        );

        let split_doc: Value =
            serde_json::from_str(&fs::read_to_string(repo.path.join(&split_json)).unwrap())
                .unwrap();
        let legacy_doc: Value =
            serde_json::from_str(&fs::read_to_string(repo.path.join(&legacy_json)).unwrap())
                .unwrap();
        let s_mod = &split_doc["files"]["pkg/mod.py"];
        let l_mod = &legacy_doc["files"]["pkg/mod.py"];
        assert_eq!(
            l_mod["executed_branches"], s_mod["executed_branches"],
            "{label} executed_branches mismatch: legacy={l_mod} split={s_mod}"
        );
        assert_eq!(
            l_mod["missing_branches"], s_mod["missing_branches"],
            "{label} missing_branches mismatch: legacy={l_mod} split={s_mod}"
        );
        assert_eq!(
            l_mod["summary"]["covered_branches"], s_mod["summary"]["covered_branches"],
            "{label} covered_branches mismatch: legacy={l_mod} split={s_mod}"
        );
        assert_eq!(
            l_mod["summary"]["missing_branches"], s_mod["summary"]["missing_branches"],
            "{label} missing_branches summary mismatch: legacy={l_mod} split={s_mod}"
        );

        if repo.has_module("coverage") {
            let cov_json = format!("cov_{label}_oracle.json");
            let cov_db = repo.path.join(format!(".coverage.{label}.oracle"));
            let cov_run = Command::new(&repo.python)
                .args([
                    "-m",
                    "coverage",
                    "run",
                    "--branch",
                    "--source=pkg",
                    "-m",
                    "pytest",
                    "-q",
                    test_file,
                ])
                .current_dir(&repo.path)
                .env("COVERAGE_FILE", &cov_db)
                .output()
                .unwrap();
            assert!(
                cov_run.status.success(),
                "coverage.py run failed for {label}: stdout={} stderr={}",
                String::from_utf8_lossy(&cov_run.stdout),
                String::from_utf8_lossy(&cov_run.stderr)
            );
            let cov_exp = Command::new(&repo.python)
                .args(["-m", "coverage", "json", "-o", &cov_json])
                .current_dir(&repo.path)
                .env("COVERAGE_FILE", &cov_db)
                .output()
                .unwrap();
            assert!(cov_exp.status.success());
            let oracle_doc: Value =
                serde_json::from_str(&fs::read_to_string(repo.path.join(&cov_json)).unwrap())
                    .unwrap();
            let o_mod = &oracle_doc["files"]["pkg/mod.py"];
            // Subprocess coverage runs outside coverage.py's single-process tracer unless configured.
            if label == "inproc" {
                assert_eq!(
                    l_mod["executed_branches"], o_mod["executed_branches"],
                    "legacy inproc executed_branches != coverage.py: legacy={l_mod} oracle={o_mod}"
                );
                assert_eq!(
                    l_mod["missing_branches"], o_mod["missing_branches"],
                    "legacy inproc missing_branches != coverage.py: legacy={l_mod} oracle={o_mod}"
                );
            }
        }
    }
}

#[test]
fn explicit_pytest_timeout_plugin_keeps_direct_call_and_enforces_timeout() {
    let repo = TempRepo::new("pytest_timeout");
    if !repo.has_module("pytest_timeout") {
        eprintln!("skipping: pytest_timeout not installed in {}", repo.python);
        return;
    }

    repo.write(
        "pyproject.toml",
        "[tool.pytest.ini_options]\ntimeout = 30\n",
    );
    repo.write(
        "test_direct_timeout.py",
        r#"import time
import pytest


def test_fast_pass():
    assert 1 + 1 == 2


@pytest.mark.timeout(0.08)
def test_marker_times_out():
    time.sleep(2.0)
"#,
    );

    // Verify direct-call fast path remains active with `-p pytest_timeout` and `timeout = 30`.
    let probe = Command::new(&repo.python)
        .args([
            "-c",
            r#"import importlib.util, os, pathlib, sys, types
zh_path, root = sys.argv[1], sys.argv[2]
spec = importlib.util.spec_from_file_location("ryjin_zh_probe", zh_path)
zh = importlib.util.module_from_spec(spec)
spec.loader.exec_module(zh)

def _mk_cfg(session_timeout="", cancel_custom=False):
    class _Impl:
        function = types.SimpleNamespace(__module__="custom_timeout_ext" if cancel_custom else "pytest_timeout")
    class _H:
        def __init__(self, impls):
            self._impls = impls
        def get_hookimpls(self):
            return self._impls
    class _Hooks:
        pytest_timeout_set_timer = _H([])
        pytest_timeout_cancel_timer = _H([_Impl()] if cancel_custom else [])
    class _Cfg:
        hook = _Hooks()
        option = types.SimpleNamespace(session_timeout=None)
        def getini(self, name):
            if name == "session_timeout":
                return session_timeout
            raise KeyError(name)
    return _Cfg()

assert zh._has_blocking_pytest_timeout_feature(_mk_cfg()) is False
assert zh._has_blocking_pytest_timeout_feature(_mk_cfg(session_timeout="10")) is True
assert zh._has_blocking_pytest_timeout_feature(_mk_cfg(cancel_custom=True)) is True

old_cwd = os.getcwd()
os.chdir(root)
try:
    plan = zh._build_session_and_plan(
        pathlib.Path(root),
        ["test_direct_timeout.py"],
        None,
        None,
        [],
        1,
        plugins=["pytest_timeout"],
    )
    assert plan["direct_cases"] > 0, f"expected direct_cases > 0, got {plan['direct_cases']}"
finally:
    os.chdir(old_cwd)
"#,
            &zygote_host_path().to_string_lossy(),
            &repo.path.to_string_lossy(),
        ])
        .output()
        .unwrap();
    assert!(
        probe.status.success(),
        "timeout probe failed: stdout={} stderr={}",
        String::from_utf8_lossy(&probe.stdout),
        String::from_utf8_lossy(&probe.stderr)
    );

    // End-to-end: fast test passes and marked hanging test times out without double-timer conflict.
    let marker_out = repo.run_env(
        &[
            "--cold",
            "-n",
            "1",
            "--llm",
            "-p",
            "pytest_timeout",
            "--python",
            &repo.python,
            "test_direct_timeout.py",
        ],
        &[],
    );
    assert!(
        !marker_out.status.success(),
        "expected marker timeout run to fail"
    );
    let marker_evs = parse_jsonl(&marker_out.stdout);
    let marker_doc = marker_evs
        .iter()
        .find(|e| e["t"] == "summary")
        .unwrap_or_else(|| {
            panic!(
                "missing summary event: stdout={} stderr={}",
                String::from_utf8_lossy(&marker_out.stdout),
                String::from_utf8_lossy(&marker_out.stderr)
            )
        });
    assert_eq!(marker_doc["passed"].as_u64(), Some(1), "{marker_doc}");
    assert_eq!(marker_doc["failed"].as_u64(), Some(1), "{marker_doc}");
    let marker_fail = marker_evs
        .iter()
        .find(|e| e["t"] == "fail")
        .unwrap_or_else(|| panic!("missing fail event: {marker_evs:?}"));
    let marker_fail_txt = marker_fail.to_string();
    assert!(
        marker_fail_txt.to_lowercase().contains("timeout"),
        "expected timeout failure message, got: {marker_fail_txt}"
    );

    // Global `timeout = 0.08` in pytest.ini interrupts a hanging parametrized test.
    let param_repo = TempRepo::new("pytest_timeout_param");
    param_repo.write("pytest.ini", "[pytest]\ntimeout = 0.08\n");
    param_repo.write(
        "test_param_timeout.py",
        r#"import time
import pytest


@pytest.mark.parametrize("x", [1, 2])
def test_param_hangs(x):
    if x == 2:
        time.sleep(2.0)
    assert x in (1, 2)
"#,
    );
    let param_out = param_repo.run_env(
        &[
            "--cold",
            "-n",
            "1",
            "--llm",
            "-p",
            "pytest_timeout",
            "--python",
            &param_repo.python,
            "test_param_timeout.py",
        ],
        &[],
    );
    assert!(
        !param_out.status.success(),
        "expected global parametrized timeout run to fail"
    );
    let param_evs = parse_jsonl(&param_out.stdout);
    let param_doc = param_evs
        .iter()
        .find(|e| e["t"] == "summary")
        .unwrap_or_else(|| {
            panic!(
                "missing summary event: stdout={} stderr={}",
                String::from_utf8_lossy(&param_out.stdout),
                String::from_utf8_lossy(&param_out.stderr)
            )
        });
    assert_eq!(param_doc["passed"].as_u64(), Some(1), "{param_doc}");
    assert_eq!(param_doc["failed"].as_u64(), Some(1), "{param_doc}");
    let param_fail = param_evs
        .iter()
        .find(|e| e["t"] == "fail")
        .unwrap_or_else(|| panic!("missing fail event: {param_evs:?}"));
    let param_fail_txt = param_fail.to_string();
    assert!(
        param_fail_txt.to_lowercase().contains("timeout"),
        "expected timeout failure for parametrized item, got: {param_fail_txt}"
    );
}

fn parse_junit_testcases(xml_text: &str, python: &str) -> Vec<(String, String)> {
    let out = Command::new(python)
        .args([
            "-c",
            r#"import json, sys, xml.etree.ElementTree as ET
root = ET.fromstring(sys.stdin.read())
cases = sorted(
    (tc.attrib.get("classname", ""), tc.attrib.get("name", ""))
    for tc in root.iter("testcase")
)
print(json.dumps(cases))
"#,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            use std::io::Write;
            child.stdin.take().unwrap().write_all(xml_text.as_bytes())?;
            child.wait_with_output()
        })
        .unwrap();
    assert!(
        out.status.success(),
        "xml parse failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn symbolic_parametrize_supports_ids_list_callable_and_pytest_param_id() {
    let repo = TempRepo::new("symbolic_ids");
    repo.write("pyproject.toml", "[tool.pytest.ini_options]\n");
    repo.write(
        "test_ids.py",
        r#"import pytest


@pytest.mark.parametrize("x", [10, 20, 30], ids=["alpha", "beta", "alpha"])
def test_dup_ids_list(x):
    assert x in (10, 20, 30)


@pytest.mark.parametrize("x", [1, 2, 3], ids=lambda v: f"val_{v}")
def test_ids_callable(x):
    assert x > 0


@pytest.mark.parametrize(
    "x",
    [pytest.param(1, id="custom"), pytest.param(2), 3],
    ids=["one", "two", "three"],
)
@pytest.mark.parametrize("y", ["a", "b"], ids=["left", "right"])
def test_cartesian_and_param_id(x, y):
    assert x in (1, 2, 3)
    assert y in ("a", "b")


@pytest.mark.parametrize("x", [1, 2, 3], ids=(f"g{i}" for i in range(3)))
def test_generator_ids_fallback(x):
    assert x in (1, 2, 3)
"#,
    );

    // Ensure non-fallback `ids=` / `pytest.param(..., id=...)` tests use symbolic groups.
    let probe = Command::new(&repo.python)
        .args([
            "-c",
            r#"import importlib.util, os, pathlib, sys
zh_path, root = sys.argv[1], sys.argv[2]
spec = importlib.util.spec_from_file_location("ryjin_zh_probe", zh_path)
zh = importlib.util.module_from_spec(spec)
spec.loader.exec_module(zh)
old_cwd = os.getcwd()
os.chdir(root)
try:
    plan = zh._build_session_and_plan(
        pathlib.Path(root),
        ["test_ids.py"],
        None,
        None,
        [],
        1,
    )
    sym_cls = plan["SymbolicParamAxisGroup"]
    sym_names = [it.name for it in plan["all_items"] if isinstance(it, sym_cls)]
    assert any(n.startswith("test_dup_ids_list[sym_") for n in sym_names), sym_names
    assert any(n.startswith("test_ids_callable[sym_") for n in sym_names), sym_names
    assert any(n.startswith("test_cartesian_and_param_id[sym_") for n in sym_names), sym_names
    assert not any(n.startswith("test_generator_ids_fallback[sym_") for n in sym_names), sym_names
finally:
    os.chdir(old_cwd)
"#,
            &zygote_host_path().to_string_lossy(),
            &repo.path.to_string_lossy(),
        ])
        .output()
        .unwrap();
    assert!(
        probe.status.success(),
        "symbolic ids probe failed: stdout={} stderr={}",
        String::from_utf8_lossy(&probe.stdout),
        String::from_utf8_lossy(&probe.stderr)
    );

    let ryjin_xml = repo.path.join("ryjin.xml");
    let pytest_xml = repo.path.join("pytest.xml");
    let ryjin_out = repo.run_env(
        &[
            "--cold",
            "-n",
            "1",
            "--junitxml",
            ryjin_xml.to_str().unwrap(),
            "--python",
            &repo.python,
            "test_ids.py",
        ],
        &[],
    );
    assert!(
        ryjin_out.status.success(),
        "ryjin failed: stdout={} stderr={}",
        String::from_utf8_lossy(&ryjin_out.stdout),
        String::from_utf8_lossy(&ryjin_out.stderr)
    );

    let pytest_out = Command::new(&repo.python)
        .args([
            "-m",
            "pytest",
            "-q",
            &format!("--junitxml={}", pytest_xml.to_str().unwrap()),
            "test_ids.py",
        ])
        .current_dir(&repo.path)
        .output()
        .unwrap();
    assert!(
        pytest_out.status.success(),
        "pytest failed: stdout={} stderr={}",
        String::from_utf8_lossy(&pytest_out.stdout),
        String::from_utf8_lossy(&pytest_out.stderr)
    );

    let ryjin_cases = parse_junit_testcases(&fs::read_to_string(&ryjin_xml).unwrap(), &repo.python);
    let pytest_cases =
        parse_junit_testcases(&fs::read_to_string(&pytest_xml).unwrap(), &repo.python);
    assert_eq!(ryjin_cases, pytest_cases);
    assert_eq!(ryjin_cases.len(), 15);

    // Mismatched `ids` length must fail collection just like pytest.
    let bad_repo = TempRepo::new("symbolic_ids_mismatch");
    bad_repo.write("pyproject.toml", "[tool.pytest.ini_options]\n");
    bad_repo.write(
        "test_bad_ids.py",
        r#"import pytest


@pytest.mark.parametrize("x", [1, 2], ids=["only_one"])
def test_bad(x):
    assert x in (1, 2)
"#,
    );
    let bad_ryjin = bad_repo.run_env(
        &[
            "--cold",
            "-n",
            "1",
            "--python",
            &bad_repo.python,
            "test_bad_ids.py",
        ],
        &[],
    );
    let bad_pytest = Command::new(&bad_repo.python)
        .args(["-m", "pytest", "-q", "test_bad_ids.py"])
        .current_dir(&bad_repo.path)
        .output()
        .unwrap();
    assert!(!bad_ryjin.status.success());
    assert!(!bad_pytest.status.success());
}

#[test]
fn nested_conftest_custom_timeout_hook_disables_direct_call_after_collection() {
    let repo = TempRepo::new("nested_timeout_hook");
    repo.write("pyproject.toml", "[tool.pytest.ini_options]\ntimeout = 5\n");
    repo.write(
        "conftest.py",
        r#"import types
import pytest


class TimeoutHooks:
    @pytest.hookspec(firstresult=True)
    def pytest_timeout_set_timer(self, item, settings):
        pass

    @pytest.hookspec(firstresult=True)
    def pytest_timeout_cancel_timer(self, item):
        pass


def pytest_addhooks(pluginmanager):
    pluginmanager.add_hookspecs(TimeoutHooks)


mod = types.ModuleType("pytest_timeout")


@pytest.hookimpl(hookwrapper=True)
def pytest_runtest_protocol(item, nextitem):
    yield


pytest_runtest_protocol.__module__ = "pytest_timeout"
mod.pytest_runtest_protocol = pytest_runtest_protocol


def pytest_configure(config):
    if not config.pluginmanager.hasplugin("timeout"):
        config.pluginmanager.register(mod, "timeout")
"#,
    );
    repo.write(
        "tests/sub/test_plain.py",
        r#"def test_plain():
    assert 1 + 1 == 2
"#,
    );

    let run_probe = |with_nested: bool| {
        if with_nested {
            repo.write(
                "tests/sub/conftest.py",
                "def pytest_timeout_set_timer(item, settings):\n    return True\n",
            );
        }
        let out = Command::new(&repo.python)
            .args([
                "-c",
                r#"import importlib.util, os, pathlib, sys
zh_path, root = sys.argv[1], sys.argv[2]
spec = importlib.util.spec_from_file_location("ryjin_zh_probe", zh_path)
zh = importlib.util.module_from_spec(spec)
spec.loader.exec_module(zh)
old_cwd = os.getcwd()
os.chdir(root)
try:
    plan = zh._build_session_and_plan(
        pathlib.Path(root),
        ["tests/sub/test_plain.py"],
        None,
        None,
        [],
        1,
    )
    print(plan["direct_cases"])
finally:
    os.chdir(old_cwd)
"#,
                &zygote_host_path().to_string_lossy(),
                &repo.path.to_string_lossy(),
            ])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "nested timeout hook probe failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse::<usize>()
            .expect("expected numeric direct_cases output")
    };

    assert_eq!(
        run_probe(false),
        1,
        "expected direct call without nested pytest_timeout_set_timer hook"
    );
    assert_eq!(
        run_probe(true),
        0,
        "expected nested conftest pytest_timeout_set_timer hook to disable direct call after collection"
    );
}

#[test]
fn symbolic_callable_ids_run_once_on_fallback_and_class_marks() {
    let repo = TempRepo::new("callable_ids_once");
    repo.write("pyproject.toml", "[tool.pytest.ini_options]\n");
    repo.write(
        "test_callable_once.py",
        r#"import itertools
import pytest

_counter = itertools.count()
_finite = iter(["only0", "only1"])
_cls_counter = itertools.count()


@pytest.mark.parametrize("x", [1, 2], ids=lambda _: f"id{next(_counter)}")
def test_with_tmp(x, tmp_path):
    assert x in (1, 2)
    assert tmp_path.exists()


@pytest.mark.parametrize("x", [1, 2], ids=lambda _: next(_finite))
def test_finite_with_tmp(x, tmp_path):
    assert x in (1, 2)
    assert tmp_path.exists()


@pytest.mark.parametrize("x", [1, 2], ids=lambda _: f"cls{next(_cls_counter)}")
class TestSharedCallableIds:
    def test_sym(self, x):
        assert x in (1, 2)

    def test_fallback(self, x, tmp_path):
        assert x in (1, 2)
        assert tmp_path.exists()
"#,
    );

    let ryjin_xml = repo.path.join("ryjin.xml");
    let pytest_xml = repo.path.join("pytest.xml");
    let ryjin_out = repo.run_env(
        &[
            "--cold",
            "-n",
            "1",
            "--junitxml",
            ryjin_xml.to_str().unwrap(),
            "--python",
            &repo.python,
            "test_callable_once.py",
        ],
        &[],
    );
    assert!(
        ryjin_out.status.success(),
        "ryjin failed: stdout={} stderr={}",
        String::from_utf8_lossy(&ryjin_out.stdout),
        String::from_utf8_lossy(&ryjin_out.stderr)
    );

    let pytest_out = Command::new(&repo.python)
        .args([
            "-m",
            "pytest",
            "-q",
            &format!("--junitxml={}", pytest_xml.to_str().unwrap()),
            "test_callable_once.py",
        ])
        .current_dir(&repo.path)
        .output()
        .unwrap();
    assert!(
        pytest_out.status.success(),
        "pytest failed: stdout={} stderr={}",
        String::from_utf8_lossy(&pytest_out.stdout),
        String::from_utf8_lossy(&pytest_out.stderr)
    );

    let ryjin_cases = parse_junit_testcases(&fs::read_to_string(&ryjin_xml).unwrap(), &repo.python);
    let pytest_cases =
        parse_junit_testcases(&fs::read_to_string(&pytest_xml).unwrap(), &repo.python);
    assert_eq!(ryjin_cases, pytest_cases);
    assert_eq!(ryjin_cases.len(), 8);
}
