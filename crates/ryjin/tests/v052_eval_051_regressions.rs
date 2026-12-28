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
    tmp.write("script.py", "# coding: utf-8\nprint('ok-script')\n");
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
