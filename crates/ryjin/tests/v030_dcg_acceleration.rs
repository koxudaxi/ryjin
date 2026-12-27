//! Integration tests for large-suite acceleration:
//! 1. `sys.monitoring` `PY_START` single-shot disable under `--cov` / `--cov-branch` and fast `_classify`.
//! 2. POSIX two-layer `AF_UNIX` + `SCM_RIGHTS` subprocess fork-server (`IsolatedForkServer` / `ProjectForkServer`).
//! 3. Parameter-affinity coalescing, dynamic chunk sizing, and `fn::` / `xgroup::` / `node::` durations.
//! 4. Opt-in `--replay-cache` two-stage semantic AST replay and shifted line/arc bijection.
//! 5. Native forwarding of custom `conftest.py` / `pytest_plugins` `pytest_addoption` flags.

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
            "ryjin_dcg_accel_{prefix}_{}_{id}",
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

    fn run(&self, args: &[&str]) -> std::process::Output {
        self.run_with_env(args, &[])
    }

    fn run_with_env(&self, args: &[&str], envs: &[(&str, &str)]) -> std::process::Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ryjin"));
        cmd.arg("--root")
            .arg(&self.path)
            .args(args)
            .current_dir(&self.path)
            .stdin(Stdio::null());
        for (k, v) in envs {
            cmd.env(k, v);
        }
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

fn parse_llm_summary(stdout: &str) -> Value {
    stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|v| v.get("t").and_then(Value::as_str) == Some("summary"))
        .unwrap_or_else(|| panic!("missing --llm summary line in stdout:\n{stdout}"))
}

#[test]
fn task1_py_start_disables_after_first_bind_and_fast_classifies() {
    let repo = TempRepo::new("task1");
    let host_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let probe = format!(
        r#"
import os, sys, tempfile
sys.path.insert(0, {host_dir:?})
import zygote_host as zh

root = {root:?}
mod_path = os.path.join(root, "pkg", "m.py")
os.makedirs(os.path.dirname(mod_path), exist_ok=True)
with open(mod_path, "w", encoding="utf-8") as f:
    f.write("def add(x, y):\n    if x > 0:\n        return x + y\n    return y\n")

ns = {{}}
with open(mod_path, "r", encoding="utf-8") as f:
    exec(compile(f.read(), mod_path, "exec"), ns)
add = ns["add"]

cov_hits = {{}}
branch_arcs = {{}}
ctrl = zh._ScopedCoverageController(
    root_real=os.path.realpath(root),
    cov_sources=["pkg"],
    enable_cov=True,
    track_dyn_reach=False,
    active_test_rel=[""],
    cov_hits=cov_hits,
    dyn_reach={{}},
    track_project_hit=False,
    cov_branch=True,
    branch_arcs=branch_arcs,
)
assert ctrl.install()
try:
    before = ctrl.py_start_calls
    for i in range(500):
        add(1 if i % 2 == 0 else -1, i)
    delta = ctrl.py_start_calls - before
    assert delta <= 2, f"expected <= 2 PY_START calls across 500 calls, got {{delta}}"
    assert "pkg/m.py" in cov_hits and 2 in cov_hits["pkg/m.py"] and 4 in cov_hits["pkg/m.py"]
    assert branch_arcs.get("pkg/m.py"), "expected recorded branch arcs"

    br_path = os.path.join(root, "pkg", "br.py")
    with open(br_path, "w", encoding="utf-8") as f:
        f.write(
            "def loop_check(x, xs):\n"
            "    for v in xs:\n"
            "        if v > 0:\n"
            "            x += v\n"
            "    if x > 10:\n"
            "        x -= 1\n"
        )
    ns_br = {{}}
    with open(br_path, "r", encoding="utf-8") as f:
        exec(compile(f.read(), br_path, "exec"), ns_br)
    ns_br["loop_check"](0, [1])
    ns_br["loop_check"](0, [])
    arcs_br = branch_arcs.get("pkg/br.py", set())
    assert (2, 3) in arcs_br, f"missing FOR_ITER body arc (2, 3): {{arcs_br}}"
    assert (2, 5) in arcs_br, f"missing FOR_ITER exit arc (2, 5): {{arcs_br}}"
    assert (5, -1) in arcs_br, f"missing trailing if return exit arc (5, -1): {{arcs_br}}"

    orig_realpath = os.path.realpath
    root_rp = orig_realpath(root)
    prefix_rp = orig_realpath(sys.prefix)
    rp_calls = [0]
    def _count_rp(p):
        rp_calls[0] += 1
        return orig_realpath(p)
    os.path.realpath = _count_rp
    try:
        outside_prefix = os.path.join(sys.prefix, "lib", "fake_stdlib_mod.py")
        res = ctrl._classify(outside_prefix)
        assert res == (False, False, ""), res
        if not root_rp.startswith(prefix_rp):
            assert rp_calls[0] == 0, f"expected zero realpath calls, got {{rp_calls[0]}}"
    finally:
        os.path.realpath = orig_realpath
finally:
    ctrl.uninstall()
print("OK")
"#,
        host_dir = host_dir.to_string_lossy(),
        root = repo.path.to_string_lossy(),
    );
    let out = Command::new(&repo.python)
        .args(["-c", &probe])
        .output()
        .expect("run python probe");
    assert!(
        out.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("OK"));
}

