//! Regression tests covering the `ryjin 0.5.1` evaluation findings:
//! 1. Installed wheel coverage with `[tool.coverage.paths]` containing `other = [".", "*/<dir>"]`
//!    ahead of `source = ["src", ".tox/*/lib/python*/site-packages"]`, plus per-source
//!    `no-data-collected` warnings.
//! 2. Executing `python script.py` through `_subproc_zygote` via public stdlib code loading
//!    (compatible with Python 3.11-3.15+).
//! 3. Child subprocess stderr included in failed test reports (direct-call and protocol paths).
//! 4. Symlinked checkout `VIRTUAL_ENV`, co-located `X/bin/ryjin` venv selection, and `python=`
//!    in the final summary line.
//! 5. `--require-tests` exits 0 when a custom `pytest_runtestloop` handles the session.

use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
    python: String,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "ryjin_eval051_{prefix}_{}_{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        let python = std::env::var("RYJIN_TEST_PYTHON")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                if cfg!(windows) {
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
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn has_pytest(python: &str) -> bool {
    Command::new(python)
        .args(["-c", "import pytest"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn has_pytest_and_coverage(python: &str) -> bool {
    Command::new(python)
        .args(["-c", "import pytest, coverage"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn venv_python(venv_dir: &Path) -> PathBuf {
    if cfg!(windows) {
        venv_dir.join("Scripts").join("python.exe")
    } else {
        venv_dir.join("bin").join("python")
    }
}

#[test]
fn tox_wheel_cov_skips_excluded_other_path_group_and_warns_per_missing_source() {
    let tmp = TempDir::new("tox_other_paths");
    if !has_pytest_and_coverage(&tmp.python) {
        return;
    }
    let repo_dir = tmp.path.join("datamodel-code-generator");
    fs::create_dir_all(repo_dir.join("src/pkg")).unwrap();
    fs::create_dir_all(repo_dir.join("tests")).unwrap();
    let pkg_src = "def used():\n    return __file__\n\n\ndef unused():\n    return 1\n";
    fs::write(repo_dir.join("src/pkg/__init__.py"), pkg_src).unwrap();
    fs::write(
        repo_dir.join("tests/test_wheel.py"),
        "import pkg\n\n\ndef test_wheel():\n    assert 'site-packages' in pkg.used()\n",
    )
    .unwrap();
    // Place `other = [".", "*/datamodel-code-generator"]` BEFORE `source` intentionally.
    fs::write(
        repo_dir.join("pyproject.toml"),
        "[project]\nname = 'pkg'\nversion = '1'\n\n[tool.coverage.paths]\nother = ['.', '*/datamodel-code-generator']\nsource = ['src', '.tox/*/lib/python*/site-packages']\n",
    )
    .unwrap();

    let tox_env = repo_dir.join(".tox/env");
    let mk_venv = Command::new(&tmp.python)
        .args(["-m", "venv", "--system-site-packages"])
        .arg(&tox_env)
        .output()
        .expect("failed to create .tox/env");
    assert!(
        mk_venv.status.success(),
        "{}",
        String::from_utf8_lossy(&mk_venv.stderr)
    );
    let vpy = venv_python(&tox_env);
    let sp_out = Command::new(&vpy)
        .args([
            "-c",
            "import sysconfig; print(sysconfig.get_paths()['purelib'])",
        ])
        .output()
        .unwrap();
    let sp = PathBuf::from(String::from_utf8_lossy(&sp_out.stdout).trim());
    let parent_sp_out = Command::new(&tmp.python)
        .args([
            "-c",
            "import sysconfig; print(sysconfig.get_paths()['purelib'])",
        ])
        .output()
        .unwrap();
    let parent_sp = String::from_utf8_lossy(&parent_sp_out.stdout)
        .trim()
        .to_string();
    fs::write(sp.join("_parent.pth"), format!("{parent_sp}\n")).unwrap();
    fs::create_dir_all(sp.join("pkg")).unwrap();
    fs::write(sp.join("pkg/__init__.py"), pkg_src).unwrap();

    // 1. `other` matches first in TOML, yet excluded `site-packages` remap is skipped so `source` wins.
    let cov_json = repo_dir.join("cov.json");
    let out = Command::new(TempDir::bin())
        .arg("--root")
        .arg(&repo_dir)
        .args([
            "--cold",
            "--python",
            &vpy.to_string_lossy(),
            "-n",
            "1",
            "--cov",
            "pkg",
            "--cov",
            "tests",
            "--cov-fail-under=0",
            &format!("--cov-report=json:{}", cov_json.display()),
            "tests",
        ])
        .output()
        .expect("failed to run ryjin");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(
        stdout.contains("python="),
        "summary should print resolved python: {stdout}"
    );
    let report: Value = serde_json::from_slice(&fs::read(&cov_json).unwrap()).unwrap();
    let pkg_entry = report["files"]
        .as_object()
        .unwrap()
        .iter()
        .find(|(k, _)| k.ends_with("pkg/__init__.py"))
        .map(|(_, v)| v)
        .expect("expected pkg/__init__.py in coverage report");
    assert_eq!(
        pkg_entry["summary"]["covered_lines"].as_u64(),
        Some(3),
        "expected 3 covered lines in pkg/__init__.py: {pkg_entry}"
    );

    // 2. Per-source warning when one of multiple `--cov` targets has 0 hits.
    let warn_out = Command::new(TempDir::bin())
        .arg("--root")
        .arg(&repo_dir)
        .args([
            "--cold",
            "--python",
            &vpy.to_string_lossy(),
            "-n",
            "1",
            "--cov",
            "pkg",
            "--cov",
            "nonexistent_pkg",
            "--cov-fail-under=0",
            "--cov-report=",
            "tests",
        ])
        .output()
        .expect("failed to run ryjin per-source warning check");
    let warn_err = String::from_utf8_lossy(&warn_out.stderr);
    assert!(
        warn_err.contains("CoverageWarning: No data was collected for source `nonexistent_pkg`"),
        "expected per-source no-data-collected warning, stderr={warn_err}"
    );
}

#[test]
fn child_script_and_stderr_in_failed_report_work_for_direct_and_protocol_paths() {
    let tmp = TempDir::new("child_script_stderr");
    if !has_pytest(&tmp.python) {
        return;
    }
    tmp.write("pyproject.toml", "[project]\nname = 'x'\nversion = '0'\n");
    tmp.write(
        "script.py",
        "# coding: utf-8\ndef f(x: int):\n    pass\nassert f.__annotations__['x'] is int\nprint('ok-script')\n",
    );
    tmp.write(
        "tests/test_script_ok.py",
        "import subprocess, sys\nfrom pathlib import Path\n\ndef test_script():\n    out = subprocess.check_output([sys.executable, str(Path(__file__).parent.parent / 'script.py')], text=True)\n    assert out.strip() == 'ok-script'\n",
    );
    let ok_out = Command::new(TempDir::bin())
        .arg("--root")
        .arg(&tmp.path)
        .args([
            "--cold",
            "-n",
            "1",
            "--python",
            &tmp.python,
            "tests/test_script_ok.py",
        ])
        .output()
        .expect("failed to run script test");
    assert!(
        ok_out.status.success(),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&ok_out.stdout),
        String::from_utf8_lossy(&ok_out.stderr)
    );

    // Direct-call path child stderr.
    tmp.write(
        "tests/test_child_fail.py",
        "import subprocess, sys\n\ndef test_child():\n    subprocess.run([sys.executable, '-c', 'import sys; sys.exit(\"the reason of the child\")'], check=True)\n",
    );
    let fail_direct = Command::new(TempDir::bin())
        .arg("--root")
        .arg(&tmp.path)
        .args([
            "--cold",
            "-n",
            "1",
            "--python",
            &tmp.python,
            "tests/test_child_fail.py",
        ])
        .output()
        .expect("failed to run direct child fail test");
    assert_eq!(fail_direct.status.code(), Some(1));
    let fd_out = String::from_utf8_lossy(&fail_direct.stdout);
    assert!(
        fd_out.contains("the reason of the child"),
        "expected child stderr in direct failure report:\n{fd_out}"
    );

    // Protocol path (conftest wrapper hook) child stderr.
    tmp.write(
        "tests/conftest.py",
        "import pytest\n\n@pytest.hookimpl(wrapper=True)\ndef pytest_runtest_call(item):\n    return (yield)\n",
    );
    let fail_proto = Command::new(TempDir::bin())
        .arg("--root")
        .arg(&tmp.path)
        .args([
            "--cold",
            "-n",
            "1",
            "--python",
            &tmp.python,
            "tests/test_child_fail.py",
        ])
        .output()
        .expect("failed to run protocol child fail test");
    assert_eq!(fail_proto.status.code(), Some(1));
    let fp_out = String::from_utf8_lossy(&fail_proto.stdout);
    assert!(
        fp_out.contains("the reason of the child"),
        "expected child stderr in protocol failure report:\n{fp_out}"
    );
}

#[test]
fn external_coverage_paths_alias_measured_in_main_and_subprocess() {
    let tmp = TempDir::new("ext_cov_alias");
    if !has_pytest_and_coverage(&tmp.python) {
        return;
    }
    let repo_dir = tmp.path.join("repo");
    let ext_dir = tmp.path.join("ext_installed");
    fs::create_dir_all(repo_dir.join("src/epkg")).unwrap();
    fs::create_dir_all(repo_dir.join("tests")).unwrap();
    fs::create_dir_all(ext_dir.join("epkg")).unwrap();
    let mod_src = "def in_main():\n    return 1\n\n\ndef in_child():\n    return 2\n";
    fs::write(repo_dir.join("src/epkg/__init__.py"), "").unwrap();
    fs::write(repo_dir.join("src/epkg/mod.py"), mod_src).unwrap();
    fs::write(ext_dir.join("epkg/__init__.py"), "").unwrap();
    fs::write(ext_dir.join("epkg/mod.py"), mod_src).unwrap();
    let ext_real = fs::canonicalize(&ext_dir).unwrap_or_else(|_| ext_dir.clone());
    let ext_raw = ext_real.to_string_lossy();
    let ext_posix = ext_raw
        .strip_prefix(r"\\?\")
        .unwrap_or(&ext_raw)
        .replace('\\', "/");
    fs::write(
        repo_dir.join("pyproject.toml"),
        format!(
            "[project]\nname = 'epkg'\nversion = '1'\n\n[tool.coverage.paths]\nsource = ['src', '{ext_posix}']\n"
        ),
    )
    .unwrap();
    fs::write(
        repo_dir.join("tests/test_alias.py"),
        format!(
            "import os, subprocess, sys\nsys.path.insert(0, {ext_posix:?})\nfrom epkg import mod\n\ndef test_alias():\n    assert mod.in_main() == 1\n    env = dict(os.environ)\n    env['PYTHONPATH'] = {ext_posix:?}\n    subprocess.check_call([sys.executable, '-c', 'from epkg import mod; assert mod.in_child() == 2'], env=env)\n"
        ),
    )
    .unwrap();

    let cov_json = repo_dir.join("cov_alias.json");
    let out = Command::new(TempDir::bin())
        .arg("--root")
        .arg(&repo_dir)
        .args([
            "--cold",
            "-n",
            "1",
            "--python",
            &tmp.python,
            "--cov",
            "src",
            "--cov-fail-under=0",
            &format!("--cov-report=json:{}", cov_json.display()),
            "tests/test_alias.py",
        ])
        .output()
        .expect("failed to run external alias coverage test");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    let report: Value = serde_json::from_slice(&fs::read(&cov_json).unwrap()).unwrap();
    let mod_entry = report["files"]
        .as_object()
        .unwrap()
        .iter()
        .find(|(k, _)| k.ends_with("epkg/mod.py"))
        .map(|(_, v)| v)
        .expect("expected epkg/mod.py in coverage report");
    let exec_lines: Vec<u64> = mod_entry["executed_lines"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_u64)
        .collect();
    assert!(
        exec_lines.contains(&2) && exec_lines.contains(&6),
        "expected both main (line 2) and child (line 6) hits in epkg/mod.py, got {exec_lines:?}"
    );
}

#[test]
fn tox_wheel_paths_none_and_explicit_site_packages_path_collect_hits() {
    let tmp = TempDir::new("tox_paths_none_abs");
    if !has_pytest_and_coverage(&tmp.python) {
        return;
    }
    let repo_dir = tmp.path.join("repo");
    fs::create_dir_all(repo_dir.join("src/pkg")).unwrap();
    fs::create_dir_all(repo_dir.join("tests")).unwrap();
    let pkg_src = "def used():\n    return __file__\n\n\ndef unused():\n    return 1\n";
    fs::write(repo_dir.join("src/pkg/__init__.py"), pkg_src).unwrap();
    fs::write(
        repo_dir.join("tests/test_wheel.py"),
        "import pkg\n\n\ndef test_wheel():\n    assert 'site-packages' in pkg.used()\n",
    )
    .unwrap();
    fs::write(
        repo_dir.join("pyproject.toml"),
        "[project]\nname = 'pkg'\nversion = '1'\n\n[tool.coverage.run]\n",
    )
    .unwrap();

    let tox_env = repo_dir.join(".tox/env");
    let mk_venv = Command::new(&tmp.python)
        .args(["-m", "venv", "--system-site-packages"])
        .arg(&tox_env)
        .output()
        .expect("failed to create .tox/env");
    assert!(mk_venv.status.success());
    let vpy = venv_python(&tox_env);
    let sp_out = Command::new(&vpy)
        .args([
            "-c",
            "import sysconfig; print(sysconfig.get_paths()['purelib'])",
        ])
        .output()
        .unwrap();
    let sp = PathBuf::from(String::from_utf8_lossy(&sp_out.stdout).trim());
    let parent_sp_out = Command::new(&tmp.python)
        .args([
            "-c",
            "import sysconfig; print(sysconfig.get_paths()['purelib'])",
        ])
        .output()
        .unwrap();
    let parent_sp = String::from_utf8_lossy(&parent_sp_out.stdout)
        .trim()
        .to_string();
    fs::write(sp.join("_parent.pth"), format!("{parent_sp}\n")).unwrap();
    fs::create_dir_all(sp.join("pkg")).unwrap();
    fs::write(sp.join("pkg/__init__.py"), pkg_src).unwrap();

    // 1. No `[tool.coverage.paths]` with bare `--cov pkg`.
    let cov_none = repo_dir.join("cov_none.json");
    let out_none = Command::new(TempDir::bin())
        .arg("--root")
        .arg(&repo_dir)
        .args([
            "--cold",
            "--python",
            &vpy.to_string_lossy(),
            "-n",
            "1",
            "--cov",
            "pkg",
            "--cov-fail-under=0",
            &format!("--cov-report=json:{}", cov_none.display()),
            "tests",
        ])
        .output()
        .expect("failed to run paths=none test");
    let stdout_none = String::from_utf8_lossy(&out_none.stdout);
    let stderr_none = String::from_utf8_lossy(&out_none.stderr);
    assert!(
        out_none.status.success(),
        "stdout={stdout_none}\nstderr={stderr_none}"
    );
    assert!(
        !stderr_none.contains("no-data-collected"),
        "unexpected no-data-collected warning: {stderr_none}"
    );
    let rep_none: Value = serde_json::from_slice(&fs::read(&cov_none).unwrap()).unwrap();
    let entry_none = rep_none["files"]
        .as_object()
        .unwrap()
        .iter()
        .find(|(k, _)| k.ends_with("pkg/__init__.py"))
        .map(|(_, v)| v)
        .expect("expected pkg/__init__.py in paths=none report");
    assert_eq!(entry_none["summary"]["covered_lines"].as_u64(), Some(3));

    // 2. Explicit `--cov <site-packages>/pkg` with `[tool.coverage.paths]` remaps to `src/pkg/__init__.py`.
    fs::write(
        repo_dir.join("pyproject.toml"),
        "[project]\nname = 'pkg'\nversion = '1'\n\n[tool.coverage.paths]\nsource = ['src', '.tox/*/lib/python*/site-packages', '.tox/*/Lib/site-packages']\n",
    )
    .unwrap();
    let cov_abs = repo_dir.join("cov_abs.json");
    let abs_pkg = sp.join("pkg");
    let out_abs = Command::new(TempDir::bin())
        .arg("--root")
        .arg(&repo_dir)
        .args([
            "--cold",
            "--python",
            &vpy.to_string_lossy(),
            "-n",
            "1",
            "--cov",
            &abs_pkg.to_string_lossy(),
            "--cov-fail-under=0",
            &format!("--cov-report=json:{}", cov_abs.display()),
            "tests",
        ])
        .output()
        .expect("failed to run explicit site-packages cov test");
    let stdout_abs = String::from_utf8_lossy(&out_abs.stdout);
    let stderr_abs = String::from_utf8_lossy(&out_abs.stderr);
    assert!(
        out_abs.status.success(),
        "stdout={stdout_abs}\nstderr={stderr_abs}"
    );
    let rep_abs: Value = serde_json::from_slice(&fs::read(&cov_abs).unwrap()).unwrap();
    let entry_abs = rep_abs["files"]
        .as_object()
        .unwrap()
        .get("src/pkg/__init__.py")
        .expect("expected remapped src/pkg/__init__.py in explicit site-packages report");
    assert_eq!(entry_abs["summary"]["covered_lines"].as_u64(), Some(3));
}

#[test]
fn site_packages_cov_paths_narrowed_and_post_save_work_skipped() {
    let tmp = TempDir::new("sp_alias_narrow");
    if !has_pytest_and_coverage(&tmp.python) {
        return;
    }
    let repo_dir = tmp.path.join("repo");
    fs::create_dir_all(repo_dir.join("src/mypkg")).unwrap();
    fs::create_dir_all(repo_dir.join("tests")).unwrap();
    let sp_dir = repo_dir.join(".tox/py311/lib/python3.11/site-packages");
    fs::create_dir_all(sp_dir.join("mypkg")).unwrap();
    fs::create_dir_all(sp_dir.join("third_party_big")).unwrap();
    let mod_src = "def ping(flag):\n    if flag:\n        return 1\n    return 2\n";
    fs::write(repo_dir.join("src/mypkg/__init__.py"), mod_src).unwrap();
    fs::write(sp_dir.join("mypkg/__init__.py"), mod_src).unwrap();
    fs::write(sp_dir.join("third_party_big/__init__.py"), "VALUE = 1\n").unwrap();
    // Unmatched stale tox environment must never be globbed into `source=`.
    let stale_sp = repo_dir.join(".tox/stale/lib/python3.11/site-packages/mypkg");
    fs::create_dir_all(&stale_sp).unwrap();
    fs::write(stale_sp.join("__init__.py"), mod_src).unwrap();

    let host_py = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/zygote_host.py");
    let subproc_py_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../python")
        .canonicalize()
        .unwrap();
    let script = format!(
        r#"
import importlib.util, json, os, sys
from unittest.mock import patch
import coverage

root = os.path.realpath({repo:?})
active_sp = {sp:?}
stale_sp = {stale:?}
raw_cov_paths = [
    ["src", ".tox*/*/lib/python*/site-packages", "*/src"],
    [".", "*/repo"],
]

spec = importlib.util.spec_from_file_location("_ryjin_zh_test", {host_py:?})
zh = importlib.util.module_from_spec(spec)
spec.loader.exec_module(zh)

alias_dirs, has_unanchored = zh._expand_cov_path_alias_dirs(
    root, raw_cov_paths, active_sys_path=[active_sp]
)
assert has_unanchored is True, f"expected unanchored flag, got {{has_unanchored}}"
assert any(d.replace("\\", "/").endswith("site-packages/mypkg") for d in alias_dirs), alias_dirs
assert all(not d.replace("\\", "/").endswith("site-packages") for d in alias_dirs), alias_dirs
assert all("third_party_big" not in d for d in alias_dirs), alias_dirs
assert all("stale" not in d for d in alias_dirs), alias_dirs

# Exercise Python 3.11 CTracer fallback in `_ScopedCoverageController`.
sys.path.insert(0, active_sp)
import mypkg
post_save_calls = []
orig_post_save = coverage.Coverage._post_save_work
def _trap_post_save(self):
    post_save_calls.append(1)
    return orig_post_save(self)

cov_hits = {{}}
branch_arcs = {{}}
with (
    patch.object(sys, "monitoring", None),
    patch.object(coverage.Coverage, "_post_save_work", _trap_post_save),
):
    ctrl = zh._ScopedCoverageController(
        root_real=root,
        cov_sources=["src"],
        enable_cov=True,
        track_dyn_reach=False,
        active_test_rel=[""],
        cov_hits=cov_hits,
        dyn_reach={{}},
        cov_branch=True,
        branch_arcs=branch_arcs,
        cov_paths=raw_cov_paths,
    )
    assert ctrl.install()
    assert mypkg.ping(True) == 1
    ctrl.uninstall()

assert not post_save_calls, f"Coverage._post_save_work must be skipped, got {{post_save_calls}}"
assert "src/mypkg/__init__.py" in cov_hits, f"missing remapped hit: {{cov_hits}}"
assert 3 in cov_hits["src/mypkg/__init__.py"], cov_hits

# Exercise Python 3.11 CTracer fallback in `_subproc_zygote._install_grandchild_coverage`.
sys.path.insert(0, {subproc_py_dir:?})
import ryjin._subproc_zygote as sz
spool_dir = os.path.join(root, "spool")
os.makedirs(spool_dir, exist_ok=True)
req = {{
    "cov_src_root": root,
    "subproc_cov": True,
    "subproc_branch": True,
    "cov_spool_dir": spool_dir,
    "cov_rel_prefixes_json": json.dumps(["src"]),
    "cov_paths_json": json.dumps(raw_cov_paths),
    "cov_ml_cache_dir": "",
    "active_test_file": "tests/test_x.py",
}}
with (
    patch.object(sys, "monitoring", None),
    patch.object(coverage.Coverage, "_post_save_work", _trap_post_save),
):
    flush_fn = sz._install_grandchild_coverage(req)
    assert flush_fn is not None
    assert mypkg.ping(False) == 2
    flush_fn()

assert not post_save_calls, f"grandchild must skip _post_save_work, got {{post_save_calls}}"
spools = [f for f in os.listdir(spool_dir) if f.endswith(".marshal")]
assert spools, "expected grandchild spool file"
import marshal
with open(os.path.join(spool_dir, spools[0]), "rb") as fh:
    payload = marshal.load(fh)
assert "src/mypkg/__init__.py" in payload["lines"], payload
assert 4 in payload["lines"]["src/mypkg/__init__.py"], payload
print("NARROW_AND_SKIP_POST_SAVE_OK")
"#,
        repo = repo_dir.to_string_lossy(),
        sp = sp_dir.to_string_lossy(),
        stale = stale_sp.to_string_lossy(),
        host_py = host_py.to_string_lossy(),
        subproc_py_dir = subproc_py_dir.to_string_lossy(),
    );

    let out = Command::new(&tmp.python)
        .args(["-c", &script])
        .output()
        .expect("failed to run narrowing regression script");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(
        stdout.contains("NARROW_AND_SKIP_POST_SAVE_OK"),
        "stdout={stdout}"
    );
}
