//! Regression tests verifying pytest-equivalent handling of unraisable
//! exceptions and unhandled thread exceptions across direct-call, wrapped-hook,
//! protocol-hook, and vectorized parametrized execution paths.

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
            "ryjin_v056_exc_{prefix}_{}_{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        let python = std::env::var("RYJIN_TEST_PYTHON")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
                for rel in [".venv/bin/python", ".venv/Scripts/python.exe"] {
                    let cand = repo_root.join(rel);
                    if cand.exists()
                        && Command::new(&cand)
                            .args(["-c", "import pytest"])
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .status()
                            .map(|s| s.success())
                            .unwrap_or(false)
                    {
                        return cand.to_string_lossy().to_string();
                    }
                }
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
        Command::new(env!("CARGO_BIN_EXE_ryjin"))
            .arg("--root")
            .arg(&self.path)
            .arg("--python")
            .arg(&self.python)
            .args(args)
            .current_dir(&self.path)
            .env_remove("PYTEST_ADDOPTS")
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn parse_llm_summary(stdout: &str) -> serde_json::Value {
    let line = stdout
        .lines()
        .rev()
        .find(|l| l.contains("\"t\":\"summary\""))
        .unwrap_or_else(|| panic!("missing summary line in stdout:\n{stdout}"));
    serde_json::from_str(line).unwrap()
}

#[test]
fn unraisable_and_thread_exceptions_fail_matching_pytest() {
    let cases = [
        (
            "test_unclosed_file.py",
            r#"
def test_unclosed_file(tmp_path):
    (tmp_path / "a.txt").write_text("a")
    open(tmp_path / "a.txt").read()

def test_after():
    pass
"#,
        ),
        (
            "test_never_awaited.py",
            r#"
def test_never_awaited():
    async def work():
        pass
    work()

def test_after():
    pass
"#,
        ),
        (
            "test_del_raises.py",
            r#"
class Broken:
    def __del__(self):
        raise RuntimeError("in del")

def test_del_raises():
    Broken()

def test_after():
    pass
"#,
        ),
        (
            "test_thread_raises.py",
            r#"
import threading

def work():
    raise RuntimeError("in thread")

def test_thread_raises():
    thread = threading.Thread(target=work)
    thread.start()
    thread.join()

def test_after():
    pass
"#,
        ),
    ];

    let conftests = [
        ("plain", ""),
        (
            "call_wrapper",
            "import pytest\n\n@pytest.hookimpl(wrapper=True)\ndef pytest_runtest_call(item):\n    return (yield)\n",
        ),
        (
            "makereport_wrapper",
            "import pytest\n\n@pytest.hookimpl(hookwrapper=True)\ndef pytest_runtest_makereport(item):\n    yield\n",
        ),
    ];

    for (mode, conftest) in conftests {
        let repo = TempRepo::new(mode);
        repo.write(
            "pyproject.toml",
            "[project]\nname = \"demo\"\nversion = \"0\"\n\n[tool.pytest.ini_options]\nfilterwarnings = [\"error\"]\n",
        );
        if !conftest.is_empty() {
            repo.write("tests/conftest.py", conftest);
        }
        for (fname, body) in cases {
            repo.write(&format!("tests/{fname}"), body);
            let out = repo.run(&["--cold", "-n", "1", "--llm", &format!("tests/{fname}")]);
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(
                out.status.code(),
                Some(1),
                "mode={mode} file={fname}: expected exit 1, got {:?}\nstdout={stdout}\nstderr={stderr}",
                out.status.code()
            );
            let sum = parse_llm_summary(&stdout);
            assert_eq!(
                sum["failed"], 1,
                "mode={mode} file={fname}: expected 1 failed, sum={sum}"
            );
            assert_eq!(
                sum["passed"], 1,
                "mode={mode} file={fname}: expected 1 passed, sum={sum}"
            );
            let failures = stdout
                .lines()
                .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                .filter(|v| v["t"] == "fail")
                .collect::<Vec<_>>();
            assert_eq!(
                failures.len(),
                1,
                "mode={mode} file={fname}: expected 1 failure record, stdout={stdout}"
            );
            let expected_fn = fname.trim_end_matches(".py");
            let nid = failures[0]["id"].as_str().unwrap_or("");
            assert!(
                nid.contains(expected_fn) && !nid.contains("test_after"),
                "mode={mode} file={fname}: expected failure on {expected_fn}, got {nid:?}\nstdout={stdout}"
            );
        }
    }
}