#[cfg(unix)]
#[test]
fn task2_subproc_zygote_isolation_large_pipes_and_cov_parity() {
    let repo = TempRepo::new("task2");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"szdemo\"\nversion = \"0.1.0\"\n[tool.pytest.ini_options]\ntestpaths = [\"tests\"]\n",
    );
    repo.write("src/szdemo/__init__.py", "VALUE = 42\n");
    repo.write(
        "src/szdemo/__main__.py",
        r#"
import sys
def run(data: str) -> int:
    if len(data) > 10:
        sys.stdout.write("OUT:" + data)
        sys.stderr.write("ERR:" + data)
        return 0
    return 7
if __name__ == "__main__":
    raise SystemExit(run(sys.stdin.read()))
"#,
    );
    repo.write(
        "tests/test_subproc.py",
        r#"
import os, subprocess, sys
from pathlib import Path

def test_isolated_flag_has_no_heavy_modules():
    for k in os.environ:
        assert not k.startswith("RYJIN_SUBPROC_ZYGOTE"), k
    code = "import json, os, sys; print(json.dumps({'bad': [m for m in ('asyncio','pytest','pydantic') if m in sys.modules], 'env': [k for k in os.environ if k.startswith('RYJIN_SUBPROC_ZYGOTE')]}))"
    r = subprocess.run([sys.executable, "-I", "-c", code], capture_output=True, text=True, check=True)
    import json
    info = json.loads(r.stdout)
    assert info["bad"] == [], info
    assert info["env"] == [], info

def test_large_stdio_no_deadlock_and_exit_code(tmp_path):
    payload = "x" * 140_000
    r = subprocess.run(
        [sys.executable, "-m", "szdemo"],
        input=payload,
        capture_output=True,
        text=True,
        cwd=str(tmp_path),
        env={
            **os.environ,
            "CUSTOM_FLAG": "hello",
            "PYTHONPATH": os.pathsep.join(
                p for p in [str(Path(__file__).resolve().parents[1] / "src"), os.environ.get("PYTHONPATH", "")] if p
            ),
        },
    )
    assert r.returncode == 0
    assert r.stdout == "OUT:" + payload
    assert r.stderr == "ERR:" + payload

    r2 = subprocess.run(
        [sys.executable, "-m", "szdemo"],
        input="short",
        capture_output=True,
        text=True,
        env={
            **os.environ,
            "PYTHONPATH": os.pathsep.join(
                p for p in [str(Path(__file__).resolve().parents[1] / "src"), os.environ.get("PYTHONPATH", "")] if p
            ),
        },
    )
    assert r2.returncode == 7

    p = subprocess.Popen(
        [sys.executable, "-c", "print('ok')"],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    p_out, _ = p.communicate()
    assert p_out.strip() == "ok"
    if os.environ.get("EXPECT_ZYGOTE") == "1":
        assert getattr(p, "_zygote_mode", False) is True, "expected AF_UNIX fork-server launch"

def test_cwd_and_env_preserved(tmp_path):
    r = subprocess.run(
        [sys.executable, "-c", "import os; print(os.getcwd()); print(os.environ.get('MY_Z_VAR', ''))"],
        cwd=str(tmp_path),
        env={**os.environ, "MY_Z_VAR": "ok-123"},
        capture_output=True,
        text=True,
        check=True,
    )
    lines = r.stdout.strip().splitlines()
    assert os.path.realpath(lines[0]) == os.path.realpath(str(tmp_path))
    assert lines[1] == "ok-123"
"#,
    );

    let out_zyg = repo.run_with_env(
        &[
            "--cold",
            "--python",
            &repo.python,
            "--cov=src/szdemo",
            "--cov-branch",
            "--cov-report=json:cov_zyg.json",
            "--llm",
        ],
        &[("EXPECT_ZYGOTE", "1")],
    );
    assert!(
        out_zyg.status.success(),
        "zygote stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out_zyg.stdout),
        String::from_utf8_lossy(&out_zyg.stderr)
    );
    let out_off = repo.run(&[
        "--cold",
        "--no-subproc-zygote",
        "--python",
        &repo.python,
        "--cov=src/szdemo",
        "--cov-branch",
        "--cov-report=json:cov_off.json",
        "--llm",
    ]);
    assert!(
        out_off.status.success(),
        "no-zygote stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out_off.stdout),
        String::from_utf8_lossy(&out_off.stderr)
    );
    let j_zyg: Value =
        serde_json::from_str(&fs::read_to_string(repo.path.join("cov_zyg.json")).unwrap()).unwrap();
    let j_off: Value =
        serde_json::from_str(&fs::read_to_string(repo.path.join("cov_off.json")).unwrap()).unwrap();
    assert_eq!(
        j_zyg["files"]["src/szdemo/__main__.py"]["executed_lines"],
        serde_json::json!([2, 3, 4, 5, 6, 7, 8])
    );
    assert_eq!(
        j_zyg["files"]["src/szdemo/__main__.py"]["executed_lines"],
        j_off["files"]["src/szdemo/__main__.py"]["executed_lines"]
    );
    assert_eq!(
        j_zyg["totals"]["percent_covered"],
        j_off["totals"]["percent_covered"]
    );
}

