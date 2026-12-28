//! Integration tests for bare `--cov <package>` resolution in non-editable
//! virtualenvs, `pytest_runtestloop` coverage tracking, and `python -m ryjin`.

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
        let path = std::env::temp_dir().join(format!(
            "ryjin_ci_dropin_{prefix}_{}_{id}",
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

    fn python_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("python")
    }
}

impl Drop for TempRepo {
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
fn bare_cov_package_resolves_non_editable_wheel_in_plain_and_tox_venv() {
    let repo = TempRepo::new("wheel_cov");
    if !has_pytest_and_coverage(&repo.python) {
        return;
    }

    let ext_base = std::env::temp_dir().join(format!(
        "ryjin_wheel_venv_ext_{}_{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&ext_base);
    fs::create_dir_all(&ext_base).unwrap();
    let venv_dir = ext_base.join("venv");
    let mk_venv = Command::new(&repo.python)
        .args(["-m", "venv", "--system-site-packages"])
        .arg(&venv_dir)
        .output()
        .expect("failed to create venv");
    assert!(
        mk_venv.status.success(),
        "venv creation failed: {}",
        String::from_utf8_lossy(&mk_venv.stderr)
    );
    let vpy = venv_python(&venv_dir);

    let sp_out = Command::new(&vpy)
        .args([
            "-c",
            "import sysconfig; print(sysconfig.get_paths()['purelib'])",
        ])
        .output()
        .expect("failed to query purelib");
    assert!(sp_out.status.success());
    let site_packages = PathBuf::from(String::from_utf8_lossy(&sp_out.stdout).trim());
    let parent_sp_out = Command::new(&repo.python)
        .args([
            "-c",
            "import sysconfig; print(sysconfig.get_paths()['purelib'])",
        ])
        .output()
        .expect("failed to query parent purelib");
    assert!(parent_sp_out.status.success());
    let parent_sp = String::from_utf8_lossy(&parent_sp_out.stdout)
        .trim()
        .to_string();
    fs::write(
        site_packages.join("_ryjin_test_parent.pth"),
        format!("{parent_sp}\n"),
    )
    .unwrap();
    let wheel_pkg = site_packages.join("wheelpkg");
    fs::create_dir_all(&wheel_pkg).unwrap();

    let pkg_init = "def compute(flag: bool) -> int:\n    if flag:\n        return 10\n    return 20\n\n\ndef subproc_helper(x: int) -> int:\n    return x + 1\n";
    fs::write(wheel_pkg.join("__init__.py"), pkg_init).unwrap();
    repo.write("src/wheelpkg/__init__.py", pkg_init);
    repo.write(
        "tests/test_wheelpkg.py",
        "import subprocess, sys\nimport wheelpkg\n\n\ndef test_inproc():\n    assert wheelpkg.compute(True) == 10\n    assert wheelpkg.compute(False) == 20\n\n\ndef test_subproc():\n    out = subprocess.check_output(\n        [sys.executable, '-c', 'import wheelpkg; print(wheelpkg.subproc_helper(4))'],\n        text=True,\n    )\n    assert out.strip() == '5'\n",
    );

    // Case 1: Plain external venv without `[tool.coverage.paths]`.
    let cov_json_1 = repo.path.join("cov_plain.json");
    let run_1 = Command::new(TempRepo::bin())
        .arg("--root")
        .arg(&repo.path)
        .args([
            "--cold",
            "--python",
            &vpy.to_string_lossy(),
            "-n",
            "1",
            "--cov",
            "wheelpkg",
            "--cov-branch",
            "--cov-fail-under=0",
            &format!("--cov-report=json:{}", cov_json_1.display()),
            "tests/test_wheelpkg.py",
        ])
        .stdin(Stdio::null())
        .output()
        .expect("failed to run ryjin plain wheel cov");
    let out_1 = String::from_utf8_lossy(&run_1.stdout);
    let err_1 = String::from_utf8_lossy(&run_1.stderr);
    assert!(
        run_1.status.success(),
        "plain wheel cov failed:\nstdout:\n{out_1}\nstderr:\n{err_1}"
    );
    assert!(
        !err_1.contains("no-data-collected"),
        "expected wheel coverage data, got stderr:\n{err_1}"
    );
    let j1: Value = serde_json::from_slice(&fs::read(&cov_json_1).unwrap()).unwrap();
    let files_1 = j1["files"].as_object().unwrap();
    assert_eq!(
        files_1.len(),
        1,
        "expected single wheelpkg file without src double-counting: {files_1:?}"
    );
    let (k1, v1) = files_1.iter().next().unwrap();
    assert!(
        k1.contains("site-packages/wheelpkg/__init__.py"),
        "unexpected coverage key: {k1}"
    );
    assert_eq!(
        v1["summary"]["missing_lines"].as_u64(),
        Some(0),
        "expected 0 missing lines in wheelpkg: {v1}"
    );
    assert_eq!(
        v1["summary"]["missing_branches"].as_u64(),
        Some(0),
        "expected 0 missing branches in wheelpkg: {v1}"
    );

    // Case 2: Symlinked `.tox/py-test` with `[tool.coverage.paths]` remapping to `src`.
    #[cfg(unix)]
    {
        repo.write(
            "pyproject.toml",
            "[tool.coverage.paths]\nsource = [\"src\", \".tox*/*/lib/python*/site-packages\"]\n",
        );
        let tox_dir = repo.path.join(".tox");
        fs::create_dir_all(&tox_dir).unwrap();
        let tox_venv = tox_dir.join("py-test");
        std::os::unix::fs::symlink(&venv_dir, &tox_venv).unwrap();
        let tox_py = venv_python(&tox_venv);
        let cov_json_2 = repo.path.join("cov_tox.json");
        let run_2 = Command::new(TempRepo::bin())
            .arg("--root")
            .arg(&repo.path)
            .args([
                "--cold",
                "--python",
                &tox_py.to_string_lossy(),
                "-n",
                "1",
                "--cov",
                "wheelpkg",
                "--cov-branch",
                "--cov-fail-under=0",
                &format!("--cov-report=json:{}", cov_json_2.display()),
                "tests/test_wheelpkg.py",
            ])
            .stdin(Stdio::null())
            .output()
            .expect("failed to run ryjin tox wheel cov");
        let out_2 = String::from_utf8_lossy(&run_2.stdout);
        let err_2 = String::from_utf8_lossy(&run_2.stderr);
        assert!(
            run_2.status.success(),
            "tox wheel cov failed:\nstdout:\n{out_2}\nstderr:\n{err_2}"
        );
        let j2: Value = serde_json::from_slice(&fs::read(&cov_json_2).unwrap()).unwrap();
        let files_2 = j2["files"].as_object().unwrap();
        assert_eq!(
            files_2.len(),
            1,
            "expected single remapped src/wheelpkg entry: {files_2:?}"
        );
        let (k2, v2) = files_2.iter().next().unwrap();
        assert!(
            k2.ends_with("src/wheelpkg/__init__.py"),
            "expected remapped src/ key, got: {k2}"
        );
        assert_eq!(
            v2["summary"]["missing_lines"].as_u64(),
            Some(0),
            "expected 0 missing lines in remapped wheelpkg: {v2}"
        );
        assert_eq!(
            v2["summary"]["missing_branches"].as_u64(),
            Some(0),
            "expected 0 missing branches in remapped wheelpkg: {v2}"
        );
    }

    let _ = fs::remove_dir_all(&ext_base);
}

#[test]
fn pytest_runtestloop_hooks_record_coverage_in_serial_and_parallel_modes() {
    let repo = TempRepo::new("rtl_cov");
    if !has_pytest(&repo.python) {
        return;
    }

    repo.write(
        "tests/conftest.py",
        "import pytest\n\ndef pytest_runtestloop(session):\n    marker = 1\n    _ = marker\n    return None\n\nclass LoopPlugin:\n    @pytest.hookimpl(wrapper=True)\n    def pytest_runtestloop(self, session):\n        before_val = 2\n        _ = before_val\n        res = yield\n        after_val = 3\n        _ = after_val\n        return res\n\ndef pytest_configure(config):\n    config.pluginmanager.register(LoopPlugin(), name='loop_cov_plugin')\n",
    );
    repo.write(
        "tests/test_sample.py",
        "def test_a():\n    assert 1 + 1 == 2\n\ndef test_b():\n    assert 2 + 2 == 4\n",
    );

    for workers in ["0", "2"] {
        let cov_json = repo.path.join(format!("cov_w{workers}.json"));
        let out = Command::new(TempRepo::bin())
            .arg("--root")
            .arg(&repo.path)
            .args([
                "--cold",
                "--python",
                &repo.python,
                "-n",
                workers,
                "--cov",
                "tests",
                "--cov-branch",
                "--cov-fail-under=0",
                &format!("--cov-report=json:{}", cov_json.display()),
                "tests/test_sample.py",
            ])
            .stdin(Stdio::null())
            .output()
            .expect("failed to run ryjin runtestloop cov");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "workers={workers} failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        let data: Value = serde_json::from_slice(&fs::read(&cov_json).unwrap()).unwrap();
        let entry = data["files"]
            .as_object()
            .unwrap()
            .iter()
            .find(|(k, _)| k.ends_with("tests/conftest.py"))
            .map(|(_, v)| v)
            .expect("expected tests/conftest.py in coverage JSON");
        let exec_lines: Vec<u64> = entry["executed_lines"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_u64)
            .collect();
        for expected in [4u64, 6, 11, 13, 14, 16] {
            assert!(
                exec_lines.contains(&expected),
                "workers={workers}: expected conftest line {expected} executed, got {exec_lines:?}"
            );
        }
    }
}

#[test]
fn python_module_entrypoint_and_main_forward_python_and_exit_codes() {
    let repo = TempRepo::new("py_entry");
    if !has_pytest(&repo.python) {
        return;
    }

    let py_dir = TempRepo::python_dir();
    let bin = TempRepo::bin();

    // 1. `python -m ryjin --version`
    let ver = Command::new(&repo.python)
        .args(["-m", "ryjin", "--version"])
        .env("PYTHONPATH", &py_dir)
        .env("RYJIN_BIN", &bin)
        .output()
        .expect("failed to run python -m ryjin --version");
    assert!(
        ver.status.success(),
        "python -m ryjin --version failed: {}",
        String::from_utf8_lossy(&ver.stderr)
    );
    assert!(
        String::from_utf8_lossy(&ver.stdout).contains("ryjin "),
        "unexpected version output: {}",
        String::from_utf8_lossy(&ver.stdout)
    );

    // 2. `python -m ryjin` pass (0) and fail (1) exit codes
    repo.write("tests/test_ok.py", "def test_ok():\n    assert True\n");
    repo.write("tests/test_fail.py", "def test_fail():\n    assert False\n");

    let ok_run = Command::new(&repo.python)
        .args([
            "-m",
            "ryjin",
            "--root",
            &repo.path.to_string_lossy(),
            "--cold",
            "tests/test_ok.py",
        ])
        .env("PYTHONPATH", &py_dir)
        .env("RYJIN_BIN", &bin)
        .output()
        .expect("failed to run python -m ryjin ok");
    assert_eq!(
        ok_run.status.code(),
        Some(0),
        "expected exit 0, stdout={} stderr={}",
        String::from_utf8_lossy(&ok_run.stdout),
        String::from_utf8_lossy(&ok_run.stderr)
    );

    let fail_run = Command::new(&repo.python)
        .args([
            "-m",
            "ryjin",
            "--root",
            &repo.path.to_string_lossy(),
            "--cold",
            "tests/test_fail.py",
        ])
        .env("PYTHONPATH", &py_dir)
        .env("RYJIN_BIN", &bin)
        .output()
        .expect("failed to run python -m ryjin fail");
    assert_eq!(fail_run.status.code(), Some(1));

    // 3. `ryjin.main()` injects un-dereferenced `--python` only when needed.
    let check_py = r#"
import os, subprocess, sys
from unittest.mock import patch
import ryjin

seen = []
def fake_run(cmd, check=False):
    seen.append(list(cmd))
    return subprocess.CompletedProcess(cmd, 0)

with patch.object(ryjin.subprocess, "run", side_effect=fake_run):
    assert ryjin.main(["--version"], binary=sys.executable) == 0
    assert ryjin.main(["tests/test_ok.py"], binary=sys.executable) == 0
    assert ryjin.main(["--python", "/custom/py", "tests/test_ok.py"], binary=sys.executable) == 0

assert "--python" not in seen[0], seen[0]
assert seen[1][1:3] == ["--python", os.path.abspath(sys.executable)], seen[1]
assert seen[2].count("--python") == 1 and seen[2][2] == "/custom/py", seen[2]
"#;
    let check = Command::new(&repo.python)
        .args(["-c", check_py])
        .env("PYTHONPATH", &py_dir)
        .output()
        .expect("failed to verify ryjin.main argv handling");
    assert!(
        check.status.success(),
        "ryjin.main argv check failed: {}",
        String::from_utf8_lossy(&check.stderr)
    );
}
