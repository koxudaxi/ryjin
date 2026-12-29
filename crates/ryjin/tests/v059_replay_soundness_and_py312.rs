//! Regression tests for Python 3.12 fresh frame-chunk alignment and `--replay-cache`
//! soundness, class-module precision, environment scoping, diagnostics, and missing targets.

use serde_json::Value;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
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
        let path =
            std::env::temp_dir().join(format!("ryjin_v059_{prefix}_{}_{id}", std::process::id()));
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
        Self {
            path,
            python,
            stop_daemon: false,
        }
    }

    fn write(&self, rel: &str, content: &str) {
        let full = self.path.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(full, content).unwrap();
    }

    fn run_with_env(&self, args: &[&str], envs: &[(&str, &str)]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ryjin"));
        cmd.arg("run")
            .arg("--python")
            .arg(&self.python)
            .args(args)
            .current_dir(&self.path);
        for (k, v) in envs {
            cmd.env(k, v);
        }
        cmd.output().expect("failed to execute ryjin")
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_with_env(args, &[])
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        if self.stop_daemon {
            let _ = Command::new(env!("CARGO_BIN_EXE_ryjin"))
                .args(["daemon", "stop", "--python", &self.python])
                .current_dir(&self.path)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn parse_llm(out: &Output) -> Value {
    let stdout = String::from_utf8_lossy(&out.stdout);
    let line = stdout
        .lines()
        .rev()
        .find(|l| l.trim_start().starts_with('{'))
        .unwrap_or_else(|| {
            panic!(
                "no JSON summary in stdout={stdout}\nstderr={}",
                String::from_utf8_lossy(&out.stderr)
            )
        });
    serde_json::from_str(line).unwrap_or_else(|e| panic!("invalid JSON {line}: {e}"))
}

#[test]
fn py312_and_py311_chunk_caller_version_gate() {
    let repo = TempRepo::new("py312_chunk");
    let host_py = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/zygote_host.py");
    let out = Command::new(&repo.python)
        .args([
            "-c",
            &format!(
                r#"
import pathlib, sys
src = pathlib.Path({host_py:?}).read_text(encoding="utf-8")
start = src.index("_PY311_FRESH_CHUNK_CALLER")
end = src.index("def _is_unraisable_warning_exc")
ns = {{"sys": sys, "Any": object}}
exec(src[start:end], ns)

class _FakeSys:
    def __init__(self, v):
        self.version_info = v

for ver, expect_callable in [
    ((3, 11, 9), True),
    ((3, 12, 4), True),
    ((3, 13, 1), False),
    ((3, 14, 0), False),
]:
    ns["sys"] = _FakeSys(ver)
    ns["_PY311_FRESH_CHUNK_CALLER"] = None
    c = ns["_get_py311_fresh_chunk_caller"]()
    assert callable(c) is expect_callable, (ver, c)
    if expect_callable:
        def _rec(n):
            return 0 if n <= 0 else 1 + _rec(n - 1)
        assert c(lambda: _rec(980)) == 980
print("OK")
"#
            ),
        ])
        .output()
        .expect("failed to execute python probe");
    assert!(
        out.status.success(),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn replay_glob_and_exists_invalidation() {
    let repo = TempRepo::new("glob_exists");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"demo\"\nversion = \"0\"\n",
    );
    repo.write("tests/cases/c1.json", "{\"v\": 1}");
    repo.write("tests/cases/c2.json", "{\"v\": 2}");
    repo.write(
        "tests/test_glob.py",
        r#"
import json
from pathlib import Path
import pytest

CASE_FILES = sorted((Path(__file__).parent / "cases").glob("*.json"))

@pytest.mark.parametrize("path", CASE_FILES, ids=lambda p: p.name)
def test_case(path: Path) -> None:
    assert "v" in json.loads(path.read_text(encoding="utf-8"))
"#,
    );
    repo.write(
        "tests/test_exists.py",
        r#"
from pathlib import Path

def test_optional_missing() -> None:
    p = Path(__file__).parent / "data" / "optional.txt"
    assert not p.exists()
"#,
    );
    repo.write(
        "tests/test_unrelated.py",
        "def test_ok() -> None:\n    assert 1 + 1 == 2\n",
    );

    let r1 = repo.run(&["--cold", "--replay-cache", "--llm", "-n", "1", "tests"]);
    assert_eq!(r1.status.code(), Some(0));
    let j1 = parse_llm(&r1);
    assert_eq!(j1["passed"].as_u64(), Some(4));

    let r2 = repo.run(&["--cold", "--replay-cache", "--llm", "-n", "1", "tests"]);
    assert_eq!(r2.status.code(), Some(0));
    let j2 = parse_llm(&r2);
    assert_eq!(j2["replay_hits"].as_u64(), Some(3));
    assert_eq!(j2["replay_misses"].as_u64(), Some(0));

    // Adding a file to a globbed directory must invalidate test_glob and discover the new test.
    repo.write("tests/cases/c3.json", "{\"v\": 3}");
    let r3 = repo.run(&["--cold", "--replay-cache", "--llm", "-n", "1", "tests"]);
    assert_eq!(r3.status.code(), Some(0));
    let j3 = parse_llm(&r3);
    assert_eq!(j3["passed"].as_u64(), Some(5), "j3={j3}");
    assert_eq!(j3["replay_hits"].as_u64(), Some(2), "j3={j3}");
    assert_eq!(j3["replay_misses"].as_u64(), Some(1), "j3={j3}");

    // Creating a previously missing path probed with exists() must invalidate test_exists.
    repo.write("tests/data/optional.txt", "present");
    let r4 = repo.run(&["--cold", "--replay-cache", "--llm", "-n", "1", "tests"]);
    assert_eq!(r4.status.code(), Some(1), "j4={}", parse_llm(&r4));
    let j4 = parse_llm(&r4);
    assert_eq!(j4["failed"].as_u64(), Some(1), "j4={j4}");
    assert_eq!(j4["replay_hits"].as_u64(), Some(2), "j4={j4}");
    assert_eq!(j4["replay_misses"].as_u64(), Some(1), "j4={j4}");
}

#[test]
fn replay_lru_cache_cross_file_dependency_and_identity() {
    let repo = TempRepo::new("lru_cache");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"pkg\"\nversion = \"0\"\n",
    );
    repo.write("src/pkg/__init__.py", "");
    repo.write("src/pkg/spec.json", "{\"v\": 1}");
    repo.write(
        "src/pkg/cached.py",
        r#"
import functools
import json
from pathlib import Path

def _transform(val: int) -> int:
    return val

@functools.lru_cache(maxsize=None)
def load_cfg() -> dict[str, int]:
    raw = json.loads((Path(__file__).parent / "spec.json").read_text(encoding="utf-8"))
    return {"v": _transform(raw["v"])}

@functools.cache
def get_singleton() -> object:
    return {"k": 1}
"#,
    );
    repo.write(
        "tests/test_a_first.py",
        r#"
from pkg.cached import get_singleton, load_cfg

def test_a() -> None:
    assert get_singleton() is get_singleton()
    assert load_cfg()["v"] == 1
"#,
    );
    repo.write(
        "tests/test_b_second.py",
        r#"
from pkg.cached import get_singleton, load_cfg

def test_b() -> None:
    assert get_singleton() is get_singleton()
    assert load_cfg()["v"] == 1
"#,
    );

    let r1 = repo.run(&[
        "--cold",
        "--replay-cache",
        "--cov=pkg",
        "--llm",
        "-n",
        "1",
        "tests",
    ]);
    assert_eq!(r1.status.code(), Some(0), "r1={}", parse_llm(&r1));

    // Edit transitive helper called inside lru_cache miss: both files must fail (0 stale passes).
    repo.write(
        "src/pkg/cached.py",
        r#"
import functools
import json
from pathlib import Path

def _transform(val: int) -> int:
    return val + 1

@functools.lru_cache(maxsize=None)
def load_cfg() -> dict[str, int]:
    raw = json.loads((Path(__file__).parent / "spec.json").read_text(encoding="utf-8"))
    return {"v": _transform(raw["v"])}

@functools.cache
def get_singleton() -> object:
    return {"k": 1}
"#,
    );
    let r2 = repo.run(&[
        "--cold",
        "--replay-cache",
        "--cov=pkg",
        "--llm",
        "-n",
        "1",
        "tests",
    ]);
    assert_eq!(r2.status.code(), Some(1));
    let j2 = parse_llm(&r2);
    assert_eq!(j2["failed"].as_u64(), Some(2), "j2={j2}");
    assert_eq!(j2["replay_hits"].as_u64(), Some(0), "j2={j2}");

    // Revert helper, re-record, then mutate JSON read inside cached function.
    repo.write(
        "src/pkg/cached.py",
        r#"
import functools
import json
from pathlib import Path

def _transform(val: int) -> int:
    return val

@functools.lru_cache(maxsize=None)
def load_cfg() -> dict[str, int]:
    raw = json.loads((Path(__file__).parent / "spec.json").read_text(encoding="utf-8"))
    return {"v": _transform(raw["v"])}

@functools.cache
def get_singleton() -> object:
    return {"k": 1}
"#,
    );
    let r3 = repo.run(&[
        "--cold",
        "--replay-cache",
        "--cov=pkg",
        "--llm",
        "-n",
        "1",
        "tests",
    ]);
    assert_eq!(r3.status.code(), Some(0));

    repo.write("src/pkg/spec.json", "{\"v\": 2}");
    let r4 = repo.run(&[
        "--cold",
        "--replay-cache",
        "--cov=pkg",
        "--llm",
        "-n",
        "1",
        "tests",
    ]);
    assert_eq!(r4.status.code(), Some(1));
    let j4 = parse_llm(&r4);
    assert_eq!(j4["failed"].as_u64(), Some(2), "j4={j4}");
    assert_eq!(j4["replay_hits"].as_u64(), Some(0), "j4={j4}");
}

#[test]
fn replay_collection_time_data_read_invalidation_cold_and_warm() {
    let mut repo = TempRepo::new("col_data");
    repo.stop_daemon = true;
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"pkg\"\nversion = \"0\"\n",
    );
    repo.write("src/pkg/__init__.py", "");
    repo.write("src/pkg/table.json", "{\"answer\": 42}");
    repo.write(
        "src/pkg/table.py",
        r#"
import json
from pathlib import Path

ANSWER = json.loads((Path(__file__).parent / "table.json").read_text(encoding="utf-8"))["answer"]
"#,
    );
    repo.write("tests/data/expected.py", "EXPECTED = 42\n");
    repo.write(
        "tests/test_t1.py",
        "from pkg.table import ANSWER\ndef test_1():\n    assert ANSWER == 42\n",
    );
    repo.write(
        "tests/test_t2.py",
        "from pkg.table import ANSWER\ndef test_2():\n    assert ANSWER == 42\n",
    );
    repo.write(
        "tests/test_golden.py",
        r#"
from pathlib import Path
RAW = (Path(__file__).parent / "data" / "expected.py").read_text(encoding="utf-8")
def test_g():
    assert "42" in RAW
"#,
    );
    repo.write("tests/test_other.py", "def test_o():\n    assert True\n");

    let r1 = repo.run(&["--cold", "--replay-cache", "--llm", "-n", "1", "tests"]);
    assert_eq!(r1.status.code(), Some(0));

    // Mutate import-time JSON: both test_t1 and test_t2 fail; test_golden and test_other stay cached.
    repo.write("src/pkg/table.json", "{\"answer\": 99}");
    let r2 = repo.run(&["--cold", "--replay-cache", "--llm", "-n", "1", "tests"]);
    assert_eq!(r2.status.code(), Some(1));
    let j2 = parse_llm(&r2);
    assert_eq!(j2["failed"].as_u64(), Some(2), "j2={j2}");
    assert_eq!(j2["replay_hits"].as_u64(), Some(2), "j2={j2}");

    // Mutate tests/data/expected.py read at import time in test_golden.
    repo.write("src/pkg/table.json", "{\"answer\": 42}");
    repo.write("tests/data/expected.py", "EXPECTED = 7\n");
    let r3 = repo.run(&["--cold", "--replay-cache", "--llm", "-n", "1", "tests"]);
    assert_eq!(r3.status.code(), Some(1));
    let j3 = parse_llm(&r3);
    assert_eq!(j3["failed"].as_u64(), Some(1), "j3={j3}");

    // Restore and confirm warm daemon also evicts on collection-time data file mutation.
    repo.write("tests/data/expected.py", "EXPECTED = 42\n");
    let w1 = repo.run(&["--warm", "--replay-cache", "--llm", "-n", "1", "tests"]);
    assert_eq!(w1.status.code(), Some(0));
    repo.write("src/pkg/table.json", "{\"answer\": 100}");
    let w2 = repo.run(&["--warm", "--replay-cache", "--llm", "-n", "1", "tests"]);
    assert_eq!(w2.status.code(), Some(1));
    let jw2 = parse_llm(&w2);
    assert_eq!(jw2["failed"].as_u64(), Some(2), "jw2={jw2}");
}

#[test]
fn replay_class_module_method_edit_and_property_setter_precision() {
    let repo = TempRepo::new("class_precision");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"pkg\"\nversion = \"0\"\n",
    );
    repo.write("src/pkg/__init__.py", "");
    repo.write("src/pkg/util.py", "def ping() -> int:\n    return 7\n");
    let models_v1 = r#"
class Widget:
    TAGS = [x for x in ("a", "b")]

    def __init__(self, name: str = "w") -> None:
        self._label = name

    @property
    def label(self) -> str:
        return self._label

    @label.setter
    def label(self, value: str) -> None:
        self._label = value

    def compute_a(self, x: int) -> int:
        if x > 0:
            return x + 1
        return 0

    def compute_b(self, x: int) -> int:
        if x > 0:
            return x * 2
        return 0
"#;
    repo.write("src/pkg/models.py", models_v1);
    repo.write(
        "tests/test_a.py",
        r#"
from pkg.models import Widget

def test_a() -> None:
    w = Widget()
    w.label = "hi"
    assert w.label == "hi"
    assert w.compute_a(3) == 4
"#,
    );
    repo.write(
        "tests/test_b.py",
        r#"
from pkg.models import Widget

def test_b() -> None:
    assert Widget().compute_b(3) == 6
"#,
    );
    repo.write(
        "tests/test_c.py",
        "from pkg.util import ping\ndef test_c() -> None:\n    assert ping() == 7\n",
    );

    let cov_r1 = repo.path.join("cov_r1.json");
    let r1 = repo.run(&[
        "--cold",
        "--replay-cache",
        "--cov=pkg",
        "--cov-branch",
        "--cov-report",
        &format!("json:{}", cov_r1.display()),
        "--llm",
        "-n",
        "1",
        "tests",
    ]);
    assert_eq!(r1.status.code(), Some(0), "r1={}", parse_llm(&r1));

    // Edit Widget.compute_a and add blank lines shifting Widget.compute_b downward.
    let models_v2 = r#"
class Widget:
    TAGS = [x for x in ("a", "b")]

    def __init__(self, name: str = "w") -> None:
        self._label = name

    @property
    def label(self) -> str:
        return self._label

    @label.setter
    def label(self, value: str) -> None:
        self._label = value

    def compute_a(self, x: int) -> int:
        y = x
        if y > 0:
            return y + 1
        return 0

    def compute_b(self, x: int) -> int:
        if x > 0:
            return x * 2
        return 0
"#;
    repo.write("src/pkg/models.py", models_v2);
    let cov_r2 = repo.path.join("cov_r2.json");
    let r2 = repo.run(&[
        "--cold",
        "--replay-cache",
        "--cov=pkg",
        "--cov-branch",
        "--cov-report",
        &format!("json:{}", cov_r2.display()),
        "--llm",
        "-n",
        "1",
        "tests",
    ]);
    assert_eq!(r2.status.code(), Some(0), "r2={}", parse_llm(&r2));
    let j2 = parse_llm(&r2);
    assert_eq!(j2["replay_hits"].as_u64(), Some(2), "j2={j2}");
    assert_eq!(j2["replay_misses"].as_u64(), Some(1), "j2={j2}");

    let cov_fresh = repo.path.join("cov_fresh.json");
    let rf = repo.run(&[
        "--cold",
        "--cov=pkg",
        "--cov-branch",
        "--cov-report",
        &format!("json:{}", cov_fresh.display()),
        "-n",
        "1",
        "tests",
    ]);
    assert_eq!(rf.status.code(), Some(0));

    let j_r2: Value = serde_json::from_str(&fs::read_to_string(&cov_r2).unwrap()).unwrap();
    let j_fr: Value = serde_json::from_str(&fs::read_to_string(&cov_fresh).unwrap()).unwrap();
    let norm_lines = |doc: &Value| -> BTreeSet<u64> {
        doc["files"]["src/pkg/models.py"]["executed_lines"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_u64)
            .collect()
    };
    let norm_arcs = |doc: &Value| -> BTreeSet<(i64, i64)> {
        doc["files"]["src/pkg/models.py"]["executed_branches"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|p| Some((p[0].as_i64()?, p[1].as_i64()?)))
            .collect()
    };
    assert_eq!(norm_lines(&j_r2), norm_lines(&j_fr));
    assert_eq!(norm_arcs(&j_r2), norm_arcs(&j_fr));
}