#[test]
fn task3_param_affinity_and_fn_xgroup_durations() {
    let repo = TempRepo::new("task3");
    let host_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let probe = format!(
        r#"
import json, pathlib, sys
sys.path.insert(0, {host_dir:?})
import zygote_host as zh

root = pathlib.Path({root:?})
(root / ".ryjin_cache").mkdir(exist_ok=True)
(root / ".ryjin_cache" / "durations_v1.json").write_text(json.dumps({{
    "tests/a.py::test_x": 10.0,
    "fn::tests/a.py::test_slow": 320.0,
    "fn::tests/a.py::test_fast": 2.0,
    "xgroup::g1": 500.0,
}}))
nids = [
    "tests/a.py::test_f1[case_a]",
    "tests/a.py::test_f1[case_b]",
    "tests/a.py::test_f2[case_a]",
    "tests/a.py::test_f2[case_b]",
    "tests/a.py::test_slow",
    "tests/a.py::test_fast",
]
units, _ = zh._partition_fine_lpt_units(
    root=root,
    item_paths_rel=["tests/a.py"] * len(nids),
    file_counts={{"tests/a.py": len(nids)}},
    item_is_async=[False] * len(nids),
    locked_rel_set=set(),
    stateful_buckets_list=[],
    stateless_cls_list=[],
    free_by_file_list=[[0, 1, 2, 3, 4, 5]],
    sym_units=[],
    w_eff=2,
    dominant_thresh=2,
    item_nodeids=nids,
    item_xgroups=[None] * len(nids),
)
assert units[0][1][0] == 4, f"expected slow fn scheduled first, got {{units}}"
flat_params = [i for _k, idxs in units for i in idxs if i < 4]
assert flat_params[:2] in ([0, 2], [2, 0]) and flat_params[2:] in ([1, 3], [3, 1]), flat_params
print("OK")
"#,
        host_dir = host_dir.to_string_lossy(),
        root = repo.path.to_string_lossy(),
    );
    let out = Command::new(&repo.python)
        .args(["-c", &probe])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    repo.write(
        "tests/test_dur.py",
        r#"
import pytest, time
@pytest.mark.parametrize("cid", ["case_a", "case_b"])
def test_one(cid):
    assert cid
@pytest.mark.parametrize("cid", ["case_a", "case_b"])
def test_two(cid):
    assert cid
@pytest.mark.xdist_group("mygrp")
def test_grouped():
    assert True
def test_slow():
    time.sleep(0.06)
"#,
    );
    let run_out = repo.run(&["--cold", "--python", &repo.python, "-n", "2", "--llm"]);
    assert!(
        run_out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&run_out.stderr)
    );
    let dur_raw = fs::read_to_string(repo.path.join(".ryjin_cache/durations_v1.json")).unwrap();
    let durs: Value = serde_json::from_str(&dur_raw).unwrap();
    assert!(
        durs.get("fn::tests/test_dur.py::test_slow").is_some(),
        "{durs}"
    );
    assert!(durs.get("xgroup::mygrp").is_some(), "{durs}");
    assert!(
        durs.get("node::tests/test_dur.py::test_slow").is_some(),
        "{durs}"
    );
}

