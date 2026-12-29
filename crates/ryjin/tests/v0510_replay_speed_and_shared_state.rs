//! Regression tests for `--replay-cache` speed, `getattr` precision, cross-module
//! introspection soundness, shared-state propagation, and edge-case tracking.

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
            "ryjin_v0510_replay_{prefix}_{}_{id}",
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
                    if cand.exists() {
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
        self.run_with_env(args, &[])
    }

    fn run_with_env(&self, args: &[&str], extra_env: &[(&str, &str)]) -> std::process::Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ryjin"));
        cmd.arg("--root")
            .arg(&self.path)
            .arg("--python")
            .arg(&self.python)
            .args(args)
            .current_dir(&self.path)
            .env_remove("PYTEST_ADDOPTS")
            .stdin(Stdio::null());
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.output().unwrap()
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn parse_llm(out: &std::process::Output) -> Value {
    let stdout = String::from_utf8_lossy(&out.stdout);
    stdout
        .lines()
        .rev()
        .find_map(|ln| serde_json::from_str::<Value>(ln.trim()).ok())
        .unwrap_or_else(|| {
            panic!(
                "missing JSON summary\nstdout={stdout}\nstderr={}",
                String::from_utf8_lossy(&out.stderr)
            )
        })
}

#[test]
fn replay_getattr_variable_and_import_lru_precision() {
    let repo = TempRepo::new("getattr_lru");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n[tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
    );
    repo.write(
        "src/kinds.py",
        "import functools\n\n@functools.lru_cache\ndef kind(n):\n    return n % 7\n",
    );
    repo.write(
        "src/reads.py",
        "def read(value, name):\n    return getattr(value, name)\n\ndef other():\n    return 1\n",
    );
    repo.write(
        "tests/test_table.py",
        "from kinds import kind\n\nTABLE = [kind(i % 50) for i in range(300)]\n\ndef test_table():\n    assert len(TABLE) == 300\n",
    );
    repo.write(
        "tests/test_reads.py",
        "import reads\n\nAT_IMPORT = reads.read(1, 'real')\n\ndef test_reads():\n    assert reads.read(1, 'real') == 1\n",
    );

    let r1 = repo.run(&["--cold", "--replay-cache", "--llm", "-n", "1", "tests"]);
    assert_eq!(r1.status.code(), Some(0));

    let r2 = repo.run_with_env(
        &["--cold", "--replay-cache", "--llm", "-n", "1", "tests"],
        &[("TOTALLY_UNRELATED_VAR", "1")],
    );
    assert_eq!(r2.status.code(), Some(0));
    let j2 = parse_llm(&r2);
    assert_eq!(j2["backend"].as_str(), Some("replay-cache"), "j2={j2}");
    assert_eq!(j2["replay_hits"].as_u64(), Some(2), "j2={j2}");

    // Comment inside an unused function in a module with `getattr(value, name)` must still replay.
    repo.write(
        "src/reads.py",
        "def read(value, name):\n    return getattr(value, name)\n\ndef other():\n    # note\n    return 1\n",
    );
    let r3 = repo.run(&["--cold", "--replay-cache", "--llm", "-n", "1", "tests"]);
    assert_eq!(r3.status.code(), Some(0));
    let j3 = parse_llm(&r3);
    assert_eq!(j3["backend"].as_str(), Some("replay-cache"), "j3={j3}");
    assert_eq!(j3["replay_hits"].as_u64(), Some(2), "j3={j3}");

    // Editing the called function itself must invalidate and fail.
    repo.write(
        "src/reads.py",
        "def read(value, name):\n    return 99\n\ndef other():\n    # note\n    return 1\n",
    );
    let r4 = repo.run(&["--cold", "--replay-cache", "--llm", "-n", "1", "tests"]);
    assert_eq!(r4.status.code(), Some(1));
    let j4 = parse_llm(&r4);
    assert_eq!(j4["failed"].as_u64(), Some(1), "j4={j4}");

    // Dynamic getattr(fn, computed_name) must invalidate when a docstring changes.
    repo.write(
        "src/reads.py",
        "def read(value, name):\n    return getattr(value, name)\n\ndef other():\n    return 1\n",
    );
    repo.write(
        "src/doc_target.py",
        "def helper():\n    \"\"\"v1\"\"\"\n    return 1\n",
    );
    repo.write(
        "tests/test_dyn_doc.py",
        "import doc_target, reads\n\ndef test_dyn_doc():\n    assert reads.read(doc_target.helper, '__d' + 'oc__') == 'v1'\n",
    );
    let r5 = repo.run(&["--cold", "--replay-cache", "--llm", "-n", "1", "tests"]);
    assert_eq!(r5.status.code(), Some(0));
    repo.write(
        "src/doc_target.py",
        "def helper():\n    \"\"\"v2\"\"\"\n    return 1\n",
    );
    let r6 = repo.run(&["--cold", "--replay-cache", "--llm", "-n", "1", "tests"]);
    assert_eq!(
        r6.status.code(),
        Some(1),
        "r6={}",
        String::from_utf8_lossy(&r6.stdout)
    );
    assert_eq!(parse_llm(&r6)["failed"].as_u64(), Some(1));
}

