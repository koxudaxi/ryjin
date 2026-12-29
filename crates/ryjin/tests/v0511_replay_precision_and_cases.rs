use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn ryjin_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_ryjin"))
}

fn find_python() -> String {
    if let Ok(p) = std::env::var("RYJIN_TEST_PYTHON")
        && !p.trim().is_empty()
    {
        return p;
    }
    let venv_unix = Path::new(".venv/bin/python");
    if venv_unix.exists() {
        return venv_unix.to_string_lossy().into_owned();
    }
    let venv_win = Path::new(".venv/Scripts/python.exe");
    if venv_win.exists() {
        return venv_win.to_string_lossy().into_owned();
    }
    "python3".to_string()
}

struct TempRepo {
    path: PathBuf,
    python: String,
}

impl TempRepo {
    fn new(prefix: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ryjin_v0511_{prefix}_{}_{}",
            std::process::id(),
            id
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self {
            path: dir,
            python: find_python(),
        }
    }

    fn write(&self, rel: &str, content: &str) {
        let p = self.path.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(p, content).unwrap();
    }

    fn run_with_env(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        let mut cmd = Command::new(ryjin_bin());
        cmd.arg("run")
            .arg("--python")
            .arg(&self.python)
            .args(args)
            .current_dir(&self.path);
        for (k, v) in env {
            cmd.env(k, v);
        }
        cmd.output().expect("run ryjin")
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_with_env(args, &[])
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn parse_llm(out: &Output) -> Value {
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text
        .lines()
        .rev()
        .find(|l| l.contains("\"t\":\"summary\""))
        .unwrap_or_else(|| {
            panic!(
                "missing llm summary:\nstdout={text}\nstderr={}",
                String::from_utf8_lossy(&out.stderr)
            )
        });
    serde_json::from_str(line).unwrap()
}

#[test]
fn replay_scope_unused_introspect_exec_env_and_fresh_checkout_pycache() {
    let bodies = [
        ("exec", "exec(\"x = 1\", {})"),
        ("lineno", "return sys._getframe().f_lineno"),
        ("doc", "return __doc__"),
        ("copos", "return (lambda: 1).__code__.co_positions()"),
        ("getattr", "return getattr(value, name)"),
    ];
    for (tag, body) in bodies {
        let repo = TempRepo::new(&format!("scope_{tag}"));
        repo.write(
            "pyproject.toml",
            "[project]\nname = \"x\"\nversion = \"0\"\n[tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
        );
        repo.write(
            "src/helper.py",
            &format!(
                "import os\nimport sys\nKEY = \"MINI_KEY\"\n\ndef one(value=1, name=\"real\"):\n    {body}\n\ndef two():\n    return 2\n"
            ),
        );
        repo.write(
            "src/other.py",
            "def used():\n    return 1\n\ndef unused():\n    return 1\n",
        );
        repo.write(
            "tests/test_fast.py",
            "import helper\nimport other\n\ndef test_fast():\n    assert helper.two() + other.used() == 3\n",
        );
        assert_eq!(
            repo.run(&["--cold", "--replay-cache", "--llm", "-n", "1", "tests"])
                .status
                .code(),
            Some(0)
        );
        repo.write(
            "src/other.py",
            "def used():\n    return 1\n\ndef unused():\n    # a note\n    return 1\n",
        );
        let r = repo.run(&["--cold", "--replay-cache", "--llm", "-n", "1", "tests"]);
        assert_eq!(r.status.code(), Some(0));
        let j = parse_llm(&r);
        assert_eq!(
            j["backend"].as_str(),
            Some("replay-cache"),
            "tag={tag} j={j}"
        );
        assert_eq!(j["replay_hits"].as_u64(), Some(1), "tag={tag} j={j}");
    }

    // Exact runtime env tracking ignores unrelated FOO=1 even with constant-key get and setdefault.
    for (tag, body) in [
        ("const_key", "return os.environ.get(KEY)"),
        (
            "setdefault",
            "return os.environ.setdefault(\"MINI_KEY\", \"1\")",
        ),
    ] {
        let repo = TempRepo::new(&format!("env_{tag}"));
        repo.write(
            "pyproject.toml",
            "[project]\nname = \"x\"\nversion = \"0\"\n[tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
        );
        repo.write(
            "src/helper.py",
            &format!("import os\nKEY = \"MINI_KEY\"\n\ndef one():\n    {body}\n"),
        );
        repo.write(
            "tests/test_env.py",
            "import helper\n\ndef test_env():\n    assert helper.one() in (None, \"1\", \"ok\")\n",
        );
        assert_eq!(
            repo.run(&["--cold", "--replay-cache", "--llm", "-n", "1", "tests"])
                .status
                .code(),
            Some(0)
        );
        let r_foo = repo.run_with_env(
            &["--cold", "--replay-cache", "--llm", "-n", "1", "tests"],
            &[("TOTALLY_UNRELATED_FOO", "1")],
        );
        assert_eq!(parse_llm(&r_foo)["backend"].as_str(), Some("replay-cache"));
        let r_real = repo.run_with_env(
            &["--cold", "--replay-cache", "--llm", "-n", "1", "tests"],
            &[("MINI_KEY", "boom")],
        );
        assert_eq!(r_real.status.code(), Some(1), "tag={tag}");
    }

    // Executed exec() does not widen invalidation to comments in unrelated modules.
    let exec_repo = TempRepo::new("exec_active");
    exec_repo.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n[tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
    );
    exec_repo.write("src/other.py", "def used():\n    return 1\n");
    exec_repo.write(
        "tests/test_exec.py",
        "import other\n\ndef test_exec():\n    ns = {}\n    exec(\"y = 2\", ns)\n    assert ns[\"y\"] + other.used() == 3\n",
    );
    assert_eq!(
        exec_repo
            .run(&["--cold", "--replay-cache", "--llm", "-n", "1", "tests"])
            .status
            .code(),
        Some(0)
    );
    exec_repo.write("src/other.py", "def used():\n    # comment\n    return 1\n");
    let er = exec_repo.run(&["--cold", "--replay-cache", "--llm", "-n", "1", "tests"]);
    assert_eq!(parse_llm(&er)["backend"].as_str(), Some("replay-cache"));

    // Fresh checkout creating __pycache__ inside an inspected directory must replay on run 2.
    let pyc_repo = TempRepo::new("fresh_pycache");
    pyc_repo.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n",
    );
    pyc_repo.write("tests/data/sample.py", "X = 1\n");
    pyc_repo.write(
        "tests/test_dir.py",
        "import pathlib, sys\nD = pathlib.Path(__file__).parent / \"data\"\ndef test_dir():\n    assert D.is_dir()\n    sys.path.insert(0, str(D))\n    import sample\n    assert sample.X == 1\n    assert D.is_dir()\n",
    );
    assert_eq!(
        pyc_repo
            .run(&["--cold", "--replay-cache", "--llm", "-n", "1", "tests"])
            .status
            .code(),
        Some(0)
    );
    let r2 = pyc_repo.run(&["--cold", "--replay-cache", "--llm", "-n", "1", "tests"]);
    assert_eq!(r2.status.code(), Some(0));
    assert_eq!(
        parse_llm(&r2)["backend"].as_str(),
        Some("replay-cache"),
        "r2={}",
        parse_llm(&r2)
    );
}

#[test]
fn replay_cov_branch_line_shifts_with_class_doc_multiline_const_lambda_and_tc() {
    let repo = TempRepo::new("cov_anchors");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n[tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
    );
    repo.write("src/pkg/__init__.py", "");
    repo.write(
        "src/pkg/anchors.py",
        r#"from typing import TYPE_CHECKING

if TYPE_CHECKING:
    from typing import Any

TABLE = {
    "a": 1,
    "b": 2,
}

FN = (
    lambda x: x + 1
    if x > 0
    else 0
)

class Holder:
    """Class docstring."""

    def compute(self, x: int) -> int:
        if x in TABLE:
            return FN(TABLE[x])
        return -1
"#,
    );
    repo.write(
        "tests/test_anchors.py",
        "from pkg.anchors import Holder\n\ndef test_compute():\n    assert Holder().compute(\"a\") == 2\n",
    );
    let cov1 = repo.path.join("cov1.json");
    let r1 = repo.run(&[
        "--cold",
        "--replay-cache",
        "--cov=pkg",
        "--cov-branch",
        "--cov-report",
        &format!("json:{}", cov1.display()),
        "--llm",
        "-n",
        "1",
        "tests",
    ]);
    assert_eq!(r1.status.code(), Some(0));

    // Shift lines inside Holder.compute by inserting a comment before TABLE and inside Holder.
    repo.write(
        "src/pkg/anchors.py",
        r#"from typing import TYPE_CHECKING

if TYPE_CHECKING:
    from typing import Any

# shifted header comment
TABLE = {
    "a": 1,
    "b": 2,
}

FN = (
    lambda x: x + 1
    if x > 0
    else 0
)

class Holder:
    """Class docstring."""

    def compute(self, x: int) -> int:
        # shifted body comment
        if x in TABLE:
            return FN(TABLE[x])
        return -1
"#,
    );
    let cov2 = repo.path.join("cov2.json");
    let r2 = repo.run(&[
        "--cold",
        "--replay-cache",
        "--cov=pkg",
        "--cov-branch",
        "--cov-report",
        &format!("json:{}", cov2.display()),
        "--llm",
        "-n",
        "1",
        "tests",
    ]);
    assert_eq!(r2.status.code(), Some(0));
    let j2 = parse_llm(&r2);
    assert_eq!(j2["backend"].as_str(), Some("replay-cache"), "j2={j2}");
    assert_eq!(j2["replay_hits"].as_u64(), Some(1), "j2={j2}");
}

#[test]
fn replay_stateful_patterns_non_data_py_probes_and_code_introspection() {
    let repo = TempRepo::new("v0511_cases");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n[tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
    );
    repo.write("src/pkg/__init__.py", "");
    repo.write(
        "src/pkg/a1.py",
        "class C:\n    _v = None\n    def v(self):\n        if self._v is None:\n            self._v = make()\n        return self._v\ndef make():\n    return 1\nONE = C()\n",
    );
    repo.write(
        "src/pkg/a2.py",
        "class C:\n    _v = {}\n    @classmethod\n    def v(cls):\n        if 'x' not in cls._v:\n            cls._v['x'] = make()\n        return cls._v['x']\ndef make():\n    return 1\n",
    );
    repo.write(
        "src/pkg/a3.py",
        "def once(f):\n    kept = []\n    def go():\n        if not kept:\n            kept.append(f())\n        return kept[0]\n    return go\n@once\ndef get():\n    return make()\ndef make():\n    return 1\n",
    );
    repo.write(
        "src/pkg/a3n.py",
        "def once(f):\n    done = False\n    val = None\n    def go():\n        nonlocal done, val\n        if not done:\n            val = f()\n            done = True\n        return val\n    return go\n@once\ndef get():\n    return make()\ndef make():\n    return 1\n",
    );
    repo.write(
        "src/pkg/a4.py",
        "_C = {}\ndef get(k, make):\n    if k not in _C:\n        _C[k] = make()\n    return _C[k]\n",
    );
    repo.write("src/pkg/a4m.py", "def make():\n    return 1\n");
    repo.write(
        "src/pkg/a5.py",
        "from pkg.a5b import make\n_C = {}\ndef get():\n    if 1 not in _C:\n        _C[1] = make()\n    return _C[1]\n",
    );
    repo.write(
        "src/pkg/a5b.py",
        "from pkg.a5c import deep\ndef make():\n    return deep()\n",
    );
    repo.write("src/pkg/a5c.py", "def deep():\n    return 1\n");
    repo.write(
        "src/pkg/a8.py",
        "class kept:\n    def __init__(self, f):\n        self.f = f\n    def __set_name__(self, o, n):\n        self.n = n\n    def __get__(self, i, o):\n        v = i.__dict__[self.n] = self.f(i)\n        return v\nclass C:\n    @kept\n    def v(self):\n        return make()\ndef make():\n    return 1\nONE = C()\n",
    );
    repo.write("src/pkg/i3.py", "def f():\n    return 'one'\n");
    repo.write("src/pkg/i4.py", "def f():\n    return len('one')\n");
    repo.write(
        "src/pkg/i8.py",
        "import warnings\ndef f():\n    warnings.warn('x', stacklevel=1)\n",
    );
    repo.write("tests/samples/l1.py", "X = 1\n");
    repo.write("tests/samples/l2.py", "X = 1\n");
    for i in 0..3 {
        repo.write(
            &format!("tests/test_a1_{i}.py"),
            "from pkg.a1 import ONE\ndef test_a1():\n    assert ONE.v() == 1\n",
        );
        repo.write(
            &format!("tests/test_a2_{i}.py"),
            "from pkg.a2 import C\ndef test_a2():\n    assert C.v() == 1\n",
        );
        repo.write(
            &format!("tests/test_a3_{i}.py"),
            "from pkg.a3 import get\ndef test_a3():\n    assert get() == 1\n",
        );
        repo.write(
            &format!("tests/test_a3n_{i}.py"),
            "from pkg.a3n import get\ndef test_a3n():\n    assert get() == 1\n",
        );
        repo.write(
            &format!("tests/test_a4_{i}.py"),
            "from pkg.a4 import get\nfrom pkg.a4m import make\ndef test_a4():\n    assert get('a4', make) == 1\n",
        );
        repo.write(
            &format!("tests/test_a5_{i}.py"),
            "from pkg.a5 import get\ndef test_a5():\n    assert get() == 1\n",
        );
        repo.write(
            &format!("tests/test_a8_{i}.py"),
            "from pkg.a8 import ONE\ndef test_a8():\n    assert ONE.v == 1\n",
        );
    }
    repo.write(
        "tests/test_i3.py",
        "import pkg.i3\ndef test_i3():\n    assert 'one' in pkg.i3.f.__code__.co_consts\n",
    );
    repo.write(
        "tests/test_i4.py",
        "import dis, pkg.i4\ndef test_i4():\n    assert 'len' in [i.argval for i in dis.get_instructions(pkg.i4.f)]\n",
    );
    repo.write(
        "tests/test_i8.py",
        "import pytest\nfrom pkg.i8 import f\ndef test_i8():\n    with pytest.warns(UserWarning) as w:\n        f()\n    assert w[0].lineno == 3\n",
    );
    repo.write(
        "tests/test_l1.py",
        "import pathlib\ndef test_l1():\n    assert (pathlib.Path(__file__).parent / 'samples' / 'l1.py').stat().st_size == 6\n",
    );
    repo.write(
        "tests/test_l2.py",
        "import pathlib\ndef test_l2():\n    assert (pathlib.Path(__file__).parent / 'samples' / 'l2.py').exists()\n",
    );

    assert_eq!(
        repo.run(&["--cold", "--replay-cache", "--llm", "-n", "1", "tests"])
            .status
            .code(),
        Some(0)
    );
    let checks: &[(&str, &str, &str, u64)] = &[
        ("src/pkg/a1.py", "return 1\n", "return 2\n", 3),
        ("src/pkg/a2.py", "return 1\n", "return 2\n", 3),
        ("src/pkg/a3.py", "return 1\n", "return 2\n", 3),
        ("src/pkg/a3n.py", "return 1\n", "return 2\n", 3),
        ("src/pkg/a4m.py", "return 1\n", "return 2\n", 3),
        ("src/pkg/a5c.py", "return 1\n", "return 2\n", 3),
        ("src/pkg/a8.py", "return 1\n", "return 2\n", 3),
        ("src/pkg/i3.py", "'one'", "'two'", 1),
        ("src/pkg/i4.py", "len(", "str(", 1),
        ("src/pkg/i8.py", "def f", "# note\ndef f", 1),
        ("tests/samples/l1.py", "X = 1", "X = 100", 1),
    ];
    for &(rel, from, to, expected_fail) in checks {
        let p = repo.path.join(rel);
        let orig = fs::read_to_string(&p).unwrap();
        fs::write(&p, orig.replacen(from, to, 1)).unwrap();
        let r = repo.run(&["--cold", "--replay-cache", "--llm", "-n", "1", "tests"]);
        let j = parse_llm(&r);
        assert_eq!(j["failed"].as_u64(), Some(expected_fail), "edit {rel}: {j}");
        fs::write(&p, orig).unwrap();
    }
    fs::remove_file(repo.path.join("tests/samples/l2.py")).unwrap();
    let rl2 = repo.run(&["--cold", "--replay-cache", "--llm", "-n", "1", "tests"]);
    assert_eq!(
        parse_llm(&rl2)["failed"].as_u64(),
        Some(1),
        "remove l2.py: {}",
        parse_llm(&rl2)
    );
}