#[test]
fn replay_unreplayed_diagnostics_stderr_and_llm() {
    let repo = TempRepo::new("diag");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"demo\"\nversion = \"0\"\n",
    );
    repo.write(
        "tests/test_sub.py",
        "import subprocess, sys\ndef test_sub():\n    subprocess.run([sys.executable, '-c', 'pass'], check=True)\n",
    );
    repo.write(
        "tests/test_mixed.py",
        r#"
import subprocess, sys
def test_pure():
    assert 1 == 1
def test_sp():
    subprocess.run([sys.executable, "-c", "pass"], check=True)
"#,
    );
    repo.write("tests/test_pure.py", "def test_ok():\n    assert True\n");

    let human = repo.run(&["--cold", "--replay-cache", "-n", "1", "tests"]);
    assert_eq!(human.status.code(), Some(0));
    let stderr = String::from_utf8_lossy(&human.stderr);
    assert!(
        stderr.contains("ryjin: replay-cache:")
            && stderr.contains("tests/test_sub.py")
            && stderr.contains("subprocess")
            && stderr.contains("tests/test_mixed.py")
            && stderr.contains("partial: 1 live item(s)"),
        "unexpected stderr:\n{stderr}"
    );

    let llm = repo.run(&["--cold", "--replay-cache", "--llm", "-n", "1", "tests"]);
    assert_eq!(llm.status.code(), Some(0));
    let jl = parse_llm(&llm);
    let unr = jl["replay_unreplayed"]
        .as_array()
        .expect("missing replay_unreplayed array");
    assert!(
        unr.iter()
            .any(|e| e["test_file"] == "tests/test_sub.py" && e["mode"] == "non_hermetic")
            && unr
                .iter()
                .any(|e| e["test_file"] == "tests/test_mixed.py" && e["mode"] == "partial_live"),
        "unexpected replay_unreplayed: {unr:?}"
    );
}