#[test]
fn replay_cross_module_doc_and_firstlineno_invalidation() {
    let repo = TempRepo::new("cross_mod_doc");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n[tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
    );
    repo.write(
        "src/target.py",
        "def fn():\n    \"\"\"v1\"\"\"\n    return 1\n",
    );
    repo.write(
        "tests/test_meta.py",
        "import target\n\ndef test_doc():\n    assert target.fn.__doc__ == 'v1'\n\ndef test_lineno():\n    assert target.fn.__code__.co_firstlineno == 1\n",
    );

    let r1 = repo.run(&["--cold", "--replay-cache", "--llm", "-n", "1", "tests"]);
    assert_eq!(r1.status.code(), Some(0));

    let r2 = repo.run(&["--cold", "--replay-cache", "--llm", "-n", "1", "tests"]);
    assert_eq!(r2.status.code(), Some(0));
    assert_eq!(parse_llm(&r2)["backend"].as_str(), Some("replay-cache"));

    // Adding a comment above target.fn shifts co_firstlineno in another module.
    repo.write(
        "src/target.py",
        "# shifted\ndef fn():\n    \"\"\"v1\"\"\"\n    return 1\n",
    );
    let r3 = repo.run(&["--cold", "--replay-cache", "--llm", "-n", "1", "tests"]);
    assert_eq!(r3.status.code(), Some(1));
    assert_eq!(parse_llm(&r3)["failed"].as_u64(), Some(1));

    // Changing only the docstring invalidates __doc__ checks.
    repo.write(
        "src/target.py",
        "def fn():\n    \"\"\"v2\"\"\"\n    return 1\n",
    );
    let r4 = repo.run(&["--cold", "--replay-cache", "--llm", "-n", "1", "tests"]);
    assert_eq!(r4.status.code(), Some(1));
    assert_eq!(parse_llm(&r4)["failed"].as_u64(), Some(1));
}

