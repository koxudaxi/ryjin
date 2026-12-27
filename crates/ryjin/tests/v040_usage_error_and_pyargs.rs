//! Integration tests for clean `pytest.UsageError` handling (exit code 4 without
//! internal tracebacks) and native `--pyargs` execution on `unittest.IsolatedAsyncioTestCase`.

use serde_json::Value;
use std::fs;
use std::path::PathBuf;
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
            "ryjin_usage_pyargs_{prefix}_{}_{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        let python = std::env::var("RYJIN_TEST_PYTHON")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                if Command::new("python3")
                    .args(["-c", "import pytest"])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false)
                {
                    "python3".to_string()
                } else {
                    "python".to_string()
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

    fn run(&self, args: &[&str]) -> std::process::Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ryjin"));
        cmd.arg("--root").arg(&self.path).args(args);
        cmd.current_dir(&self.path);
        cmd.env_remove("PYTEST_ADDOPTS");
        cmd.output().unwrap()
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = Command::new(env!("CARGO_BIN_EXE_ryjin"))
            .arg("--root")
            .arg(&self.path)
            .args(["daemon", "stop", "--python", &self.python])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn parse_summary(stdout: &[u8]) -> Value {
    let text = String::from_utf8_lossy(stdout);
    for line in text.lines().rev() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(val) = serde_json::from_str::<Value>(trimmed)
            && val["t"] == "summary"
        {
            return val;
        }
    }
    panic!("no summary JSONL line in stdout:\n{text}");
}

fn assert_clean_usage_error(out: &std::process::Output, expected_substr: &str, ctx: &str) {
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(4),
        "{ctx}: expected exit code 4, stdout={stdout}\nstderr={stderr}"
    );
    assert!(
        stderr.contains("ERROR:"),
        "{ctx}: expected `ERROR:` in stderr, got: {stderr}"
    );
    assert!(
        stderr.contains(expected_substr),
        "{ctx}: expected `{expected_substr}` in stderr, got: {stderr}"
    );
    assert!(
        !stderr.contains("Error: ERROR:"),
        "{ctx}: stderr must not contain doubled `Error: ERROR:`: {stderr}"
    );
    assert!(
        !stderr.contains("zygote_host.py"),
        "{ctx}: stderr must not leak internal `zygote_host.py` path: {stderr}"
    );
    assert!(
        !stderr.contains("Traceback"),
        "{ctx}: stderr must not contain raw Python traceback: {stderr}"
    );
}

#[test]
fn missing_target_and_invalid_expr_exit_4_cleanly_in_cold_and_warm_modes() {
    let repo = TempRepo::new("usage_err");
    repo.write(
        "tests_ok/test_basic.py",
        "def test_ok():\n    assert 1 + 1 == 2\n",
    );

    // 1. Cold mode with missing path exits 4 with clean stderr.
    let cold_missing = repo.run(&["--cold", "--python", &repo.python, "nonexistent_tests"]);
    assert_clean_usage_error(&cold_missing, "nonexistent_tests", "cold missing path");

    // 2. Warm mode with missing path exits 4 with clean stderr.
    let warm_missing = repo.run(&["--warm", "--python", &repo.python, "nonexistent_tests"]);
    assert_clean_usage_error(&warm_missing, "nonexistent_tests", "warm missing path");

    // 3. Invalid `-k` and `-m` expressions exit 4 cleanly in warm mode.
    let bad_k = repo.run(&[
        "--warm",
        "--python",
        &repo.python,
        "-k",
        "and or",
        "tests_ok/test_basic.py",
    ]);
    assert_clean_usage_error(&bad_k, "Wrong expression", "warm invalid -k");

    let bad_m = repo.run(&[
        "--warm",
        "--python",
        &repo.python,
        "-m",
        "and or",
        "tests_ok/test_basic.py",
    ]);
    assert_clean_usage_error(&bad_m, "Wrong expression", "warm invalid -m");

    // 4. Warm daemon stays healthy after usage errors and runs valid tests cleanly.
    let warm_ok = repo.run(&[
        "--warm",
        "--llm",
        "--python",
        &repo.python,
        "tests_ok/test_basic.py",
    ]);
    assert_eq!(
        warm_ok.status.code(),
        Some(0),
        "warm daemon must stay healthy after usage errors: stdout={} stderr={}",
        String::from_utf8_lossy(&warm_ok.stdout),
        String::from_utf8_lossy(&warm_ok.stderr)
    );
    let summary = parse_summary(&warm_ok.stdout);
    assert_eq!(summary["passed"].as_u64(), Some(1));
    assert_eq!(summary["failed"].as_u64(), Some(0));
}