#[test]
fn task4_replay_cache_partial_and_shifted_full_replay_cov_branch() {
    let repo = TempRepo::new("task4");
    repo.write(
        "pyproject.toml",
        "[tool.pytest.ini_options]\ntestpaths = [\"tests\"]\n",
    );
    let base_mod = "\
from typing import TYPE_CHECKING

def func_a(x):
    if x > 0:
        return x + 1
    return 0

def func_b(y):
    if y > 10:
        return y * 2
    return y
";
    repo.write("pkg/__init__.py", "");
    repo.write("pkg/mod.py", base_mod);
    repo.write(
        "tests/test_a.py",
        "from pkg.mod import func_a\ndef test_a():\n    assert func_a(2) == 3\n",
    );
    repo.write(
        "tests/test_b.py",
        "from pkg.mod import func_b\ndef test_b():\n    assert func_b(20) == 40\n",
    );

    // Run 1: record capsules.
    let r1 = repo.run(&[
        "--cold",
        "--python",
        &repo.python,
        "--replay-cache",
        "--cov=pkg",
        "--cov-branch",
        "--cov-report=json:cov1.json",
        "--llm",
    ]);
    assert!(
        r1.status.success(),
        "r1 stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&r1.stdout),
        String::from_utf8_lossy(&r1.stderr)
    );
    let s1 = parse_llm_summary(&String::from_utf8_lossy(&r1.stdout));
    assert_eq!(s1["passed"], 2);
    assert!(repo.path.join(".ryjin_cache/replay_v1.json").is_file());

    // Run 2: edit func_a only -> test_b replays, test_a re-executes.
    let edited_a = "\
from typing import TYPE_CHECKING

def func_a(x):
    if x > 0:
        return x + 2
    return -1

def func_b(y):
    if y > 10:
        return y * 2
    return y
";
    repo.write("pkg/mod.py", edited_a);
    repo.write(
        "tests/test_a.py",
        "from pkg.mod import func_a\ndef test_a():\n    assert func_a(2) == 4\n    assert func_a(0) == -1\n",
    );
    let r2 = repo.run(&[
        "--cold",
        "--python",
        &repo.python,
        "--replay-cache",
        "--cov=pkg",
        "--cov-branch",
        "--cov-report=json:cov2.json",
        "--llm",
    ]);
    assert!(
        r2.status.success(),
        "r2 stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&r2.stdout),
        String::from_utf8_lossy(&r2.stderr)
    );
    let s2 = parse_llm_summary(&String::from_utf8_lossy(&r2.stdout));
    assert_eq!(s2["replay_hits"], 1, "expected test_b to replay: {s2}");
    assert_eq!(
        s2["replay_misses"], 1,
        "expected test_a to re-execute: {s2}"
    );
    let r2_fresh = repo.run(&[
        "--cold",
        "--python",
        &repo.python,
        "--cov=pkg",
        "--cov-branch",
        "--cov-report=json:cov2_fresh.json",
        "--llm",
    ]);
    assert!(r2_fresh.status.success());
    let c2: Value =
        serde_json::from_str(&fs::read_to_string(repo.path.join("cov2.json")).unwrap()).unwrap();
    let c2f: Value =
        serde_json::from_str(&fs::read_to_string(repo.path.join("cov2_fresh.json")).unwrap())
            .unwrap();
    assert_eq!(
        c2["files"]["pkg/mod.py"]["executed_lines"],
        c2f["files"]["pkg/mod.py"]["executed_lines"]
    );
    assert_eq!(
        c2["totals"]["percent_covered"],
        c2f["totals"]["percent_covered"]
    );

    // Run 3: add comment + dead `if TYPE_CHECKING:` above func_b -> full replay with shifted lines!
    let shifted_mod = "\
from typing import TYPE_CHECKING

def func_a(x):
    if x > 0:
        return x + 2
    return -1

# Shifted comment
if TYPE_CHECKING:
    from typing import Any

def func_b(y):
    if y > 10:
        return y * 2
    return y
";
    repo.write("pkg/mod.py", shifted_mod);
    let r3 = repo.run(&[
        "--cold",
        "--python",
        &repo.python,
        "--replay-cache",
        "--cov=pkg",
        "--cov-branch",
        "--cov-report=json:cov3.json",
        "--llm",
    ]);
    assert!(
        r3.status.success(),
        "r3 stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&r3.stdout),
        String::from_utf8_lossy(&r3.stderr)
    );
    let s3 = parse_llm_summary(&String::from_utf8_lossy(&r3.stdout));
    assert_eq!(
        s3["backend"], "replay-cache",
        "expected full replay on comment+TYPE_CHECKING shift: {s3}"
    );
    assert_eq!(
        s3["replay_hits"], 2,
        "expected both capsules to replay: {s3}"
    );
    assert_eq!(
        s3["replay_misses"], 0,
        "expected 0 misses on full replay: {s3}"
    );
    let r3_fresh = repo.run(&[
        "--cold",
        "--python",
        &repo.python,
        "--cov=pkg",
        "--cov-branch",
        "--cov-report=json:cov3_fresh.json",
        "--llm",
    ]);
    assert!(r3_fresh.status.success());
    let c3: Value =
        serde_json::from_str(&fs::read_to_string(repo.path.join("cov3.json")).unwrap()).unwrap();
    let c3f: Value =
        serde_json::from_str(&fs::read_to_string(repo.path.join("cov3_fresh.json")).unwrap())
            .unwrap();
    assert_eq!(
        c3["files"]["pkg/mod.py"]["executed_lines"],
        c3f["files"]["pkg/mod.py"]["executed_lines"]
    );
    assert_eq!(
        c3["totals"]["percent_covered"],
        c3f["totals"]["percent_covered"]
    );

    // Run 4: non-hermetic workspace write marks capsule dirty so next run re-executes it.
    repo.write(
        "tests/test_b.py",
        "from pathlib import Path\nfrom pkg.mod import func_b\ndef test_b():\n    Path('side_effect.txt').write_text('dirty')\n    assert func_b(20) == 40\n",
    );
    let r4a = repo.run(&[
        "--cold",
        "--python",
        &repo.python,
        "--replay-cache",
        "--cov=pkg",
        "--cov-branch",
        "--llm",
    ]);
    assert!(r4a.status.success());
    let r4b = repo.run(&[
        "--cold",
        "--python",
        &repo.python,
        "--replay-cache",
        "--cov=pkg",
        "--cov-branch",
        "--llm",
    ]);
    assert!(r4b.status.success());
    let s4b = parse_llm_summary(&String::from_utf8_lossy(&r4b.stdout));
    assert_eq!(
        s4b["replay_misses"], 1,
        "expected non-hermetic test_b to re-run: {s4b}"
    );

    // Run 5: imported module-level constant edits and caller env changes invalidate replay.
    let inv_repo = TempRepo::new("task4_inv");
    inv_repo.write(
        "pyproject.toml",
        "[tool.pytest.ini_options]\ntestpaths = [\"tests\"]\n",
    );
    inv_repo.write("pkg/__init__.py", "");
    inv_repo.write("pkg/constants.py", "VALUE = 1\n");
    inv_repo.write(
        "tests/test_const.py",
        "from pkg.constants import VALUE\ndef test_const():\n    assert VALUE == 1\n",
    );
    inv_repo.write(
        "tests/test_env.py",
        "import os\ndef test_env():\n    assert os.environ.get('APP_MODE', 'good') == 'good'\n",
    );
    let i1 = inv_repo.run_with_env(
        &[
            "--cold",
            "--python",
            &inv_repo.python,
            "--replay-cache",
            "--llm",
        ],
        &[("APP_MODE", "good")],
    );
    assert!(
        i1.status.success(),
        "i1 stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&i1.stdout),
        String::from_utf8_lossy(&i1.stderr)
    );
    let i2 = inv_repo.run_with_env(
        &[
            "--cold",
            "--python",
            &inv_repo.python,
            "--replay-cache",
            "--llm",
        ],
        &[("APP_MODE", "bad")],
    );
    assert!(
        !i2.status.success(),
        "expected APP_MODE=bad to invalidate replay cache: {}",
        String::from_utf8_lossy(&i2.stdout)
    );
    inv_repo.write("pkg/constants.py", "VALUE = 2\n");
    let i3 = inv_repo.run_with_env(
        &[
            "--cold",
            "--python",
            &inv_repo.python,
            "--replay-cache",
            "--llm",
        ],
        &[("APP_MODE", "good")],
    );
    assert!(
        !i3.status.success(),
        "expected changed module-level constant to invalidate replay cache: {}",
        String::from_utf8_lossy(&i3.stdout)
    );

    // Immediate same-size edit under plain --cold (without --replay-cache) must recompile.
    let cold_repo = TempRepo::new("task4_cold_pyc");
    cold_repo.write(
        "pyproject.toml",
        "[tool.pytest.ini_options]\ntestpaths = [\"tests\"]\n",
    );
    cold_repo.write("pkg/__init__.py", "");
    cold_repo.write("pkg/flags.py", "FLAG = 10\n");
    cold_repo.write(
        "tests/test_flag.py",
        "from pkg.flags import FLAG\ndef test_flag():\n    assert FLAG == 10\n",
    );
    let c1 = cold_repo.run(&["--cold", "--python", &cold_repo.python, "--llm"]);
    assert!(
        c1.status.success(),
        "c1 stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&c1.stdout),
        String::from_utf8_lossy(&c1.stderr)
    );
    cold_repo.write("pkg/flags.py", "FLAG = 20\n");
    let pycache_dir = cold_repo.path.join("pkg/__pycache__");
    let compiled_pyc = fs::read_dir(&pycache_dir)
        .expect("expected pkg/__pycache__ after cold run")
        .flatten()
        .map(|e| e.path())
        .find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("flags.") && n.ends_with(".pyc"))
        })
        .expect("expected compiled flags.*.pyc after cold run");
    let hdr_bytes = fs::read(&compiled_pyc).unwrap();
    assert!(hdr_bytes.len() >= 16, "expected 16-byte PEP 552 header");
    let pyc_hdr_sec =
        u32::from_le_bytes([hdr_bytes[8], hdr_bytes[9], hdr_bytes[10], hdr_bytes[11]]);
    let hdr_base = std::time::UNIX_EPOCH + std::time::Duration::from_secs(u64::from(pyc_hdr_sec));
    fs::File::options()
        .write(true)
        .open(cold_repo.path.join("pkg/flags.py"))
        .unwrap()
        .set_modified(hdr_base + std::time::Duration::from_millis(800))
        .unwrap();
    fs::File::options()
        .write(true)
        .open(&compiled_pyc)
        .unwrap()
        .set_modified(hdr_base + std::time::Duration::from_millis(400))
        .unwrap();
    let c2 = cold_repo.run(&["--cold", "--python", &cold_repo.python, "--llm"]);
    assert!(
        !c2.status.success(),
        "expected immediate same-size edit under --cold to recompile stale bytecode: {}",
        String::from_utf8_lossy(&c2.stdout)
    );
}

