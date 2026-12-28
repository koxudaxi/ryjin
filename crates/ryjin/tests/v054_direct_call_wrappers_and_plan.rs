//! Integration tests for wrapper-aware and logreport-aware direct-call execution,
//! built-in tmp_path_factory/pytestconfig and read-only request fixture compilation,
//! Hypothesis coexistence on the direct-call fast path, planning subproc_files/coalescing,
//! and bytecode fallthrough step-table branch coverage parity.

use serde_json::{Value, json};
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
            "ryjin_v054_dc_{prefix}_{}_{id}",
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
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn run_cold_host_rpc(repo: &TempRepo, req: &Value, extra_env: &[(&str, &str)]) -> Value {
    let host_py = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/zygote_host.py");
    let resp_path = repo.path.join(".ryjin_rpc_resp.json");
    let _ = fs::remove_file(&resp_path);
    let mut cmd = Command::new(&repo.python);
    cmd.arg(&host_py)
        .arg("--cold")
        .arg(&repo.path)
        .arg(&resp_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().expect("failed to spawn zygote_host --cold");
    {
        use std::io::Write;
        let stdin = child.stdin.as_mut().unwrap();
        stdin
            .write_all(serde_json::to_string(req).unwrap().as_bytes())
            .unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert!(
        resp_path.is_file(),
        "cold host did not write resp: status={} stderr={}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    let raw = fs::read_to_string(&resp_path).unwrap();
    let _ = fs::remove_file(&resp_path);
    serde_json::from_str(&raw).unwrap()
}

fn has_module(python: &str, module: &str) -> bool {
    Command::new(python)
        .args(["-c", &format!("import {module}")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[cfg(unix)]
#[test]
fn direct_call_protocol_and_call_wrappers_pass_fail_and_throw() {
    let repo = TempRepo::new("wrappers");
    repo.write(
        "conftest.py",
        r#"
import os
import pytest

def _append(item, line):
    p = os.path.join(str(item.config.rootpath), "events.log")
    with open(p, "a", encoding="utf-8") as fh:
        fh.write(line + "\n")

@pytest.hookimpl(wrapper=True)
def pytest_runtest_protocol(item, nextitem):
    _append(item, f"proto_enter:{item.name}")
    res = yield
    _append(item, f"proto_exit:{item.name}")
    if item.name == "test_proto_post_yield_fail":
        pytest.fail("protocol post-yield violation", pytrace=False)
    return res

@pytest.hookimpl(wrapper=True)
def pytest_runtest_call(item):
    _append(item, f"call_enter:{item.name}")
    res = yield
    _append(item, f"call_post_yield:{item.name}")
    if item.name == "test_call_post_yield_fail":
        pytest.fail("ledger check_exact mismatch", pytrace=False)
    return res
"#,
    );
    repo.write(
        "tests/test_wrap.py",
        r#"
import os
from pathlib import Path

def test_pass_direct(tmp_path):
    assert tmp_path.is_dir()

def test_call_post_yield_fail():
    assert 1 + 1 == 2

def test_body_raises_skips_post_yield():
    raise AssertionError("body boom")

def test_proto_post_yield_fail():
    assert True
"#,
    );

    let resp = run_cold_host_rpc(
        &repo,
        &json!({
            "cmd": "run",
            "targets": ["tests/test_wrap.py"],
            "workers": 1,
            "backend": "fork",
            "emit_test_cases": true,
            "disable_plugin_autoload": true,
        }),
        &[("PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1")],
    );

    assert_eq!(resp["ok"].as_bool(), Some(true), "resp={resp}");
    assert_eq!(
        resp["direct_cases"].as_u64(),
        Some(4),
        "all 4 tests must stay on direct-call path with wrapper hooks: {resp}"
    );
    assert_eq!(resp["passed"].as_u64(), Some(1), "resp={resp}");
    assert_eq!(resp["failed"].as_u64(), Some(3), "resp={resp}");

    let events = fs::read_to_string(repo.path.join("events.log")).unwrap();
    let lines: Vec<&str> = events.lines().collect();

    assert!(
        lines.contains(&"proto_enter:test_pass_direct"),
        "events={events}"
    );
    assert!(
        lines.contains(&"call_enter:test_pass_direct"),
        "events={events}"
    );
    assert!(
        lines.contains(&"call_post_yield:test_pass_direct"),
        "events={events}"
    );
    assert!(
        lines.contains(&"proto_exit:test_pass_direct"),
        "events={events}"
    );

    assert!(
        lines.contains(&"call_post_yield:test_call_post_yield_fail"),
        "post-yield call wrapper must execute when test body returns: {events}"
    );
    assert!(
        !lines.contains(&"call_post_yield:test_body_raises_skips_post_yield"),
        "gen.throw must skip post-yield assertion when test body raises: {events}"
    );
    assert!(
        lines.contains(&"proto_exit:test_body_raises_skips_post_yield"),
        "outer protocol wrapper still completes after body failure: {events}"
    );

    let failures = resp["failures"].as_array().unwrap();
    assert_eq!(failures.len(), 3, "failures={failures:?}");
    let fail_call_post = failures
        .iter()
        .find(|f| {
            f["node_id"]
                .as_str()
                .unwrap_or("")
                .ends_with("test_call_post_yield_fail")
        })
        .expect("missing post-yield call failure");
    assert_eq!(fail_call_post["stage"].as_str(), Some("call"));
    assert!(
        fail_call_post["longrepr"]
            .as_str()
            .unwrap_or("")
            .contains("ledger check_exact mismatch"),
        "unexpected longrepr: {fail_call_post}"
    );

    let fail_body = failures
        .iter()
        .find(|f| {
            f["node_id"]
                .as_str()
                .unwrap_or("")
                .ends_with("test_body_raises_skips_post_yield")
        })
        .expect("missing body failure");
    assert!(
        fail_body["longrepr"]
            .as_str()
            .unwrap_or("")
            .contains("body boom"),
        "unexpected body longrepr: {fail_body}"
    );

    let fail_proto = failures
        .iter()
        .find(|f| {
            f["node_id"]
                .as_str()
                .unwrap_or("")
                .ends_with("test_proto_post_yield_fail")
        })
        .expect("missing protocol post-yield failure");
    assert!(
        fail_proto["longrepr"]
            .as_str()
            .unwrap_or("")
            .contains("protocol post-yield violation"),
        "unexpected proto longrepr: {fail_proto}"
    );

    let test_cases = resp["test_cases"].as_array().unwrap();
    assert_eq!(test_cases.len(), 4, "test_cases={test_cases:?}");
    for failed_name in [
        "test_call_post_yield_fail",
        "test_body_raises_skips_post_yield",
        "test_proto_post_yield_fail",
    ] {
        let tc = test_cases
            .iter()
            .find(|c| c["name"].as_str() == Some(failed_name))
            .unwrap_or_else(|| panic!("missing test_case {failed_name}"));
        assert_eq!(
            tc["status"].as_str(),
            Some("failed"),
            "expected failed status in test_cases for {failed_name}: {tc}"
        );
    }
}

#[cfg(unix)]
#[test]
fn direct_call_plain_logreport_runs_and_wrapper_logreport_falls_back() {
    let repo = TempRepo::new("logreport_plain");
    repo.write(
        "conftest.py",
        r#"
import json
import os
import pytest

def _rec(path, entry):
    with open(path, "a", encoding="utf-8") as fh:
        fh.write(json.dumps(entry) + "\n")

@pytest.hookimpl(wrapper=True)
def pytest_runtest_protocol(item, nextitem):
    p = os.path.join(str(item.config.rootpath), "reports.jsonl")
    _rec(p, {"ev": "proto_enter", "nodeid": item.nodeid})
    res = yield
    _rec(p, {"ev": "proto_exit", "nodeid": item.nodeid})
    return res

def pytest_runtest_logreport(report):
    p = os.path.join(os.getcwd(), "reports.jsonl")
    entry = {
        "ev": "logreport",
        "nodeid": report.nodeid,
        "when": report.when,
        "outcome": report.outcome,
    }
    if hasattr(report, "wasxfail"):
        entry["wasxfail"] = report.wasxfail
    _rec(p, entry)
"#,
    );
    repo.write(
        "tests/test_lr.py",
        r#"
import pytest

def test_ok():
    assert 2 + 2 == 4

def test_runtime_xfail():
    pytest.xfail("known upstream quirk")
"#,
    );

    let resp = run_cold_host_rpc(
        &repo,
        &json!({
            "cmd": "run",
            "targets": ["tests/test_lr.py"],
            "workers": 1,
            "backend": "fork",
            "disable_plugin_autoload": true,
        }),
        &[("PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1")],
    );
    assert_eq!(resp["ok"].as_bool(), Some(true), "resp={resp}");
    assert_eq!(
        resp["direct_cases"].as_u64(),
        Some(2),
        "plain logreport must keep direct_cases > 0: {resp}"
    );
    assert_eq!(resp["passed"].as_u64(), Some(1), "resp={resp}");
    assert_eq!(resp["skipped"].as_u64(), Some(1), "resp={resp}");

    let raw = fs::read_to_string(repo.path.join("reports.jsonl")).unwrap();
    let entries: Vec<Value> = raw
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();

    let ok_evs: Vec<String> = entries
        .iter()
        .filter(|e| e["nodeid"].as_str().unwrap_or("").ends_with("test_ok"))
        .map(|e| {
            if e["ev"] == "logreport" {
                format!(
                    "{}:{}",
                    e["when"].as_str().unwrap(),
                    e["outcome"].as_str().unwrap()
                )
            } else {
                e["ev"].as_str().unwrap().to_string()
            }
        })
        .collect();
    assert_eq!(
        ok_evs,
        vec![
            "proto_enter",
            "setup:passed",
            "call:passed",
            "teardown:passed",
            "proto_exit",
        ],
        "logreport must fire inside protocol wrapper in setup/call/teardown order: {entries:?}"
    );

    let xf_call = entries
        .iter()
        .find(|e| {
            e["ev"] == "logreport"
                && e["nodeid"]
                    .as_str()
                    .unwrap_or("")
                    .ends_with("test_runtime_xfail")
                && e["when"] == "call"
        })
        .expect("missing xfailed call logreport");
    assert_eq!(xf_call["outcome"].as_str(), Some("skipped"));
    assert_eq!(xf_call["wasxfail"].as_str(), Some("known upstream quirk"));

    // A wrapper=True logreport hook MUST fall back to standard protocol (direct_cases == 0).
    let wrap_repo = TempRepo::new("logreport_wrapper_fallback");
    wrap_repo.write(
        "conftest.py",
        r#"
import pytest

@pytest.hookimpl(wrapper=True)
def pytest_runtest_logreport(report):
    return (yield)
"#,
    );
    wrap_repo.write("tests/test_fb.py", "def test_plain():\n    assert True\n");
    let fb_resp = run_cold_host_rpc(
        &wrap_repo,
        &json!({
            "cmd": "run",
            "targets": ["tests/test_fb.py"],
            "workers": 1,
            "backend": "fork",
            "disable_plugin_autoload": true,
        }),
        &[("PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1")],
    );
    assert_eq!(fb_resp["ok"].as_bool(), Some(true), "fb_resp={fb_resp}");
    assert_eq!(fb_resp["passed"].as_u64(), Some(1), "fb_resp={fb_resp}");
    assert_eq!(
        fb_resp["direct_cases"].as_u64(),
        Some(0),
        "wrapper=True pytest_runtest_logreport must disable direct-call: {fb_resp}"
    );
}

#[cfg(unix)]
#[test]
fn direct_call_builtin_tmp_path_factory_pytestconfig_and_readonly_request() {
    let repo = TempRepo::new("fixtures_ro_request");
    repo.write(
        "pytest.ini",
        "[pytest]\nmarkers =\n    custom_tag(val): test marker\n",
    );
    repo.write(
        "conftest.py",
        r#"
import pytest

@pytest.fixture
def tag_from_request(request):
    mark = request.node.get_closest_marker("custom_tag")
    val = mark.args[0] if mark is not None else "none"
    return (
        val,
        request.fixturename,
        request.scope,
        request.config is not None,
        request.session is not None,
        request.path.name,
    )

@pytest.fixture
def mocker_like(pytestconfig):
    state = {"cfg": pytestconfig, "closed": False}
    yield state
    state["closed"] = True
"#,
    );
    repo.write(
        "tests/test_direct_fx.py",
        r#"
import pytest

def test_tmp_path_factory(tmp_path_factory):
    d = tmp_path_factory.mktemp("direct_f")
    assert d.is_dir()

def test_pytestconfig(pytestconfig):
    assert pytestconfig.rootpath.is_dir()

def test_mocker_like(mocker_like):
    assert mocker_like["cfg"].rootpath.is_dir()
    assert not mocker_like["closed"]

@pytest.mark.custom_tag("alpha")
def test_readonly_request_marker(tag_from_request):
    val, fxname, scope, has_cfg, has_sess, fname = tag_from_request
    assert val == "alpha"
    assert fxname == "tag_from_request"
    assert scope == "function"
    assert has_cfg and has_sess
    assert fname == "test_direct_fx.py"
"#,
    );

    let resp = run_cold_host_rpc(
        &repo,
        &json!({
            "cmd": "run",
            "targets": ["tests/test_direct_fx.py"],
            "workers": 1,
            "backend": "fork",
            "disable_plugin_autoload": true,
        }),
        &[("PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1")],
    );
    assert_eq!(resp["ok"].as_bool(), Some(true), "resp={resp}");
    assert_eq!(resp["passed"].as_u64(), Some(4), "resp={resp}");
    assert_eq!(
        resp["direct_cases"].as_u64(),
        Some(4),
        "tmp_path_factory, pytestconfig, yield(pytestconfig), and readonly request must compile directly: {resp}"
    );

    // If pytest-mock is installed, verify real `mocker` compiles directly as a sync_gen.
    if has_module(&repo.python, "pytest_mock") {
        let mrepo = TempRepo::new("real_mocker");
        mrepo.write(
            "tests/test_mocker.py",
            r#"
import os

def test_real_mocker(mocker):
    mocker.patch("os.getpid", return_value=424242)
    assert os.getpid() == 424242
"#,
        );
        let mresp = run_cold_host_rpc(
            &mrepo,
            &json!({
                "cmd": "run",
                "targets": ["tests/test_mocker.py"],
                "workers": 1,
                "backend": "fork",
                "plugins": ["pytest_mock.plugin"],
                "disable_plugin_autoload": true,
            }),
            &[("PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1")],
        );
        assert_eq!(mresp["ok"].as_bool(), Some(true), "mresp={mresp}");
        assert_eq!(mresp["passed"].as_u64(), Some(1), "mresp={mresp}");
        assert_eq!(
            mresp["direct_cases"].as_u64(),
            Some(1),
            "pytest-mock mocker fixture must compile directly: {mresp}"
        );
    }

    // Unsafe request usages MUST fail closed (direct_cases == 0) while still passing via protocol.
    let unsafe_repo = TempRepo::new("unsafe_request_fail_closed");
    unsafe_repo.write(
        "conftest.py",
        r#"
import pytest

def _take_req(r):
    return r.node.name

@pytest.fixture
def base_val():
    return 7

@pytest.fixture
def fx_addfinalizer(request):
    ran = []
    request.addfinalizer(lambda: ran.append(1))
    return ran

@pytest.fixture
def fx_getfixturevalue(request):
    return request.getfixturevalue("base_val")

@pytest.fixture
def fx_bare_escape(request):
    return _take_req(request)
"#,
    );
    unsafe_repo.write(
        "tests/test_unsafe_req.py",
        r#"
def test_addfin(fx_addfinalizer):
    assert fx_addfinalizer == []

def test_getfx(fx_getfixturevalue):
    assert fx_getfixturevalue == 7

def test_escape(fx_bare_escape):
    assert fx_bare_escape == "test_escape"
"#,
    );
    let uresp = run_cold_host_rpc(
        &unsafe_repo,
        &json!({
            "cmd": "run",
            "targets": ["tests/test_unsafe_req.py"],
            "workers": 1,
            "backend": "fork",
            "disable_plugin_autoload": true,
        }),
        &[("PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1")],
    );
    assert_eq!(uresp["ok"].as_bool(), Some(true), "uresp={uresp}");
    assert_eq!(uresp["passed"].as_u64(), Some(3), "uresp={uresp}");
    assert_eq!(
        uresp["direct_cases"].as_u64(),
        Some(0),
        "unsafe request methods/escapes must fail closed to standard protocol: {uresp}"
    );
}

#[cfg(unix)]
#[test]
fn direct_call_coexists_with_hypothesis_imported_and_routes_given_to_protocol() {
    let repo = TempRepo::new("hypothesis_coexist");
    repo.write("hypothesis/__init__.py", "from . import core\n");
    repo.write(
        "hypothesis/core.py",
        "running_under_pytest = False\npytest_shows_exceptiongroups = False\n",
    );
    repo.write(
        "_hypothesis_pytestplugin.py",
        r#"
import os
import pytest
import hypothesis.core as core

@pytest.hookimpl(hookwrapper=True)
def pytest_runtest_call(item):
    core.running_under_pytest = True
    core.pytest_shows_exceptiongroups = True
    with open(os.path.join(str(item.config.rootpath), "hyp_hook.log"), "a", encoding="utf-8") as fh:
        fh.write(item.name + "\n")
    yield

@pytest.hookimpl(hookwrapper=True)
def pytest_runtest_makereport(item, call):
    yield
"#,
    );
    repo.write(
        "tests/test_mixed_hyp.py",
        r#"
import hypothesis
import hypothesis.core as core

def test_plain_while_hypothesis_loaded():
    assert core.running_under_pytest is True
    assert core.pytest_shows_exceptiongroups is True

def test_marked_hypothesis_test():
    assert core.running_under_pytest is True

test_marked_hypothesis_test.is_hypothesis_test = True
"#,
    );

    let pypath = repo.path.to_string_lossy().to_string();
    let resp = run_cold_host_rpc(
        &repo,
        &json!({
            "cmd": "run",
            "targets": ["tests/test_mixed_hyp.py"],
            "workers": 1,
            "backend": "fork",
            "plugins": ["_hypothesis_pytestplugin"],
            "disable_plugin_autoload": true,
        }),
        &[
            ("PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1"),
            ("PYTHONPATH", &pypath),
        ],
    );
    assert_eq!(resp["ok"].as_bool(), Some(true), "resp={resp}");
    assert_eq!(resp["passed"].as_u64(), Some(2), "resp={resp}");
    assert_eq!(
        resp["direct_cases"].as_u64(),
        Some(1),
        "plain test must compile directly while hypothesis test stays on protocol: {resp}"
    );
    let hyp_log = fs::read_to_string(repo.path.join("hyp_hook.log")).unwrap();
    assert_eq!(
        hyp_log.lines().collect::<Vec<_>>(),
        vec!["test_marked_hypothesis_test"],
        "hypothesis hook should run only for the hypothesis test, got {hyp_log:?}"
    );
}

#[cfg(unix)]
#[test]
fn fast_branch_step_table_matches_inst_map_and_subproc_files_planning() {
    let repo = TempRepo::new("branch_step_and_plan");
    repo.write("pkg/__init__.py", "");
    repo.write(
        "pkg/logic.py",
        r#"
def classify(items):
    total = 0
    for x in items:
        if x < 0:
            return -1
        if x % 2 == 0:
            total += x
        else:
            total += 1
    return total

def fallthrough(flag):
    if flag:
        return 10
    x = 1
    x += 2
    return x
"#,
    );
    repo.write(
        "tests/test_logic.py",
        r#"
from pkg.logic import classify, fallthrough

def test_classify_paths():
    assert classify([]) == 0
    assert classify([2, 3]) == 3
    assert classify([-5]) == -1

def test_fallthrough_paths():
    assert fallthrough(True) == 10
    assert fallthrough(False) == 3
"#,
    );

    let resp = run_cold_host_rpc(
        &repo,
        &json!({
            "cmd": "run",
            "targets": ["tests/test_logic.py"],
            "workers": 1,
            "backend": "fork",
            "cov": true,
            "cov_branch": true,
            "cov_sources": ["pkg"],
            "subproc_files": [],
            "disable_plugin_autoload": true,
        }),
        &[("PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1")],
    );
    assert_eq!(resp["ok"].as_bool(), Some(true), "resp={resp}");
    assert_eq!(resp["passed"].as_u64(), Some(2), "resp={resp}");
    let arcs = resp["branch_arcs"]["pkg/logic.py"]
        .as_array()
        .expect("missing pkg/logic.py branch_arcs");
    assert!(
        !arcs.is_empty(),
        "expected non-empty branch arcs for pkg/logic.py: {resp}"
    );

    // Directly compare _resolve_branch_arc with fast _BRANCH_STEP_SIZE vs fallback (all zeros)
    // and verify _partition_fine_lpt_units coalescing + subproc_files skip behavior.
    let host_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let check_script = format!(
        r#"
import dis, sys
from pathlib import Path
sys.path.insert(0, {host_dir:?})
import zygote_host as zh
sys.path.insert(0, {repo_dir:?})
import pkg.logic as logic

for fn in (logic.classify, logic.fallthrough):
    co = fn.__code__
    insts = list(dis.get_instructions(co))
    for i, inst in enumerate(insts):
        if inst.opcode in zh._BRANCH_JUMP_OPCODES:
            jt = getattr(inst, "jump_target", None)
            if jt is None and isinstance(inst.argval, int):
                jt = inst.argval
            nxt = insts[i + 1].offset if i + 1 < len(insts) else None
            for dst in (jt, nxt):
                if dst is None:
                    continue
                fast_arc = zh._resolve_branch_arc(co, inst.offset, dst, {{}}, {{}}, {{}}, {{}})
                orig_tbl = zh._BRANCH_STEP_SIZE
                try:
                    zh._BRANCH_STEP_SIZE = (0,) * 256
                    slow_arc = zh._resolve_branch_arc(co, inst.offset, dst, {{}}, {{}}, {{}}, {{}})
                finally:
                    zh._BRANCH_STEP_SIZE = orig_tbl
                assert fast_arc == slow_arc, f"arc mismatch in {{fn.__name__}} {{inst.offset}}->{{dst}}: fast={{fast_arc}} slow={{slow_arc}}"

# Verify small unmeasured non-subprocess buckets stay coalesced when total_buckets >= 4 * w_eff.
root = Path({repo_dir:?})
w_eff = 2
n_buckets = 10
item_paths_rel = []
file_counts = {{}}
item_is_async = []
free_by_file_list = []
idx = 0
for b in range(n_buckets):
    rel = f"tests/test_b{{b}}.py"
    file_counts[rel] = 4
    grp = []
    for _ in range(4):
        item_paths_rel.append(rel)
        item_is_async.append(False)
        grp.append(idx)
        idx += 1
    free_by_file_list.append(grp)

units, _ = zh._partition_fine_lpt_units(
    root=root,
    item_paths_rel=item_paths_rel,
    file_counts=file_counts,
    item_is_async=item_is_async,
    locked_rel_set=set(),
    stateful_buckets_list=[],
    stateless_cls_list=[],
    free_by_file_list=free_by_file_list,
    sym_units=[],
    w_eff=w_eff,
    dominant_thresh=16,
    subproc_files=[],
)
assert len(units) == n_buckets, f"expected {{n_buckets}} coalesced chunks, got {{len(units)}}: {{units}}"
assert all(len(payload) == 4 for _, payload in units), f"expected 4-item chunks: {{units}}"

# When a bucket is listed in subproc_files, it must still be split.
units_sp, _ = zh._partition_fine_lpt_units(
    root=root,
    item_paths_rel=item_paths_rel,
    file_counts=file_counts,
    item_is_async=item_is_async,
    locked_rel_set=set(),
    stateful_buckets_list=[],
    stateless_cls_list=[],
    free_by_file_list=free_by_file_list,
    sym_units=[],
    w_eff=w_eff,
    dominant_thresh=16,
    subproc_files=["tests/test_b0.py"],
)
assert len(units_sp) > n_buckets, f"subprocess bucket should be split: {{units_sp}}"
print("PARITY_AND_COALESCE_OK")
"#,
        host_dir = host_dir.to_string_lossy(),
        repo_dir = repo.path.to_string_lossy(),
    );

    let py_out = Command::new(&repo.python)
        .args(["-c", &check_script])
        .output()
        .expect("failed to run parity script");
    assert!(
        py_out.status.success(),
        "parity/coalesce check failed: stdout={} stderr={}",
        String::from_utf8_lossy(&py_out.stdout),
        String::from_utf8_lossy(&py_out.stderr),
    );
    assert!(String::from_utf8_lossy(&py_out.stdout).contains("PARITY_AND_COALESCE_OK"));
}

#[cfg(unix)]
#[test]
fn direct_call_logreport_preserves_capture_and_user_properties() {
    let repo = TempRepo::new("v054_logreport_capture");
    let out_file = repo.path.join("captured_reports.json");
    repo.write(
        "conftest.py",
        &format!(
            r#"
import json

_RECORDS = []

def pytest_runtest_setup(item):
    if item.name == "test_pass_direct":
        item.user_properties.append(("ticket", "R-123"))

def pytest_runtest_logreport(report):
    if report.when == "call":
        _RECORDS.append({{
            "nodeid": report.nodeid,
            "outcome": report.outcome,
            "capstdout": report.capstdout,
            "capstderr": report.capstderr,
            "user_properties": list(report.user_properties),
        }})

def pytest_sessionfinish(session):
    with open({out:?}, "w", encoding="utf-8") as fh:
        json.dump(_RECORDS, fh)
"#,
            out = out_file.to_string_lossy(),
        ),
    );
    repo.write(
        "tests/test_cap.py",
        r#"
import sys

def test_pass_direct():
    print("direct-output")
    print("direct-err", file=sys.stderr)
    assert True

def test_fail_with_output():
    print("fail-output")
    assert False, "boom"
"#,
    );

    let resp = run_cold_host_rpc(
        &repo,
        &json!({
            "cmd": "run",
            "targets": ["tests/test_cap.py"],
            "workers": 1,
            "backend": "fork",
            "emit_test_cases": true,
            "disable_plugin_autoload": true,
        }),
        &[("PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1")],
    );
    assert_eq!(resp["passed"].as_u64(), Some(1), "resp={resp}");
    assert_eq!(resp["failed"].as_u64(), Some(1), "resp={resp}");
    assert_eq!(resp["direct_cases"].as_u64(), Some(2), "resp={resp}");
    let raw = fs::read_to_string(&out_file).expect("expected captured_reports.json");
    let records: Value = serde_json::from_str(&raw).expect("valid json");
    let arr = records.as_array().expect("json array");
    let direct_rec = arr
        .iter()
        .find(|r| {
            r["nodeid"]
                .as_str()
                .unwrap_or("")
                .ends_with("test_pass_direct")
        })
        .expect("direct pass record");
    assert!(
        direct_rec["capstdout"]
            .as_str()
            .unwrap_or("")
            .contains("direct-output"),
        "direct capstdout missing: {direct_rec}"
    );
    assert!(
        direct_rec["capstderr"]
            .as_str()
            .unwrap_or("")
            .contains("direct-err"),
        "direct capstderr missing: {direct_rec}"
    );
    assert!(
        direct_rec["user_properties"]
            .as_array()
            .unwrap()
            .iter()
            .any(|kv| kv[0] == "ticket" && kv[1] == "R-123"),
        "direct user_properties missing: {direct_rec}"
    );
    let fail_rec = arr
        .iter()
        .find(|r| {
            r["nodeid"]
                .as_str()
                .unwrap_or("")
                .ends_with("test_fail_with_output")
        })
        .expect("fail record");
    assert!(
        fail_rec["capstdout"]
            .as_str()
            .unwrap_or("")
            .contains("fail-output"),
        "fail capstdout missing: {fail_rec}"
    );
}

#[cfg(unix)]
#[test]
fn direct_call_class_test_shares_instance_with_request_function() {
    let repo = TempRepo::new("v054_req_fn_instance");
    repo.write(
        "tests/test_cls_req.py",
        r#"
import pytest

@pytest.fixture
def init_self(request):
    request.function.__self__.value = 42

class TestSharedInstance:
    def test_sees_fixture_attribute(self, init_self):
        assert self.value == 42
"#,
    );

    let resp = run_cold_host_rpc(
        &repo,
        &json!({
            "cmd": "run",
            "targets": ["tests/test_cls_req.py"],
            "workers": 1,
            "backend": "fork",
            "emit_test_cases": true,
            "disable_plugin_autoload": true,
        }),
        &[("PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1")],
    );
    assert_eq!(resp["passed"].as_u64(), Some(1), "resp={resp}");
    assert_eq!(resp["failed"].as_u64(), Some(0), "resp={resp}");
}

#[cfg(unix)]
#[test]
fn direct_call_wrappers_see_funcargs_and_request_addfinalizer_falls_back() {
    let repo = TempRepo::new("v054_funcargs_and_addfin");
    let log_path = repo.path.join("wrapper_funcargs.log");
    repo.write(
        "conftest.py",
        &format!(
            r#"
import pytest

@pytest.hookimpl(wrapper=True)
def pytest_runtest_setup(item):
    res = yield
    if "val" in item.fixturenames:
        with open({log:?}, "a", encoding="utf-8") as fh:
            fh.write(f"setup:{{item.funcargs['val']}}\n")
    return res

@pytest.hookimpl(wrapper=True)
def pytest_runtest_call(item):
    if "val" in item.fixturenames:
        with open({log:?}, "a", encoding="utf-8") as fh:
            fh.write(f"call:{{item.funcargs['val']}}\n")
    return (yield)
"#,
            log = log_path.to_string_lossy(),
        ),
    );
    repo.write(
        "tests/test_fa.py",
        r#"
import pytest

@pytest.fixture
def val():
    return 7

@pytest.fixture
def with_addfin(request):
    request.node.addfinalizer(lambda: None)
    return 1

def test_wrapper_reads_funcargs(val):
    assert val == 7

def test_addfinalizer_falls_back(with_addfin):
    assert with_addfin == 1
"#,
    );

    let resp = run_cold_host_rpc(
        &repo,
        &json!({
            "cmd": "run",
            "targets": ["tests/test_fa.py"],
            "workers": 1,
            "backend": "fork",
            "emit_test_cases": true,
            "disable_plugin_autoload": true,
        }),
        &[("PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1")],
    );
    assert_eq!(resp["passed"].as_u64(), Some(2), "resp={resp}");
    assert_eq!(resp["failed"].as_u64(), Some(0), "resp={resp}");
    assert_eq!(resp["direct_cases"].as_u64(), Some(1), "resp={resp}");
    let logged = fs::read_to_string(&log_path).expect("expected wrapper log");
    assert!(logged.contains("setup:7"), "logged={logged}");
    assert!(logged.contains("call:7"), "logged={logged}");
}
