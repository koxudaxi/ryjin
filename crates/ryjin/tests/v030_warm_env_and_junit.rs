//! Integration tests for warm namespace-package eviction, environment variable isolation,
//! PWD redaction safety, and direct-call/symbolic parametrize fast paths with JUnit/CTRF output.

use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempRepo {
    path: PathBuf,
    basetemp_root: PathBuf,
    run_seq: AtomicU64,
    python: String,
    stop_daemon: bool,
}

impl TempRepo {
    fn new(prefix: &str, stop_daemon: bool) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("ryjin_pr2_{prefix}_{}_{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        let basetemp_root =
            std::env::temp_dir().join(format!("ryjin_pr2_bt_{prefix}_{}_{id}", std::process::id()));
        let _ = fs::remove_dir_all(&basetemp_root);
        fs::create_dir_all(&basetemp_root).unwrap();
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
            basetemp_root,
            run_seq: AtomicU64::new(0),
            python,
            stop_daemon,
        }
    }

    fn next_basetemp(&self) -> PathBuf {
        self.basetemp_root
            .join(format!("r{}", self.run_seq.fetch_add(1, Ordering::Relaxed)))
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

    fn run_with_env(&self, args: &[&str], extra_env: &[(&str, &str)]) -> std::process::Output {
        let mut cmd = Command::new(Self::bin());
        cmd.arg("--root").arg(&self.path);
        if args.first().copied() != Some("daemon")
            && !args
                .iter()
                .any(|a| *a == "--basetemp" || a.starts_with("--basetemp="))
        {
            cmd.arg("--basetemp").arg(self.next_basetemp());
        }
        cmd.args(args).stdin(Stdio::null());
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.output().expect("failed to run ryjin")
    }

    fn run(&self, args: &[&str]) -> std::process::Output {
        self.run_with_env(args, &[])
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        if self.stop_daemon {
            let _ = Command::new(Self::bin())
                .arg("--root")
                .arg(&self.path)
                .args(["daemon", "stop"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        let _ = fs::remove_dir_all(&self.path);
        let _ = fs::remove_dir_all(&self.basetemp_root);
    }
}

#[test]
fn warm_daemon_evicts_nested_namespace_packages_after_source_edit() {
    let repo = TempRepo::new("warm_ns", true);
    repo.write(
        "pyproject.toml",
        "[tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
    );
    repo.write("src/pk/__init__.py", "");
    repo.write("src/pk/a.py", "def value():\n    return 1\n");
    repo.write("tests/__init__.py", "");
    repo.write(
        "tests/conftest.py",
        "from pk.a import value\n\ndef helper():\n    return value()\n",
    );
    repo.write("tests/data/__init__.py", "");
    repo.write("tests/data/python/helper.py", "NAME = 'x'\n");
    repo.write("tests/sub/__init__.py", "");
    repo.write(
        "tests/sub/test_s.py",
        "from tests.conftest import helper\nfrom tests.data.python.helper import NAME\n\ndef test_one():\n    assert (helper(), NAME) == (1, 'x')\n",
    );

    let first = repo.run(&[
        "--warm",
        "-n",
        "1",
        "--python",
        &repo.python,
        "tests/sub/test_s.py::test_one",
    ]);
    assert!(
        first.status.success(),
        "initial warm run failed: stdout={} stderr={}",
        String::from_utf8_lossy(&first.stdout),
        String::from_utf8_lossy(&first.stderr)
    );

    repo.write("src/pk/a.py", "def value():\n    return 1\n# edit\n");

    let second = repo.run(&[
        "--warm",
        "-n",
        "1",
        "--python",
        &repo.python,
        "tests/sub/test_s.py::test_one",
    ]);
    assert!(
        second.status.success(),
        "post-edit single-nodeid warm run failed: stdout={} stderr={}",
        String::from_utf8_lossy(&second.stdout),
        String::from_utf8_lossy(&second.stderr)
    );

    let third = repo.run(&[
        "--warm",
        "-n",
        "1",
        "--python",
        &repo.python,
        "tests/sub/test_s.py",
    ]);
    assert!(
        third.status.success(),
        "post-edit module warm run failed: stdout={} stderr={}",
        String::from_utf8_lossy(&third.stdout),
        String::from_utf8_lossy(&third.stderr)
    );
}

#[test]
fn internal_pytest_and_ryjin_env_vars_do_not_leak_into_tests() {
    let repo = TempRepo::new("env_leak", true);
    repo.write("pyproject.toml", "[tool.pytest.ini_options]\n");
    repo.write(
        "test_env.py",
        r#"import os
import subprocess
import sys

def test_no_internal_env_leak():
    leaked = sorted(k for k in os.environ if k.startswith(("PYTEST_", "RYJIN_")))
    assert leaked == [], f"unexpected leaked env vars: {leaked}"
"#,
    );

    let cold_n1 = Command::new(TempRepo::bin())
        .arg("--root")
        .arg(&repo.path)
        .arg("--basetemp")
        .arg(repo.next_basetemp())
        .args(["--cold", "-n", "1", "--python", &repo.python, "test_env.py"])
        .env_remove("RYJIN_TEST_PYTHON")
        .env_remove("RYJIN_DAEMON")
        .stdin(Stdio::null())
        .output()
        .expect("failed to run ryjin");
    assert!(
        cold_n1.status.success(),
        "cold -n 1 leaked internal env vars: stdout={} stderr={}",
        String::from_utf8_lossy(&cold_n1.stdout),
        String::from_utf8_lossy(&cold_n1.stderr)
    );

    repo.write(
        "test_tcp_and_child.py",
        r#"import os
import subprocess
import sys

def test_no_autoload_or_token_leak():
    assert "PYTEST_DISABLE_PLUGIN_AUTOLOAD" not in os.environ
    assert "RYJIN_RPC_TOKEN" not in os.environ

def test_child_pytest_sees_clean_autoload_env(tmp_path):
    (tmp_path / "pyproject.toml").write_text("[tool.pytest.ini_options]\n")
    inner = tmp_path / "test_inner.py"
    inner.write_text("import os\ndef test_ok():\n    assert 'PYTEST_DISABLE_PLUGIN_AUTOLOAD' not in os.environ\n")
    proc = subprocess.run(
        [
            sys.executable,
            "-m",
            "pytest",
            "-q",
            "--rootdir",
            str(tmp_path),
            "--basetemp",
            str(tmp_path / "bt"),
            str(inner),
        ],
        cwd=str(tmp_path),
        capture_output=True,
        text=True,
    )
    assert proc.returncode == 0, proc.stdout + proc.stderr
"#,
    );

    let tcp_warm = repo.run_with_env(
        &[
            "--warm",
            "-n",
            "1",
            "--python",
            &repo.python,
            "test_tcp_and_child.py",
        ],
        &[("RYJIN_DAEMON_TRANSPORT", "tcp")],
    );
    assert!(
        tcp_warm.status.success(),
        "TCP warm daemon leaked token or autoload env: stdout={} stderr={}",
        String::from_utf8_lossy(&tcp_warm.stdout),
        String::from_utf8_lossy(&tcp_warm.stderr)
    );

    let par_n2 = repo.run(&[
        "--cold",
        "-n",
        "2",
        "--python",
        &repo.python,
        "test_tcp_and_child.py",
    ]);
    assert!(
        par_n2.status.success(),
        "cold -n 2 leaked PYTEST_DISABLE_PLUGIN_AUTOLOAD: stdout={} stderr={}",
        String::from_utf8_lossy(&par_n2.stdout),
        String::from_utf8_lossy(&par_n2.stderr)
    );
}

#[test]
fn pwd_is_not_redacted_while_db_pwd_and_api_token_remain_redacted() {
    let repo = TempRepo::new("pwd_redact", false);
    repo.write("pyproject.toml", "[tool.pytest.ini_options]\n");
    let fake_pwd = repo.path.to_string_lossy().into_owned();
    let db_secret = "super_secret_db_pwd_value_99";
    let smtp_secret = "super_secret_smtp_pwd_val_77";
    let api_secret = "super_secret_api_token_val_88";
    repo.write(
        "test_p.py",
        &format!(
            "def test_bad():\n    raise AssertionError('path={fake_pwd}/test_p.py db={db_secret} smtp={smtp_secret} tok={api_secret}')\n"
        ),
    );

    let junit = repo.path.join("junit.xml");
    let out = repo.run_with_env(
        &[
            "--cold",
            "-n",
            "1",
            "--junitxml",
            junit.to_str().unwrap(),
            "--python",
            &repo.python,
            "test_p.py",
        ],
        &[
            ("PWD", &fake_pwd),
            ("OLDPWD", &fake_pwd),
            ("DB_PWD", db_secret),
            ("SMTP_PWD", smtp_secret),
            ("API_TOKEN", api_secret),
        ],
    );
    assert!(!out.status.success(), "expected test_bad to fail");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let xml = fs::read_to_string(&junit).unwrap();
    for text in [stdout.as_ref(), xml.as_str()] {
        assert!(
            text.contains(&fake_pwd),
            "expected PWD path {fake_pwd} to remain unredacted in output: {text}"
        );
        assert!(
            !text.contains(db_secret),
            "DB_PWD value leaked unredacted: {text}"
        );
        assert!(
            !text.contains(smtp_secret),
            "SMTP_PWD value leaked unredacted: {text}"
        );
        assert!(
            !text.contains(api_secret),
            "API_TOKEN value leaked unredacted: {text}"
        );
        assert!(
            text.contains("[REDACTED]"),
            "expected secret values to be redacted in output: {text}"
        );
    }
}

#[test]
fn junitxml_and_ctrf_keep_direct_and_symbolic_fast_paths_active() {
    let repo = TempRepo::new("junit_fast", false);
    repo.write("pyproject.toml", "[tool.pytest.ini_options]\n");
    repo.write(
        "test_fast.py",
        r#"import pytest

def test_plain_pass():
    print("hello pass")
    assert 1 + 1 == 2

def test_plain_skip():
    pytest.skip("skip reason")

@pytest.mark.parametrize("a", [1, 2, 3])
@pytest.mark.parametrize("b", [10, 20])
def test_matrix(a, b):
    if a == 2 and b == 20:
        raise AssertionError("boom")
    assert a * b > 0
"#,
    );

    let host_py = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let probe = Command::new(&repo.python)
        .env("TMP", &repo.basetemp_root)
        .env("TEMP", &repo.basetemp_root)
        .args([
            "-c",
            &format!(
                "import pathlib, sys; sys.path.insert(0, {:?}); import zygote_host as zh; p = zh._build_session_and_plan(root=pathlib.Path({:?}), targets=['test_fast.py'], keyword=None, markexpr=None, zero_assert_files=[], n_workers=1, in_subinterpreter=False, emit_test_cases=True); print(p['direct_cases'], p['sym_cases'], p['total_cases'])",
                host_py.to_string_lossy(),
                repo.path.to_string_lossy(),
            ),
        ])
        .output()
        .expect("failed to probe zygote_host plan");
    assert!(
        probe.status.success(),
        "probe failed: {}",
        String::from_utf8_lossy(&probe.stderr)
    );
    let parts: Vec<usize> = String::from_utf8_lossy(&probe.stdout)
        .split_whitespace()
        .map(|s| s.parse().unwrap())
        .collect();
    assert_eq!(parts.len(), 3);
    assert!(
        parts[0] >= 7 && parts[1] == 6 && parts[2] == 8,
        "expected direct & symbolic fast paths active with emit_test_cases=True, got {parts:?}"
    );

    let junit = repo.path.join("junit.xml");
    let ctrf = repo.path.join("ctrf.json");
    let out = repo.run(&[
        "--cold",
        "-n",
        "2",
        "--junitxml",
        junit.to_str().unwrap(),
        "--ctrf",
        ctrf.to_str().unwrap(),
        "--python",
        &repo.python,
        "test_fast.py",
    ]);
    assert!(!out.status.success(), "expected 1 failing parametrize case");

    let xml = fs::read_to_string(&junit).unwrap();
    assert!(xml.contains("tests=\"8\""), "unexpected junit xml: {xml}");
    assert!(
        xml.contains("failures=\"1\""),
        "unexpected junit xml: {xml}"
    );
    assert!(xml.contains("skipped=\"1\""), "unexpected junit xml: {xml}");
    assert!(
        xml.contains("test_matrix[20-2]") && xml.contains("boom"),
        "expected failing parametrize case in junit xml: {xml}"
    );
    assert!(
        xml.contains("skip reason"),
        "expected skip reason in junit xml: {xml}"
    );

    let ctrf_doc: Value = serde_json::from_str(&fs::read_to_string(&ctrf).unwrap()).unwrap();
    assert_eq!(ctrf_doc["results"]["summary"]["tests"], 8);
    assert_eq!(ctrf_doc["results"]["summary"]["passed"], 6);
    assert_eq!(ctrf_doc["results"]["summary"]["failed"], 1);
    assert_eq!(ctrf_doc["results"]["summary"]["skipped"], 1);

    // Ensure capturemanager swaps on prior skipped/xfailed protocol items do not drop
    // stdout from subsequent direct items under `--backend spawn -n 1`.
    let cap_repo = TempRepo::new("spawn_junit_io", false);
    cap_repo.write("pyproject.toml", "[tool.pytest.ini_options]\n");
    cap_repo.write(
        "tests/test_alpha.py",
        "import pytest\ndef test_pass_io():\n    print('alpha-out')\n@pytest.mark.skip(reason='s')\ndef test_s(): pass\n@pytest.mark.xfail(reason='x')\ndef test_x(): assert False\n",
    );
    cap_repo.write(
        "tests/test_beta.py",
        "def test_fail_io():\n    print('beta-out\\x07')\n    assert 1 == 2, 'boom\\x08'\n",
    );
    let cap_junit = cap_repo.path.join("cap_junit.xml");
    let cap_out = cap_repo.run(&[
        "--cold",
        "--backend",
        "spawn",
        "-n",
        "1",
        "--junitxml",
        cap_junit.to_str().unwrap(),
        "--python",
        &cap_repo.python,
    ]);
    assert!(!cap_out.status.success());
    let cap_xml = fs::read_to_string(&cap_junit).unwrap();
    assert!(
        cap_xml.contains("alpha-out") && cap_xml.contains("beta-out"),
        "missing captured stdout across spawn direct/protocol items: {cap_xml}"
    );
}