#[test]
fn replay_unrelated_env_var_immunity_and_used_env_invalidation() {
    let repo = TempRepo::new("env_scope");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"demo\"\nversion = \"0\"\n",
    );
    repo.write(
        "tests/test_pure.py",
        "def test_pure() -> None:\n    assert 2 + 2 == 4\n",
    );
    repo.write(
        "tests/test_env.py",
        "import os\ndef test_env() -> None:\n    assert os.getenv('USED_FEATURE', 'off') == 'off'\n",
    );

    let r1 = repo.run(&["--cold", "--replay-cache", "--llm", "-n", "1", "tests"]);
    assert_eq!(r1.status.code(), Some(0));

    let r2 = repo.run_with_env(
        &["--cold", "--replay-cache", "--llm", "-n", "1", "tests"],
        &[("TOTALLY_UNRELATED_VAR", "xyz123")],
    );
    assert_eq!(r2.status.code(), Some(0));
    let j2 = parse_llm(&r2);
    assert_eq!(j2["replay_hits"].as_u64(), Some(2), "j2={j2}");
    assert_eq!(j2["replay_misses"].as_u64(), Some(0), "j2={j2}");
    assert_eq!(j2["backend"].as_str(), Some("replay-cache"));

    let r3 = repo.run_with_env(
        &["--cold", "--replay-cache", "--llm", "-n", "1", "tests"],
        &[("USED_FEATURE", "on")],
    );
    assert_eq!(r3.status.code(), Some(1));
    let j3 = parse_llm(&r3);
    assert_eq!(j3["replay_hits"].as_u64(), Some(1), "j3={j3}");
    assert_eq!(j3["replay_misses"].as_u64(), Some(1), "j3={j3}");
}