#[test]
fn unlink_subsecond_stale_pycs_preserves_older_valid_bytecode() {
    let repo = TempRepo::new("subsec_pyc");
    let pycache = repo.path.join("pkg/__pycache__");
    fs::create_dir_all(&pycache).unwrap();

    let make_hdr = |py_path: &Path, flags: u32| {
        let meta = fs::metadata(py_path).unwrap();
        let sec = meta
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as u32;
        let size = (meta.len() & 0xFFFF_FFFF) as u32;
        let mut buf = vec![0u8; 16];
        buf[0..4].copy_from_slice(&[0xEE, 0x0D, 0x0D, 0x0A]);
        buf[4..8].copy_from_slice(&flags.to_le_bytes());
        buf[8..12].copy_from_slice(&sec.to_le_bytes());
        buf[12..16].copy_from_slice(&size.to_le_bytes());
        buf
    };

    // Place all fixtures well in the past to verify staleness detection does not depend
    // on when the next run starts and avoids scheduling flakiness.
    let base_time = std::time::SystemTime::now() - std::time::Duration::from_secs(30);

    let fresh_py = repo.path.join("pkg/fresh.py");
    fs::write(&fresh_py, "VALUE = 2\n").unwrap();
    fs::File::options()
        .write(true)
        .open(&fresh_py)
        .unwrap()
        .set_modified(base_time)
        .unwrap();
    let fresh_pyc = pycache.join("fresh.cpython-313.pyc");
    fs::write(&fresh_pyc, make_hdr(&fresh_py, 0)).unwrap();
    fs::File::options()
        .write(true)
        .open(&fresh_pyc)
        .unwrap()
        .set_modified(base_time + std::time::Duration::from_millis(500))
        .unwrap();

    let old_py = repo.path.join("pkg/old.py");
    fs::write(&old_py, "VALUE = 1\n").unwrap();
    fs::File::options()
        .write(true)
        .open(&old_py)
        .unwrap()
        .set_modified(base_time)
        .unwrap();
    let old_pyc = pycache.join("old.cpython-313.pyc");
    fs::write(&old_pyc, make_hdr(&old_py, 0)).unwrap();
    fs::File::options()
        .write(true)
        .open(&old_pyc)
        .unwrap()
        .set_modified(base_time + std::time::Duration::from_secs(2))
        .unwrap();

    let hashed_py = repo.path.join("pkg/hashed.py");
    fs::write(&hashed_py, "VALUE = 3\n").unwrap();
    fs::File::options()
        .write(true)
        .open(&hashed_py)
        .unwrap()
        .set_modified(base_time + std::time::Duration::from_secs(5))
        .unwrap();
    let hashed_pyc = pycache.join("hashed.cpython-313.pyc");
    fs::write(&hashed_pyc, make_hdr(&hashed_py, 1)).unwrap();
    fs::File::options()
        .write(true)
        .open(&hashed_pyc)
        .unwrap()
        .set_modified(base_time)
        .unwrap();

    ryjin::prefetch::unlink_subsecond_stale_pycs(&repo.path);
    assert!(
        !fresh_pyc.exists(),
        "expected sub-second matching timestamp/size .pyc to be removed even on delayed runs"
    );
    assert!(
        old_pyc.exists(),
        "expected older valid .pyc to be preserved"
    );
    assert!(
        hashed_pyc.exists(),
        "expected hash-based PEP 552 .pyc to be preserved"
    );
}