#[test]
fn vectorized_parametrized_catches_unraisable_and_thread_exceptions() {
    let repo = TempRepo::new("vec_exc");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"demo\"\nversion = \"0\"\n\n[tool.pytest.ini_options]\nfilterwarnings = [\"error\"]\n",
    );
    repo.write(
        "tests/test_vec_exc.py",
        r#"
import threading
import pytest

class Broken:
    def __del__(self):
        raise RuntimeError("boom in del")

def boom():
    raise RuntimeError("boom in thread")

@pytest.mark.parametrize("i", range(32))
def test_vec_del(i):
    if i == 17:
        Broken()
    assert i >= 0

@pytest.mark.parametrize("i", range(32))
def test_vec_thread(i):
    if i == 11:
        t = threading.Thread(target=boom)
        t.start()
        t.join()
    assert i >= 0
"#,
    );
    let out = repo.run(&["--cold", "-n", "1", "--llm", "tests/test_vec_exc.py"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(1),
        "expected exit 1, got {:?}\nstdout={stdout}\nstderr={stderr}",
        out.status.code()
    );
    let sum = parse_llm_summary(&stdout);
    assert_eq!(sum["failed"], 2, "sum={sum}\nstdout={stdout}");
    assert_eq!(sum["passed"], 62, "sum={sum}\nstdout={stdout}");
    assert!(stdout.contains("test_vec_del[17]"), "stdout={stdout}");
    assert!(stdout.contains("test_vec_thread[11]"), "stdout={stdout}");
}

#[test]
fn review_edge_cases_both_queues_setup_stage_and_symbolic_raise_isolation() {
    let repo = TempRepo::new("edge_cases");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"demo\"\nversion = \"0\"\n\n[tool.pytest.ini_options]\nfilterwarnings = [\"error\"]\n",
    );
    repo.write(
        "tests/test_both_and_setup.py",
        r#"
import threading
import pytest

class Broken:
    def __del__(self):
        raise RuntimeError("boom in del")

def boom():
    raise RuntimeError("boom in thread")

def test_both_fail_no_leak():
    Broken()
    t = threading.Thread(target=boom)
    t.start()
    t.join()
    raise AssertionError("primary failure")

def test_after_both():
    pass

@pytest.fixture
def bad_setup_fx():
    Broken()
    return 1

def test_fixture_setup_stage(bad_setup_fx):
    assert bad_setup_fx == 1
"#,
    );
    let out = repo.run(&["--cold", "-n", "1", "--llm", "tests/test_both_and_setup.py"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(1),
        "expected exit 1, stdout={stdout}\nstderr={stderr}"
    );
    let sum = parse_llm_summary(&stdout);
    assert_eq!(sum["passed"], 1, "sum={sum}\nstdout={stdout}");
    assert!(
        sum["failed"].as_u64().unwrap_or(0) >= 2,
        "sum={sum}\nstdout={stdout}"
    );
    let fails: Vec<serde_json::Value> = stdout
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|v| v["t"] == "fail")
        .collect();
    assert!(
        fails
            .iter()
            .all(|f| !f["id"].as_str().unwrap_or("").contains("test_after_both")),
        "test_after_both must pass without leaked queue error: {fails:?}"
    );
    assert!(
        fails.iter().any(|f| f["id"]
            .as_str()
            .unwrap_or("")
            .contains("test_fixture_setup_stage")
            && f["stage"].as_str() == Some("setup")),
        "expected setup-stage failure on fixture unraisable error: {fails:?}"
    );

    repo.write(
        "tests/test_sym_raise_no_leak.py",
        r#"
import pytest

class Broken:
    def __del__(self):
        raise RuntimeError("sym boom")

@pytest.mark.parametrize("i", range(4))
def test_sym_assert_then_pass(i):
    if i == 0:
        Broken()
        raise AssertionError("case 0 boom")
    assert i >= 1

@pytest.mark.parametrize("i", range(4))
def test_sym_skip_then_pass(i):
    if i == 0:
        Broken()
        pytest.skip("skip case 0")
    assert i >= 1
"#,
    );
    let out_sym = repo.run(&[
        "--cold",
        "-n",
        "1",
        "--llm",
        "tests/test_sym_raise_no_leak.py",
    ]);
    let stdout_sym = String::from_utf8_lossy(&out_sym.stdout);
    let stderr_sym = String::from_utf8_lossy(&out_sym.stderr);
    assert_eq!(
        out_sym.status.code(),
        Some(1),
        "expected exit 1, stdout={stdout_sym}\nstderr={stderr_sym}"
    );
    let sum_sym = parse_llm_summary(&stdout_sym);
    assert_eq!(sum_sym["passed"], 6, "sum={sum_sym}\nstdout={stdout_sym}");
    assert_eq!(sum_sym["failed"], 2, "sum={sum_sym}\nstdout={stdout_sym}");
    let sym_fails: Vec<serde_json::Value> = stdout_sym
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|v| v["t"] == "fail")
        .collect();
    assert!(
        sym_fails
            .iter()
            .all(|f| f["id"].as_str().unwrap_or("").ends_with("[0]")),
        "only case [0] should fail in both symbolic loops: {sym_fails:?}"
    );
}