#[test]
fn native_pyargs_runs_unittest_isolated_asyncio_testcase_in_parallel() {
    let repo = TempRepo::new("pyargs_unittest");
    repo.write("mypkg/__init__.py", "");
    repo.write("mypkg/tests/__init__.py", "");
    repo.write(
        "mypkg/tests/smoke.py",
        r#"import asyncio
from unittest import IsolatedAsyncioTestCase, SkipTest


class SmokeAsyncCase(IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        await asyncio.sleep(0)
        self.prefix = "ok"

    async def test_alpha(self):
        await asyncio.sleep(0)
        self.assertEqual(f"{self.prefix}:a", "ok:a")

    async def test_beta(self):
        await asyncio.sleep(0)
        self.assertEqual(f"{self.prefix}:b", "ok:b")

    async def test_gamma(self):
        await asyncio.sleep(0)
        self.assertEqual(f"{self.prefix}:c", "ok:c")

    async def test_delta_skipped(self):
        raise SkipTest("intentional unittest skip")
"#,
    );

    // 1. `ryjin plan --json --pyargs ...` stays in native mode.
    let plan = repo.run(&["plan", "--json", "--pyargs", "mypkg.tests.smoke"]);
    assert_eq!(
        plan.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&plan.stderr)
    );
    let plan_val: Value = serde_json::from_slice(&plan.stdout).unwrap();
    assert_eq!(plan_val["mode"].as_str(), Some("native"));

    // 2. Reference pytest `--pyargs` run succeeds.
    let py_ref = Command::new(&repo.python)
        .current_dir(&repo.path)
        .args(["-m", "pytest", "-q", "--pyargs", "mypkg.tests.smoke"])
        .output()
        .unwrap();
    assert_eq!(
        py_ref.status.code(),
        Some(0),
        "pytest --pyargs failed: stdout={} stderr={}",
        String::from_utf8_lossy(&py_ref.stdout),
        String::from_utf8_lossy(&py_ref.stderr)
    );
    let py_out = String::from_utf8_lossy(&py_ref.stdout);
    assert!(
        py_out.contains("3 passed"),
        "unexpected pytest output: {py_out}"
    );
    assert!(
        py_out.contains("1 skipped"),
        "unexpected pytest output: {py_out}"
    );

    // 3. Native parallel `--pyargs` in both cold and warm modes matches pytest exactly.
    for mode in ["--cold", "--warm"] {
        let out = repo.run(&[
            mode,
            "-n",
            "2",
            "--llm",
            "--python",
            &repo.python,
            "--pyargs",
            "mypkg.tests.smoke",
        ]);
        assert_eq!(
            out.status.code(),
            Some(0),
            "{mode} --pyargs failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !stderr.contains("passthrough to pytest"),
            "{mode} --pyargs must execute natively, not passthrough: {stderr}"
        );
        let summary = parse_summary(&out.stdout);
        assert_eq!(summary["execution_mode"].as_str(), Some("native"));
        assert_eq!(summary["passed"].as_u64(), Some(3));
        assert_eq!(summary["failed"].as_u64(), Some(0));
        assert_eq!(summary["skipped"].as_u64(), Some(1));
    }

    // 4. `--pyargs` with `-k` filter runs matching subset and exits 5 when nothing matches.
    let filtered = repo.run(&[
        "--cold",
        "-n",
        "2",
        "--llm",
        "--python",
        &repo.python,
        "--pyargs",
        "-k",
        "test_beta",
        "mypkg.tests.smoke",
    ]);
    assert_eq!(filtered.status.code(), Some(0));
    let filtered_sum = parse_summary(&filtered.stdout);
    assert_eq!(filtered_sum["passed"].as_u64(), Some(1));
    assert_eq!(filtered_sum["skipped"].as_u64(), Some(0));

    let zero = repo.run(&[
        "--cold",
        "-n",
        "2",
        "--llm",
        "--python",
        &repo.python,
        "--pyargs",
        "-k",
        "does_not_match_anything",
        "mypkg.tests.smoke",
    ]);
    assert_eq!(zero.status.code(), Some(5));

    // 5. Missing `--pyargs` module exits 4 cleanly without internal traceback.
    let bad_mod = repo.run(&[
        "--cold",
        "--python",
        &repo.python,
        "--pyargs",
        "mypkg.tests.no_such_module",
    ]);
    assert_clean_usage_error(&bad_mod, "no_such_module", "missing --pyargs module");
}
