use serde_json::Value;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn ryjin_bin() -> &'static str {
    env!("CARGO_BIN_EXE_ryjin")
}

fn test_python() -> String {
    std::env::var("RYJIN_TEST_PYTHON").unwrap_or_else(|_| {
        if cfg!(windows) {
            "python".to_string()
        } else {
            "python3".to_string()
        }
    })
}

fn parse_summary(stdout: &[u8]) -> Value {
    let text = String::from_utf8_lossy(stdout);
    text.lines()
        .filter_map(|ln| serde_json::from_str::<Value>(ln).ok())
        .find(|v| v["t"] == "summary")
        .unwrap_or_else(|| panic!("missing summary JSONL in output:\n{text}"))
}

struct TempRepo {
    path: PathBuf,
    python: String,
}

impl TempRepo {
    fn new(name: &str) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ryjin_enterprise_db_orm_{name}_{}_{}",
            std::process::id(),
            id
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let canonical = fs::canonicalize(&dir).unwrap_or(dir);
        Self {
            path: canonical,
            python: test_python(),
        }
    }

    fn write(&self, rel: &str, content: &str) {
        let p = self.path.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(p, content).unwrap();
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(ryjin_bin())
            .current_dir(&self.path)
            .env("RYJIN_NO_UPDATE_CHECK", "1")
            .env_remove("COVERAGE_FILE")
            .args(["--python", &self.python])
            .args(args)
            .output()
            .unwrap()
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = Command::new(ryjin_bin())
            .args(["daemon", "stop", "--python", &self.python])
            .current_dir(&self.path)
            .output();
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn asyncio_subprocess_exec_under_fork_server_reports_exact_exit_code() {
    let repo = TempRepo::new("asyncio_subproc");
    repo.write(
        "tests/test_asyncio_subproc.py",
        r#"import asyncio
import sys


def test_asyncio_subprocess_exit_codes():
    async def _run():
        p0 = await asyncio.create_subprocess_exec(
            sys.executable,
            "-c",
            "import sys; print('ok'); sys.exit(0)",
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
        )
        out0, _ = await p0.communicate()
        assert p0.returncode == 0
        assert out0.strip() == b"ok"

        p7 = await asyncio.create_subprocess_exec(
            sys.executable,
            "-c",
            "import sys; sys.exit(7)",
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
        )
        await p7.communicate()
        assert p7.returncode == 7

    asyncio.run(_run())
"#,
    );

    let out = repo.run(&["--cold", "-n", "2", "--llm", "tests/"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "expected pass, stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        !stderr.contains("Unknown child process"),
        "asyncio child watcher failed to reap subprocess:\n{stderr}"
    );
    let sum = parse_summary(&out.stdout);
    assert_eq!(sum["passed"], 1);
    assert_eq!(sum["failed"], 0);
}

#[test]
fn serial_single_worker_preserves_collection_order_across_files() {
    let repo = TempRepo::new("serial_order");
    let log_path = repo.path.join("order.log");
    repo.write(
        "a_first/test_a.py",
        &format!(
            r#"from pathlib import Path

LOG = Path({log:?})


def test_a_only():
    with LOG.open("a", encoding="utf-8") as fh:
        fh.write("a_first\n")
"#,
            log = log_path.to_string_lossy()
        ),
    );
    repo.write(
        "z_second/test_z.py",
        &format!(
            r#"from pathlib import Path
import pytest

LOG = Path({log:?})


@pytest.fixture(scope="module")
def mod_marker():
    return True


class TestMany:
    def test_1(self, mod_marker):
        with LOG.open("a", encoding="utf-8") as fh:
            fh.write("z_1\n")

    def test_2(self, mod_marker):
        with LOG.open("a", encoding="utf-8") as fh:
            fh.write("z_2\n")

    def test_3(self, mod_marker):
        with LOG.open("a", encoding="utf-8") as fh:
            fh.write("z_3\n")
"#,
            log = log_path.to_string_lossy()
        ),
    );

    let out = repo.run(&["--cold", "-n", "1", "--llm", "a_first", "z_second"]);
    assert!(
        out.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let lines: Vec<String> = fs::read_to_string(&log_path)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(lines, vec!["a_first", "z_1", "z_2", "z_3"]);
}

#[test]
fn xdist_workerinput_includes_follower_ident_on_parallel_and_omits_on_serial() {
    let repo = TempRepo::new("follower_ident");
    repo.write(
        "tests/test_worker_a.py",
        r#"def test_check_parallel(request):
    wi = getattr(request.config, "workerinput", None)
    assert wi is not None
    assert wi["follower_ident"] == f"test_{wi['workerid']}"
"#,
    );
    repo.write(
        "tests/test_worker_b.py",
        r#"def test_check_parallel_b(request):
    wi = getattr(request.config, "workerinput", None)
    assert wi is not None
    assert wi["follower_ident"] == f"test_{wi['workerid']}"
"#,
    );
    let out_par = repo.run(&["--cold", "-n", "2", "--llm", "tests/"]);
    assert!(
        out_par.status.success(),
        "parallel stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out_par.stdout),
        String::from_utf8_lossy(&out_par.stderr)
    );

    repo.write(
        "tests/test_serial.py",
        r#"def test_no_workerinput(request):
    assert not hasattr(request.config, "workerinput")
"#,
    );
    let out_ser = repo.run(&["--cold", "-n", "1", "--llm", "tests/test_serial.py"]);
    assert!(
        out_ser.status.success(),
        "serial stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out_ser.stdout),
        String::from_utf8_lossy(&out_ser.stderr)
    );
}

#[test]
fn python314_pep649_class_annotations_skipped_in_runtime_and_static_coverage() {
    let repo = TempRepo::new("pep649_runtime");
    let is_314_plus = Command::new(&repo.python)
        .args([
            "-c",
            "import sys; sys.exit(0 if sys.version_info >= (3, 14) else 1)",
        ])
        .status()
        .is_ok_and(|s| s.success());
    if !is_314_plus {
        return;
    }

    repo.write("pkg/__init__.py", "");
    repo.write(
        "pkg/models.py",
        r#"from typing import Any, TypedDict, get_type_hints


class Config(TypedDict, total=False):
    table: bool | None
    registry: Any | None


class Holder:
    value: int = 1
    alias: str


def inspect_annotations() -> dict[str, Any]:
    return get_type_hints(Config) | get_type_hints(Holder)
"#,
    );
    repo.write(
        "tests/test_models.py",
        r#"from pkg.models import inspect_annotations


def test_annotations():
    hints = inspect_annotations()
    assert "table" in hints
    assert "alias" in hints
"#,
    );

    let cov_json = repo.path.join("cov.json");
    let out = repo.run(&[
        "--cold",
        "-n",
        "1",
        "--llm",
        "--cov=pkg",
        "--cov-config=/dev/null",
        &format!("--cov-report=json:{}", cov_json.display()),
        "tests/",
    ]);
    assert!(
        out.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: Value = serde_json::from_str(&fs::read_to_string(&cov_json).unwrap()).unwrap();
    let meta = &doc["files"]["pkg/models.py"];
    let executed: Vec<u64> = meta["executed_lines"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_u64)
        .collect();
    let missing: Vec<u64> = meta["missing_lines"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_u64)
        .collect();
    // Lines 5 (`table`), 6 (`registry`), and 11 (`alias`) are valueless class-body annotations.
    for ln in [5u64, 6, 11] {
        assert!(
            !executed.contains(&ln) && !missing.contains(&ln),
            "PEP 649 valueless class annotation line {ln} should not appear in executed ({executed:?}) or missing ({missing:?})"
        );
    }
    assert!(
        missing.is_empty(),
        "expected 100% coverage, missing={missing:?}"
    );
}