#[test]
fn replay_shared_fixtures_cached_property_lazy_imports_and_dict_caches() {
    let repo = TempRepo::new("shared_state");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n[tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
    );
    repo.write("src/pkg/__init__.py", "");
    repo.write("src/pkg/f1.py", "def make():\n    return 1\n");
    repo.write(
        "src/pkg/m1.py",
        "_C = {}\ndef get():\n    if 1 not in _C:\n        _C[1] = make()\n    return _C[1]\ndef make():\n    return 1\n",
    );
    repo.write(
        "src/pkg/m2.py",
        "_X = None\ndef get():\n    global _X\n    if _X is None:\n        _X = make()\n    return _X\ndef make():\n    return 1\n",
    );
    repo.write(
        "src/pkg/m3.py",
        "import pathlib\n_C = {}\ndef get():\n    if 1 not in _C:\n        _C[1] = (pathlib.Path(__file__).parent / 'm3.txt').read_text()\n    return _C[1]\n",
    );
    repo.write("src/pkg/m3.txt", "one\n");
    repo.write(
        "src/pkg/m4.py",
        "import functools\nclass C:\n    @functools.cached_property\n    def v(self):\n        return make()\ndef make():\n    return 1\nONE = C()\n",
    );
    repo.write(
        "src/pkg/m8.py",
        "def get():\n    from pkg import m8late\n    return m8late.X\n",
    );
    repo.write(
        "src/pkg/m8late.py",
        "def make():\n    return 1\nX = make()\n",
    );
    repo.write("tests/data/f2.txt", "one\n");
    repo.write(
        "tests/conftest.py",
        "import pathlib, pytest\n@pytest.fixture(scope='session')\ndef made():\n    from pkg.f1 import make\n    return make()\n@pytest.fixture(scope='session')\ndef read():\n    return (pathlib.Path(__file__).parent / 'data' / 'f2.txt').read_text()\n",
    );
    for i in 0..3 {
        repo.write(
            &format!("tests/test_f1_{i}.py"),
            "def test_f1(made):\n    assert made == 1\n",
        );
        repo.write(
            &format!("tests/test_f2_{i}.py"),
            "def test_f2(read):\n    assert read == 'one\\n'\n",
        );
        repo.write(
            &format!("tests/test_m1_{i}.py"),
            "from pkg.m1 import get\ndef test_m1():\n    assert get() == 1\n",
        );
        repo.write(
            &format!("tests/test_m2_{i}.py"),
            "from pkg.m2 import get\ndef test_m2():\n    assert get() == 1\n",
        );
        repo.write(
            &format!("tests/test_m3_{i}.py"),
            "from pkg.m3 import get\ndef test_m3():\n    assert get() == 'one\\n'\n",
        );
        repo.write(
            &format!("tests/test_m4_{i}.py"),
            "from pkg.m4 import ONE\ndef test_m4():\n    assert ONE.v == 1\n",
        );
        repo.write(
            &format!("tests/test_m8_{i}.py"),
            "from pkg.m8 import get\ndef test_m8():\n    assert get() == 1\n",
        );
    }

    let r1 = repo.run(&["--cold", "--replay-cache", "--llm", "-n", "1", "tests"]);
    assert_eq!(r1.status.code(), Some(0));
    let j1 = parse_llm(&r1);
    assert_eq!(j1["passed"].as_u64(), Some(21), "j1={j1}");

    let r2 = repo.run(&["--cold", "--replay-cache", "--llm", "-n", "1", "tests"]);
    assert_eq!(r2.status.code(), Some(0));
    assert_eq!(parse_llm(&r2)["replay_hits"].as_u64(), Some(21));

    // Mutate each shared source and verify all 3 consumer files fail.
    for (rel, old, new, expected_fail) in [
        ("src/pkg/f1.py", "return 1", "return 2", 3u64),
        ("tests/data/f2.txt", "one", "two", 3u64),
        ("src/pkg/m1.py", "return 1", "return 2", 3u64),
        ("src/pkg/m2.py", "return 1", "return 2", 3u64),
        ("src/pkg/m3.txt", "one", "two", 3u64),
        ("src/pkg/m4.py", "return 1", "return 2", 3u64),
        ("src/pkg/m8late.py", "return 1", "return 2", 3u64),
    ] {
        let p = repo.path.join(rel);
        let orig = fs::read_to_string(&p).unwrap();
        fs::write(&p, orig.replace(old, new)).unwrap();
        let res = repo.run(&["--cold", "--replay-cache", "--llm", "-n", "1", "tests"]);
        let j = parse_llm(&res);
        assert_eq!(
            j["failed"].as_u64(),
            Some(expected_fail),
            "edit {rel} ({old} -> {new}) must fail {expected_fail} tests, got {j}"
        );
        fs::write(&p, orig).unwrap();
    }
}