#[test]
fn cov2_parity_twins_reload_loops_chain_covdefaults_json_and_scope() {
    let repo = TempRepo::new("cov2_parity");
    repo.write(
        "pyproject.toml",
        r#"[tool.pytest.ini_options]
pythonpath = [".", "src"]
[tool.coverage]
run.plugins = ["covdefaults"]
report.fail_under = 0
"#,
    );
    repo.write(".gitignore", "pkg/_version.py\n");
    repo.write("pkg/__init__.py", "");
    repo.write("pkg/_version.py", "VERSION = '1.0'\n");
    repo.write(
        "pkg/twin_a.py",
        r#""""twin a."""


def outer(x):
    def inner(y):
        if y:
            return "yes"
        return "no"

    return inner(x)
"#,
    );
    repo.write(
        "pkg/twin_b.py",
        r#""""twin b."""


def outer(x):
    def inner(y):
        if y:
            return "yes"
        return "no"

    return inner(x)
"#,
    );
    repo.write(
        "pkg/again.py",
        r#""""Loaded twice."""


def pick(x):
    if x:
        return "yes"
    return "no"
"#,
    );
    repo.write(
        "pkg/arcs.py",
        r#""""loops and exits."""


def loop(xs):
    total = 0
    for x in xs:
        if x:
            total += 1
    return total


def gen(xs):
    return [x for x in xs if x]


def leave(x):
    if x:
        x = 2
"#,
    );
    repo.write(
        "pkg/chain.py",
        r#""""An excluded `if` leaves its `elif` and `else` measured."""


def h(x):
    if x == 1:  # pragma: no cover
        return "one"
    elif x == 2:
        return "two"
    else:
        return "other"
"#,
    );
    repo.write(
        "pkg/over.py",
        r#""""covdefaults excludes neither overload nor abstractmethod."""
from abc import ABC, abstractmethod
from typing import overload


@overload
def f(x: int) -> int:
    """Take an int."""


@overload
def f(x: str) -> str:
    """Take a str."""


def f(x):
    return x


class A(ABC):
    @abstractmethod
    def g(self):
        """Do it."""
"#,
    );
    repo.write("src/spkg/__init__.py", "X = 1\n");
    repo.write(
        "src/spkg/by_path.py",
        "\"\"\"Run by path.\"\"\"\n\nVALUE = 1\n",
    );
    repo.write("tests/__init__.py", "");
    repo.write(
        "tests/nopkg/test_other.py",
        "def test_other():\n    assert True\n",
    );
    repo.write(
        "tests/test_all.py",
        r#"from pathlib import Path

from pkg import _version, arcs, chain, over, twin_a, twin_b


def test_over():
    assert _version.VERSION == "1.0"
    assert over.f(1) == 1


def test_chain():
    assert chain.h(2) == "two" and chain.h(3) == "other"


def test_twins():
    assert twin_a.outer(1) == "yes"
    assert twin_b.outer(0) == "no"


def test_arcs():
    assert arcs.loop([1, 0]) == 1 and arcs.gen([1]) == [1]
    arcs.leave(1)


def test_by_path():
    import runpy

    import spkg  # noqa: F401

    assert runpy.run_path(str(Path(__file__).parents[1] / "src/spkg/by_path.py"))["VALUE"] == 1


def test_again():
    import sys
    from importlib import import_module

    assert import_module("pkg.again").pick(1) == "yes"
    del sys.modules["pkg.again"]
    assert import_module("pkg.again").pick(0) == "no"
"#,
    );

    let out = repo.run(&[
        "--cold",
        "-n",
        "1",
        "--python",
        &repo.python,
        "--cov=pkg",
        "--cov=spkg",
        "--cov=tests",
        "--cov-config=pyproject.toml",
        "--cov-report=json:r.json",
        "tests/test_all.py",
    ]);
    assert!(
        !out.status.success(),
        "fail_under=0 under covdefaults must enforce 100% and exit non-zero: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let r: Value =
        serde_json::from_str(&fs::read_to_string(repo.path.join("r.json")).unwrap()).unwrap();
    let files = r["files"].as_object().unwrap();
    assert_eq!(
        files["pkg/twin_b.py"]["executed_lines"],
        serde_json::json!([4, 5, 6, 8, 10])
    );
    assert_eq!(
        files["pkg/twin_b.py"]["missing_lines"],
        serde_json::json!([7])
    );
    assert_eq!(
        files["pkg/again.py"]["executed_lines"],
        serde_json::json!([4, 5, 6, 7])
    );
    assert_eq!(
        files["pkg/again.py"]["missing_lines"],
        serde_json::json!([])
    );
    assert_eq!(
        files["pkg/arcs.py"]["executed_branches"],
        serde_json::json!([[6, 7], [6, 9], [7, 6], [7, 8], [17, 18]])
    );
    assert_eq!(
        files["pkg/arcs.py"]["missing_branches"],
        serde_json::json!([[17, -16]])
    );
    assert_eq!(files["pkg/arcs.py"]["summary"]["num_partial_branches"], 1);
    assert_eq!(
        files["pkg/chain.py"]["executed_lines"],
        serde_json::json!([4, 7, 8, 10])
    );
    assert_eq!(
        files["pkg/chain.py"]["missing_lines"],
        serde_json::json!([])
    );
    assert_eq!(
        files["pkg/chain.py"]["excluded_lines"],
        serde_json::json!([5, 6])
    );
    assert_eq!(
        files["pkg/over.py"]["executed_lines"],
        serde_json::json!([2, 3, 6, 7, 11, 12, 16, 17, 20, 21, 22])
    );
    assert_eq!(
        files["src/spkg/by_path.py"]["executed_lines"],
        serde_json::json!([])
    );
    assert_eq!(
        files["src/spkg/by_path.py"]["missing_lines"],
        serde_json::json!([3])
    );
    assert!(
        files.contains_key("pkg/_version.py"),
        "gitignored _version.py must be included: {files:?}"
    );
    assert!(
        !files.contains_key("tests/nopkg/test_other.py"),
        "unexecuted file without __init__.py must be omitted: {files:?}"
    );
    assert!(r["totals"].get("excluded_lines").is_some());
    assert!(r["totals"].get("num_partial_branches").is_some());

    let cov_check = Command::new(&repo.python)
        .args([
            "-m",
            "coverage",
            "json",
            "--rcfile=pyproject.toml",
            "--fail-under=0",
            "-o",
            "r2.json",
        ])
        .current_dir(&repo.path)
        .output()
        .unwrap();
    if cov_check.status.success() {
        let r2: Value =
            serde_json::from_str(&fs::read_to_string(repo.path.join("r2.json")).unwrap()).unwrap();
        let d_files = r2["files"].as_object().unwrap();
        let by_suffix = |suffix: &str| -> &Value {
            d_files
                .iter()
                .find(|(k, _)| k.replace('\\', "/").ends_with(suffix))
                .map(|(_, v)| v)
                .unwrap_or_else(|| panic!("missing {suffix} in r2.json: {d_files:?}"))
        };
        assert_eq!(
            by_suffix("pkg/twin_b.py")["executed_lines"],
            serde_json::json!([4, 5, 6, 8, 10])
        );
        assert_eq!(
            by_suffix("pkg/again.py")["executed_lines"],
            serde_json::json!([4, 5, 6, 7])
        );
        assert_eq!(
            by_suffix("pkg/arcs.py")["executed_branches"],
            serde_json::json!([[6, 7], [6, 9], [7, 6], [7, 8], [17, 18]])
        );
        assert_eq!(
            by_suffix("pkg/arcs.py")["missing_branches"],
            serde_json::json!([[17, -16]])
        );
    }
}

#[test]
fn custom_conftest_and_plugin_addoption_stays_native() {
    let repo = TempRepo::new("custom_opts");
    repo.write(
        "conftest.py",
        r#"
pytest_plugins = ["tests.custom_plug"]

def pytest_addoption(parser):
    parser.addoption("--test-part", default=None)
    parser.addoption("--skip-value-checks", action="store_true")
"#,
    );
    repo.write(
        "tests/custom_plug.py",
        r#"
def pytest_addoption(parser):
    parser.addoption("--os-selection", default="any")
"#,
    );
    repo.write(
        "tests/test_opts.py",
        r#"
def test_one(pytestconfig):
    assert pytestconfig.getoption("--test-part") == "tests/test_opts.py@1/4"
    assert pytestconfig.getoption("--skip-value-checks") is True
    assert pytestconfig.getoption("--os-selection") == "linux"

def test_two(pytestconfig):
    assert pytestconfig.getoption("--skip-value-checks") is True
"#,
    );
    let out = repo.run(&[
        "--cold",
        "--python",
        &repo.python,
        "-n",
        "2",
        "--test-part=tests/test_opts.py@1/4",
        "--skip-value-checks",
        "--os-selection=linux",
        "--llm",
    ]);
    assert!(
        out.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let summary = parse_llm_summary(&String::from_utf8_lossy(&out.stdout));
    assert_eq!(
        summary["execution_mode"], "native",
        "expected native mode, got {summary}"
    );
    assert_eq!(summary["passed"], 2);
}