#[test]
fn replay_missing_target_returns_exit_code_4() {
    let repo = TempRepo::new("missing_target");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"demo\"\nversion = \"0\"\n",
    );
    repo.write(
        "tests/test_pure.py",
        "def test_ok() -> None:\n    assert True\n",
    );

    let r1 = repo.run(&[
        "--cold",
        "--replay-cache",
        "tests/test_pure.py",
        "tests/does_not_exist.py",
    ]);
    assert_eq!(
        r1.status.code(),
        Some(4),
        "cold missing target should exit 4, got {:?}\nstdout={}\nstderr={}",
        r1.status.code(),
        String::from_utf8_lossy(&r1.stdout),
        String::from_utf8_lossy(&r1.stderr)
    );

    let warm_ok = repo.run(&["--cold", "--replay-cache", "tests/test_pure.py"]);
    assert_eq!(warm_ok.status.code(), Some(0));

    let r2 = repo.run(&[
        "--cold",
        "--replay-cache",
        "tests/test_pure.py",
        "tests/does_not_exist.py",
    ]);
    assert_eq!(
        r2.status.code(),
        Some(4),
        "populated-cache missing target should exit 4, got {:?}\nstdout={}\nstderr={}",
        r2.status.code(),
        String::from_utf8_lossy(&r2.stdout),
        String::from_utf8_lossy(&r2.stderr)
    );
}