#[test]
fn replay_edge_cases_missing_mod_sqlite_symlink_access_mp_and_settrace_thread() {
    let repo = TempRepo::new("edge_cases");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n[tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
    );
    repo.write("src/pkg/__init__.py", "");
    repo.write("src/pkg/t1.py", "def f():\n    return 1\n");
    repo.write("tests/data/o9a.txt", "one\n");
    repo.write("tests/data/o9b.txt", "two\n");
    repo.write("tests/data/o8.sh", "x\n");
    #[cfg(unix)]
    std::os::unix::fs::symlink("o9a.txt", repo.path.join("tests/data/o9.lnk")).unwrap();

    // Seed sqlite3 db with value 1.
    let db_path = repo.path.join("tests/data/o7.db");
    let st = Command::new(&repo.python)
        .args([
            "-c",
            &format!(
                "import sqlite3; c=sqlite3.connect({db_path:?}); c.execute('create table t (v integer)'); c.execute('insert into t values (1)'); c.commit(); c.close()"
            ),
        ])
        .status()
        .unwrap();
    assert!(st.success());

    repo.write(
        "tests/test_missing_mod.py",
        "def test_o2():\n    try:\n        import pkg.o2\n    except ImportError:\n        return\n    assert False\n",
    );
    repo.write(
        "tests/test_sqlite.py",
        "import pathlib, sqlite3\ndef test_o7():\n    db = pathlib.Path(__file__).parent / 'data' / 'o7.db'\n    c = sqlite3.connect(f'{db.as_uri()}?mode=ro', uri=True)\n    assert c.execute('select v from t').fetchone() == (1,)\n    c.close()\n",
    );
    repo.write(
        "tests/test_mp.py",
        "import multiprocessing\ndef _id(x):\n    return x\ndef test_mp():\n    with multiprocessing.get_context('spawn').Pool(1) as p:\n        assert p.map(_id, [1]) == [1]\n",
    );
    repo.write(
        "tests/test_thread.py",
        "from concurrent.futures import ThreadPoolExecutor\nfrom pkg.t1 import f\ndef test_t1():\n    with ThreadPoolExecutor(1) as e:\n        assert e.submit(f).result() == 1\n",
    );
    #[cfg(unix)]
    {
        repo.write(
            "tests/test_symlink.py",
            "import pathlib\ndef test_o9():\n    assert (pathlib.Path(__file__).parent / 'data' / 'o9.lnk').read_text() == 'one\\n'\n",
        );
        repo.write(
            "tests/test_access.py",
            "import os, pathlib\ndef test_o8():\n    assert not os.access(pathlib.Path(__file__).parent / 'data' / 'o8.sh', os.X_OK)\n",
        );
    }

    let r1 = repo.run_with_env(
        &["--cold", "--replay-cache", "--llm", "-n", "1", "tests"],
        &[("RYJIN_FORCE_SETTRACE", "1")],
    );
    assert_eq!(
        r1.status.code(),
        Some(0),
        "r1 stdout={}\nr1 stderr={}",
        String::from_utf8_lossy(&r1.stdout),
        String::from_utf8_lossy(&r1.stderr)
    );
    let j1 = parse_llm(&r1);
    let unreplayed = j1["replay_unreplayed"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        unreplayed
            .iter()
            .any(|row| row["test_file"].as_str() == Some("tests/test_mp.py")
                && row["mode"].as_str() == Some("non_hermetic")),
        "expected multiprocessing test to be non_hermetic, got {unreplayed:?}"
    );

    // 1. Create missing module pkg.o2.
    repo.write("src/pkg/o2.py", "");
    let rm = repo.run_with_env(
        &["--cold", "--replay-cache", "--llm", "-n", "1", "tests"],
        &[("RYJIN_FORCE_SETTRACE", "1")],
    );
    assert_eq!(parse_llm(&rm)["failed"].as_u64(), Some(1));
    fs::remove_file(repo.path.join("src/pkg/o2.py")).unwrap();

    // 2. Rewrite sqlite3 db with identical size and value 2.
    let st2 = Command::new(&repo.python)
        .args([
            "-c",
            &format!(
                "import os, sqlite3; os.unlink({db_path:?}); c=sqlite3.connect({db_path:?}); c.execute('create table t (v integer)'); c.execute('insert into t values (2)'); c.commit(); c.close()"
            ),
        ])
        .status()
        .unwrap();
    assert!(st2.success());
    let rs = repo.run_with_env(
        &["--cold", "--replay-cache", "--llm", "-n", "1", "tests"],
        &[("RYJIN_FORCE_SETTRACE", "1")],
    );
    assert_eq!(parse_llm(&rs)["failed"].as_u64(), Some(1));

    // 3. Threaded function edit under RYJIN_FORCE_SETTRACE=1 (Python 3.11 path).
    repo.write("src/pkg/t1.py", "def f():\n    return 2\n");
    let rt = repo.run_with_env(
        &["--cold", "--replay-cache", "--llm", "-n", "1", "tests"],
        &[("RYJIN_FORCE_SETTRACE", "1")],
    );
    assert_eq!(parse_llm(&rt)["failed"].as_u64(), Some(2));
    repo.write("src/pkg/t1.py", "def f():\n    return 1\n");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // 4. Repoint symlink.
        let lnk = repo.path.join("tests/data/o9.lnk");
        fs::remove_file(&lnk).unwrap();
        std::os::unix::fs::symlink("o9b.txt", &lnk).unwrap();
        let rl = repo.run_with_env(
            &["--cold", "--replay-cache", "--llm", "-n", "1", "tests"],
            &[("RYJIN_FORCE_SETTRACE", "1")],
        );
        assert_eq!(parse_llm(&rl)["failed"].as_u64(), Some(2));

        // 5. Toggle executable bit for os.access.
        let sh = repo.path.join("tests/data/o8.sh");
        fs::set_permissions(&sh, fs::Permissions::from_mode(0o755)).unwrap();
        let ra = repo.run_with_env(
            &["--cold", "--replay-cache", "--llm", "-n", "1", "tests"],
            &[("RYJIN_FORCE_SETTRACE", "1")],
        );
        assert_eq!(parse_llm(&ra)["failed"].as_u64(), Some(3));
    }
}
