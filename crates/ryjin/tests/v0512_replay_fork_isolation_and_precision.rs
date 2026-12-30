use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn ryjin_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_ryjin"))
}

fn find_python() -> String {
    std::env::var("RYJIN_TEST_PYTHON")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| {
            let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
            for rel in [".venv/bin/python", ".venv/Scripts/python.exe"] {
                let cand = repo_root.join(rel);
                if cand.exists() {
                    let abs = std::path::absolute(&cand).unwrap_or(cand);
                    return abs.to_string_lossy().to_string();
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
        })
}

struct TempRepo {
    path: PathBuf,
    python: String,
}

impl TempRepo {
    fn new(prefix: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ryjin_v0512_{prefix}_{}_{}",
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

    fn run(&self, args: &[&str]) -> Output {
        let mut cmd = Command::new(ryjin_bin());
        if let Some((first, rest)) = args.split_first()
            && *first == "run"
        {
            cmd.arg(first)
                .arg("--root")
                .arg(&self.path)
                .arg("--python")
                .arg(&self.python)
                .args(rest);
        } else {
            cmd.arg("--root")
                .arg(&self.path)
                .arg("--python")
                .arg(&self.python)
                .args(args);
        }
        cmd.current_dir(&self.path)
            .env_remove("PYTEST_ADDOPTS")
            .stdin(Stdio::null())
            .output()
            .expect("run ryjin")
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
fn replay_precision_lineno_getframe_code_names_and_local_list() {
    for (idx, body) in [
        "return ast.parse(\"1\").body[0].lineno",
        "return 1 if sys._getframe() else 0",
        "return 1 if one.__code__.co_names else 0",
    ]
    .iter()
    .enumerate()
    {
        let repo = TempRepo::new(&format!("introspect_{idx}"));
        repo.write(
            "pyproject.toml",
            "[project]\nname = \"x\"\nversion = \"0\"\n[tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
        );
        repo.write(
            "src/helper.py",
            &format!("import ast\nimport sys\n\ndef one():\n    {body}\n"),
        );
        repo.write(
            "src/other.py",
            "def unused():\n    return 1\n\ndef used():\n    return 1\n",
        );
        repo.write(
            "tests/test_slow.py",
            "import helper\nimport other\n\ndef test_slow():\n    assert helper.one() + other.used() == 2\n",
        );
        let rec = parse_llm(&repo.run(&[
            "run",
            "--cold",
            "-n",
            "1",
            "--llm",
            "--replay-cache",
            "tests",
        ]));
        assert_eq!(rec["passed"], 1, "record failed for {body}: {rec}");

        repo.write(
            "src/other.py",
            "def unused():\n    # a note\n    return 1\n\ndef used():\n    return 1\n",
        );
        let rep = parse_llm(&repo.run(&[
            "run",
            "--cold",
            "-n",
            "1",
            "--llm",
            "--replay-cache",
            "tests",
        ]));
        assert_eq!(rep["passed"], 1, "replay failed for {body}: {rep}");
        assert_eq!(
            (rep["replay_hits"].as_u64(), rep["replay_misses"].as_u64()),
            (Some(1), Some(0)),
            "expected replay hit on comment edit for {body}: {rep}"
        );

        if *body == "return 1 if one.__code__.co_names else 0" {
            repo.write(
                "src/helper.py",
                "import ast\nimport sys\n\ndef one():\n    return 0\n",
            );
            let inv = parse_llm(&repo.run(&[
                "run",
                "--cold",
                "-n",
                "1",
                "--llm",
                "--replay-cache",
                "tests",
            ]));
            assert_eq!(
                inv["failed"], 1,
                "expected body edit invalidation for co_names: {inv}"
            );
        }
    }

    let repo = TempRepo::new("local_list");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n[tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
    );
    repo.write(
        "src/core.py",
        "def run(work):\n    out = []\n    out.append(work())\n    return out\n",
    );
    repo.write("src/a.py", "def work():\n    return 1\n");
    repo.write("src/b.py", "def work():\n    return 1\n");
    repo.write(
        "tests/test_a.py",
        "import a\nimport core\n\ndef test_a():\n    assert core.run(a.work) != [0]\n",
    );
    repo.write(
        "tests/test_b.py",
        "import a\nimport b\nimport core\n\ndef test_b():\n    assert core.run(b.work) == [1]\n",
    );
    let rec = parse_llm(&repo.run(&[
        "run",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--replay-cache",
        "tests",
    ]));
    assert_eq!(rec["passed"], 2, "{rec}");

    repo.write("src/a.py", "def work():\n    return 2\n");
    let rep = parse_llm(&repo.run(&[
        "run",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--replay-cache",
        "tests",
    ]));
    assert_eq!(rep["passed"], 2, "{rep}");
    #[cfg(unix)]
    assert_eq!(
        rep["replay_misses"], 1,
        "local list should not leak a.py into test_b: {rep}"
    );
}

#[test]
fn replay_getdoc_caplog_and_lazy_data_fill() {
    let repo_doc = TempRepo::new("getdoc");
    repo_doc.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n[tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
    );
    repo_doc.write("src/pkg/__init__.py", "");
    repo_doc.write(
        "src/pkg/d4.py",
        "class C:\n    def f(self):\n        'one'\n",
    );
    repo_doc.write(
        "tests/test_d4.py",
        "import inspect, pkg.d4\ndef test_d4():\n    assert inspect.getdoc(pkg.d4.C.f) == 'one'\n",
    );
    assert_eq!(
        parse_llm(&repo_doc.run(&[
            "run",
            "--cold",
            "-n",
            "1",
            "--llm",
            "--replay-cache",
            "tests"
        ]))["passed"],
        1
    );
    repo_doc.write(
        "src/pkg/d4.py",
        "class C:\n    # note\n    def f(self):\n        'one'\n",
    );
    let hit = parse_llm(&repo_doc.run(&[
        "run",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--replay-cache",
        "tests",
    ]));
    assert_eq!(
        (hit["replay_hits"].as_u64(), hit["replay_misses"].as_u64()),
        (Some(1), Some(0)),
        "comment edit should replay getdoc: {hit}"
    );
    repo_doc.write(
        "src/pkg/d4.py",
        "class C:\n    def f(self):\n        'two'\n",
    );
    let fail = parse_llm(&repo_doc.run(&[
        "run",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--replay-cache",
        "tests",
    ]));
    assert_eq!(
        fail["failed"], 1,
        "docstring edit must invalidate getdoc: {fail}"
    );

    let repo_cap = TempRepo::new("caplog");
    repo_cap.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n[tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
    );
    repo_cap.write("src/pkg/__init__.py", "");
    repo_cap.write(
        "src/pkg/d1.py",
        "import logging\ndef f():\n    logging.getLogger('x').warning('hi')\n",
    );
    repo_cap.write(
        "tests/test_d1.py",
        "from pkg.d1 import f\ndef test_d1(caplog):\n    f()\n    assert 'd1.py:3' in caplog.text\n",
    );
    assert_eq!(
        parse_llm(&repo_cap.run(&[
            "run",
            "--cold",
            "-n",
            "1",
            "--llm",
            "--replay-cache",
            "tests"
        ]))["passed"],
        1
    );
    repo_cap.write(
        "src/pkg/d1.py",
        "import logging\n# note\ndef f():\n    logging.getLogger('x').warning('hi')\n",
    );
    let fail = parse_llm(&repo_cap.run(&[
        "run",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--replay-cache",
        "tests",
    ]));
    assert_eq!(
        fail["failed"], 1,
        "line shift must invalidate caplog.text: {fail}"
    );

    let repo_c4 = TempRepo::new("c4_lazy_data");
    repo_c4.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n[tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
    );
    repo_c4.write("src/pkg/__init__.py", "");
    repo_c4.write("src/pkg/c4.txt", "one\n");
    repo_c4.write(
        "src/pkg/c4.py",
        "import pathlib\nREG = []\ndef fill():\n    REG.append((pathlib.Path(__file__).parent / 'c4.txt').read_text())\ndef get():\n    if not REG:\n        fill()\n    return REG[0]\n",
    );
    for i in 0..3 {
        repo_c4.write(
            &format!("tests/test_c4_{i}.py"),
            "from pkg.c4 import get\ndef test_c4():\n    assert get() == 'one\\n'\n",
        );
    }
    assert_eq!(
        parse_llm(&repo_c4.run(&[
            "run",
            "--cold",
            "-n",
            "1",
            "--llm",
            "--replay-cache",
            "tests"
        ]))["passed"],
        3
    );
    repo_c4.write("src/pkg/c4.txt", "two\n");
    let fail = parse_llm(&repo_c4.run(&[
        "run",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--replay-cache",
        "tests",
    ]));
    assert_eq!(
        fail["failed"], 3,
        "lazy data fill must invalidate all 3 files: {fail}"
    );
}

#[cfg(unix)]
#[test]
fn replay_fork_isolation_shared_state_cases() {
    let cases: &[(&str, &str, &str, &str, &str)] = &[
        (
            "a1",
            "REG = []\ndef fill():\n    REG.append(make())\ndef get():\n    if not REG:\n        fill()\n    return REG[0]\ndef make():\n    return 1\n",
            "from pkg import a1\ndef test_a1():\n    assert a1.get() == 1\n",
            "    return 1\n",
            "    return 2\n",
        ),
        (
            "a2",
            "class Cache:\n    def __init__(self):\n        self.d = {}\n    def look(self, k):\n        return self.d.get(k)\n    def keep(self, k, v):\n        self.d[k] = v\n        return v\nCACHE = Cache()\ndef get():\n    v = CACHE.look(1)\n    return CACHE.keep(1, make()) if v is None else v\ndef make():\n    return 1\n",
            "from pkg import a2\ndef test_a2():\n    assert a2.get() == 1\n",
            "    return 1\n",
            "    return 2\n",
        ),
        (
            "a4",
            "class C:\n    def __getattr__(self, name):\n        if name != 'v':\n            raise AttributeError(name)\n        self.v = make()\n        return self.v\nONE = C()\ndef make():\n    return 1\n",
            "from pkg import a4\ndef test_a4():\n    assert a4.ONE.v == 1\n",
            "    return 1\n",
            "    return 2\n",
        ),
        (
            "a5",
            "class D(dict):\n    def __missing__(self, k):\n        v = self[k] = make()\n        return v\nT = D()\ndef make():\n    return 1\n",
            "from pkg import a5\ndef test_a5():\n    assert a5.T[1] == 1\n",
            "    return 1\n",
            "    return 2\n",
        ),
        (
            "a6",
            "import collections\nT = collections.defaultdict(lambda: make())\ndef make():\n    return 1\n",
            "from pkg import a6\ndef test_a6():\n    assert a6.T[1] == 1\n",
            "    return 1\n",
            "    return 2\n",
        ),
        (
            "a7",
            "class C:\n    pass\nONE = C()\ndef make():\n    return 1\ndef fill(x):\n    x.v = make()\n",
            "from pkg.a7 import ONE, fill\ndef test_a7():\n    if not hasattr(ONE, 'v'):\n        fill(ONE)\n    assert ONE.v == 1\n",
            "return 1",
            "return 2",
        ),
        (
            "b1",
            "import concurrent.futures\n_C = {}\ndef get():\n    if 1 not in _C:\n        with concurrent.futures.ThreadPoolExecutor(1) as p:\n            _C[1] = p.submit(make).result()\n    return _C[1]\ndef make():\n    return 1\n",
            "from pkg import b1\ndef test_b1():\n    assert b1.get() == 1\n",
            "    return 1\n",
            "    return 2\n",
        ),
    ];

    let repo = TempRepo::new("shared_state");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n[tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
    );
    repo.write("src/pkg/__init__.py", "");
    repo.write("tests/data/c3.txt", "one\n");
    for i in 0..3 {
        repo.write(
            &format!("tests/test_c3_{i}.py"),
            "import linecache, pathlib\nD = pathlib.Path(__file__).parent / 'data'\ndef test_c3():\n    assert linecache.getline(str(D / 'c3.txt'), 1) == 'one\\n'\n",
        );
    }
    for (name, mod_src, test_src, _, _) in cases {
        repo.write(&format!("src/pkg/{name}.py"), mod_src);
        for i in 0..3 {
            repo.write(&format!("tests/test_{name}_{i}.py"), test_src);
        }
    }

    let expected_total = (cases.len() + 1) * 3;
    let rec = parse_llm(&repo.run(&[
        "run",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--replay-cache",
        "tests",
    ]));
    assert_eq!(rec["passed"], expected_total as u64, "{rec}");

    repo.write("tests/data/c3.txt", "two\n");
    for (name, mod_src, _, old_s, new_s) in cases {
        repo.write(
            &format!("src/pkg/{name}.py"),
            &mod_src.replacen(old_s, new_s, 1),
        );
    }
    let rep = parse_llm(&repo.run(&[
        "run",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--replay-cache",
        "tests",
    ]));
    assert_eq!(
        rep["failed"], expected_total as u64,
        "all shared-state files must fail: {rep}"
    );
}

#[test]
fn replay_codex_regressions_co_consts_doc_session_fixture_and_sessionfinish() {
    let repo_doc = TempRepo::new("co_consts_doc");
    repo_doc.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n[tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
    );
    repo_doc.write("src/helper.py", "def f():\n    'one'\n    return 1\n");
    repo_doc.write("src/other.py", "def unused():\n    return 1\n");
    repo_doc.write(
        "tests/test_consts.py",
        "import helper\nimport other\ndef test_consts():\n    assert helper.f.__code__.co_consts[0] == 'one'\n    assert other.unused() == 1\n",
    );
    assert_eq!(
        parse_llm(&repo_doc.run(&[
            "run",
            "--cold",
            "-n",
            "1",
            "--llm",
            "--replay-cache",
            "tests"
        ]))["passed"],
        1
    );
    repo_doc.write(
        "src/other.py",
        "def unused():\n    # comment only\n    return 1\n",
    );
    let hit = parse_llm(&repo_doc.run(&[
        "run",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--replay-cache",
        "tests",
    ]));
    assert_eq!(
        (hit["replay_hits"].as_u64(), hit["replay_misses"].as_u64()),
        (Some(1), Some(0)),
        "unrelated comment edit should replay co_consts check: {hit}"
    );
    repo_doc.write("src/helper.py", "def f():\n    'two'\n    return 1\n");
    let fail = parse_llm(&repo_doc.run(&[
        "run",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--replay-cache",
        "tests",
    ]));
    assert_eq!(
        fail["failed"], 1,
        "docstring edit must invalidate co_consts inspection: {fail}"
    );

    let repo_sess = TempRepo::new("session_fixture_once");
    repo_sess.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n",
    );
    repo_sess.write(
        "tests/conftest.py",
        "import pathlib, pytest\n@pytest.fixture(scope='session')\ndef counter(tmp_path_factory):\n    p = pathlib.Path(__file__).parent / 'count.txt'\n    n = int(p.read_text()) + 1 if p.exists() else 1\n    p.write_text(str(n))\n    return n\n",
    );
    repo_sess.write(
        "tests/test_one.py",
        "def test_one(counter):\n    assert counter == 1\n",
    );
    repo_sess.write(
        "tests/test_two.py",
        "def test_two(counter):\n    assert counter == 1\n",
    );
    let sess_res = parse_llm(&repo_sess.run(&[
        "run",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--replay-cache",
        "tests",
    ]));
    assert_eq!(
        sess_res["passed"], 2,
        "session fixture must run once across files: {sess_res}"
    );

    let repo_fin = TempRepo::new("sessionfinish_state");
    repo_fin.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n",
    );
    repo_fin.write(
        "tests/conftest.py",
        "REPORTS = []\ndef pytest_runtest_logreport(report):\n    if report.when == 'call':\n        REPORTS.append(report.nodeid)\ndef pytest_sessionfinish(session, exitstatus):\n    assert len(REPORTS) == 1, f'expected 1 report, got {REPORTS}'\n",
    );
    repo_fin.write("tests/test_only.py", "def test_only():\n    assert True\n");
    let fin_res = parse_llm(&repo_fin.run(&[
        "run",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--replay-cache",
        "tests",
    ]));
    assert_eq!(
        fin_res["passed"], 1,
        "pytest_sessionfinish must observe plugin state: {fin_res}"
    );
    assert_eq!(fin_res["failed"], 0, "{fin_res}");

    let repo_dis = TempRepo::new("dis_findlinestarts");
    repo_dis.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n[tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
    );
    repo_dis.write("src/helper.py", "def emit():\n    return 1\n");
    repo_dis.write(
        "tests/test_dis.py",
        "import dis, helper\ndef test_dis():\n    assert 2 in [l for _, l in dis.findlinestarts(helper.emit.__code__)]\n",
    );
    assert_eq!(
        parse_llm(&repo_dis.run(&[
            "run",
            "--cold",
            "-n",
            "1",
            "--llm",
            "--replay-cache",
            "tests"
        ]))["passed"],
        1
    );
    repo_dis.write(
        "src/helper.py",
        "def emit():\n    # shifted\n    return 1\n",
    );
    let dis_fail = parse_llm(&repo_dis.run(&[
        "run",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--replay-cache",
        "tests",
    ]));
    assert_eq!(
        dis_fail["failed"], 1,
        "comment shift must invalidate dis.findlinestarts: {dis_fail}"
    );

    let repo_cap_h = TempRepo::new("caplog_records_helper");
    repo_cap_h.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n[tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
    );
    repo_cap_h.write(
        "src/helper.py",
        "import logging\ndef emit():\n    logging.getLogger('x').warning('hi')\ndef record_line(rec):\n    return rec.lineno\n",
    );
    repo_cap_h.write(
        "tests/test_cap.py",
        "import helper\ndef test_cap(caplog):\n    helper.emit()\n    assert helper.record_line(caplog.records[0]) == 3\n",
    );
    assert_eq!(
        parse_llm(&repo_cap_h.run(&[
            "run",
            "--cold",
            "-n",
            "1",
            "--llm",
            "--replay-cache",
            "tests"
        ]))["passed"],
        1
    );
    repo_cap_h.write(
        "src/helper.py",
        "import logging\n# shifted\ndef emit():\n    logging.getLogger('x').warning('hi')\ndef record_line(rec):\n    return rec.lineno\n",
    );
    let cap_fail = parse_llm(&repo_cap_h.run(&[
        "run",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--replay-cache",
        "tests",
    ]));
    assert_eq!(
        cap_fail["failed"], 1,
        "comment shift must invalidate caplog.records helper: {cap_fail}"
    );

    let repo_unc = TempRepo::new("unconfigure_state");
    repo_unc.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n",
    );
    repo_unc.write(
        "tests/conftest.py",
        "import pathlib\nREPORTS = []\ndef pytest_runtest_logreport(report):\n    if report.when == 'call':\n        REPORTS.append(report.nodeid)\ndef pytest_unconfigure(config):\n    pathlib.Path(__file__).with_name('count.txt').write_text(str(len(REPORTS)))\n",
    );
    repo_unc.write("tests/test_only.py", "def test_only():\n    assert True\n");
    let unc_res = parse_llm(&repo_unc.run(&[
        "run",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--replay-cache",
        "tests",
    ]));
    assert_eq!(unc_res["passed"], 1, "{unc_res}");
    let unc_count = fs::read_to_string(repo_unc.path.join("tests/count.txt")).unwrap();
    assert_eq!(
        unc_count.trim(),
        "1",
        "pytest_unconfigure must observe plugin state"
    );
}

#[test]
fn replay_bytecode_frameinfo_dyn_positions_repr_line_and_tmp_retention() {
    // co_code layout edit invalidation
    let repo_cc = TempRepo::new("co_code_layout");
    repo_cc.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n[tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
    );
    repo_cc.write("src/helper.py", "def f():\n    if True: return 1\n");
    repo_cc.write(
        "tests/test_cc.py",
        "import helper\ndef test_cc():\n    code = helper.f.__code__.co_code\n    assert len(code) > 0\n    assert helper.f() == 1\n",
    );
    let rec = parse_llm(&repo_cc.run(&[
        "run",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--replay-cache",
        "tests",
    ]));
    assert_eq!(rec["passed"], 1, "{rec}");
    repo_cc.write(
        "src/helper.py",
        "def f():\n    if True:\n        return 1\n",
    );
    let miss = parse_llm(&repo_cc.run(&[
        "run",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--replay-cache",
        "tests",
    ]));
    assert_eq!(
        (miss["replay_hits"].as_u64(), miss["replay_misses"].as_u64()),
        (Some(0), Some(1)),
        "co_code layout change must invalidate capsule: {miss}"
    );

    // inspect.getframeinfo line shift invalidation
    let repo_fi = TempRepo::new("getframeinfo_line");
    repo_fi.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n[tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
    );
    repo_fi.write(
        "src/helper.py",
        "import inspect, sys\ndef f():\n    return inspect.getframeinfo(sys._getframe(), context=0).lineno == 3\n",
    );
    repo_fi.write(
        "tests/test_fi.py",
        "import helper\ndef test_fi():\n    assert helper.f()\n",
    );
    assert_eq!(
        parse_llm(&repo_fi.run(&[
            "run",
            "--cold",
            "-n",
            "1",
            "--llm",
            "--replay-cache",
            "tests"
        ]))["passed"],
        1
    );
    repo_fi.write(
        "src/helper.py",
        "import inspect, sys\ndef f():\n    # shifted\n    return inspect.getframeinfo(sys._getframe(), context=0).lineno == 3\n",
    );
    let fi_fail = parse_llm(&repo_fi.run(&[
        "run",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--replay-cache",
        "tests",
    ]));
    assert_eq!(
        fi_fail["failed"], 1,
        "getframeinfo line shift must fail: {fi_fail}"
    );

    // dynamic getattr(f.__code__, name) column shift invalidation
    let repo_dp = TempRepo::new("dyn_co_positions");
    repo_dp.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n[tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
    );
    repo_dp.write("src/helper.py", "def f():\n    return 1\n");
    repo_dp.write(
        "tests/test_dp.py",
        "import helper\ndef test_dp():\n    name = 'co_positions'\n    assert list(getattr(helper.f.__code__, name)())[1][2] == 11\n",
    );
    assert_eq!(
        parse_llm(&repo_dp.run(&[
            "run",
            "--cold",
            "-n",
            "1",
            "--llm",
            "--replay-cache",
            "tests"
        ]))["passed"],
        1
    );
    repo_dp.write("src/helper.py", "def f():\n    return  1\n");
    let dp_fail = parse_llm(&repo_dp.run(&[
        "run",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--replay-cache",
        "tests",
    ]));
    assert_eq!(
        dp_fail["failed"], 1,
        "dynamic co_positions column shift must fail: {dp_fail}"
    );

    // repr(f.__code__) line shift invalidation
    let repo_rp = TempRepo::new("repr_code_line");
    repo_rp.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n[tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
    );
    repo_rp.write("src/helper.py", "def f():\n    return 1\n");
    repo_rp.write(
        "tests/test_rp.py",
        "import helper\ndef test_rp():\n    assert 'line 1' in repr(helper.f.__code__)\n",
    );
    assert_eq!(
        parse_llm(&repo_rp.run(&[
            "run",
            "--cold",
            "-n",
            "1",
            "--llm",
            "--replay-cache",
            "tests"
        ]))["passed"],
        1
    );
    repo_rp.write("src/helper.py", "\n\ndef f():\n    return 1\n");
    let rp_fail = parse_llm(&repo_rp.run(&[
        "run",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--replay-cache",
        "tests",
    ]));
    assert_eq!(
        rp_fail["failed"], 1,
        "repr(f.__code__) line shift must fail: {rp_fail}"
    );

    // tmp_path_retention_policy = "all" keeps temp dir under --replay-cache
    let repo_ret = TempRepo::new("tmp_retention_all");
    repo_ret.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n[tool.pytest.ini_options]\ntmp_path_retention_policy = \"all\"\n",
    );
    repo_ret.write(
        "tests/test_ret.py",
        "import pathlib\ndef test_ret(tmp_path):\n    marker = tmp_path / 'keep.txt'\n    marker.write_text('ok')\n    pathlib.Path('saved_path.txt').write_text(str(marker))\n",
    );
    let ret_res = parse_llm(&repo_ret.run(&[
        "run",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--replay-cache",
        "tests",
    ]));
    assert_eq!(ret_res["passed"], 1, "{ret_res}");
    let saved = fs::read_to_string(repo_ret.path.join("saved_path.txt")).unwrap();
    assert!(
        Path::new(saved.trim()).is_file(),
        "tmp_path_retention_policy=all must retain tmp_path file: {saved}"
    );

    // repr(sys._getframe()) line shift invalidation
    let repo_fr = TempRepo::new("repr_getframe_line");
    repo_fr.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n[tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
    );
    repo_fr.write(
        "src/helper.py",
        "import sys\ndef f():\n    return 'line 3' in repr(sys._getframe())\n",
    );
    repo_fr.write(
        "tests/test_fr.py",
        "import helper\ndef test_fr():\n    assert helper.f()\n",
    );
    assert_eq!(
        parse_llm(&repo_fr.run(&[
            "run",
            "--cold",
            "-n",
            "1",
            "--llm",
            "--replay-cache",
            "tests"
        ]))["passed"],
        1
    );
    repo_fr.write(
        "src/helper.py",
        "import sys\n# shifted\ndef f():\n    return 'line 3' in repr(sys._getframe())\n",
    );
    let fr_fail = parse_llm(&repo_fr.run(&[
        "run",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--replay-cache",
        "tests",
    ]));
    assert_eq!(
        fr_fail["failed"], 1,
        "repr(sys._getframe()) line shift must fail: {fr_fail}"
    );

    // pytest.warns + helper reading record.lineno invalidation
    let repo_wh = TempRepo::new("warns_helper_lineno");
    repo_wh.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n[tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
    );
    repo_wh.write(
        "src/helper.py",
        "import warnings\ndef emit():\n    warnings.warn('x', stacklevel=1)\ndef record_line(rec):\n    return rec.lineno\n",
    );
    repo_wh.write(
        "tests/test_wh.py",
        "import pytest, helper\ndef test_wh():\n    with pytest.warns(UserWarning) as caught:\n        helper.emit()\n    assert helper.record_line(caught[0]) == 3\n",
    );
    assert_eq!(
        parse_llm(&repo_wh.run(&[
            "run",
            "--cold",
            "-n",
            "1",
            "--llm",
            "--replay-cache",
            "tests"
        ]))["passed"],
        1
    );
    repo_wh.write(
        "src/helper.py",
        "import warnings\n# shifted\ndef emit():\n    warnings.warn('x', stacklevel=1)\ndef record_line(rec):\n    return rec.lineno\n",
    );
    let wh_fail = parse_llm(&repo_wh.run(&[
        "run",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--replay-cache",
        "tests",
    ]));
    assert_eq!(
        wh_fail["failed"], 1,
        "pytest.warns helper record.lineno shift must fail: {wh_fail}"
    );

    // custom logging.Handler reading record.lineno invalidation
    let repo_lh = TempRepo::new("logging_handler_lineno");
    repo_lh.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n[tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
    );
    repo_lh.write(
        "src/helper.py",
        "import logging\nclass H(logging.Handler):\n    def __init__(self):\n        super().__init__()\n        self.lines = []\n    def emit(self, rec):\n        self.lines.append(rec.lineno)\ndef run():\n    lg = logging.getLogger('ryjin_lh')\n    h = H()\n    lg.addHandler(h)\n    try:\n        lg.warning('hi')\n    finally:\n        lg.removeHandler(h)\n    return h.lines[0]\n",
    );
    repo_lh.write(
        "tests/test_lh.py",
        "import helper\ndef test_lh():\n    assert helper.run() == 13\n",
    );
    assert_eq!(
        parse_llm(&repo_lh.run(&[
            "run",
            "--cold",
            "-n",
            "1",
            "--llm",
            "--replay-cache",
            "tests"
        ]))["passed"],
        1
    );
    repo_lh.write(
        "src/helper.py",
        "import logging\n# shifted\nclass H(logging.Handler):\n    def __init__(self):\n        super().__init__()\n        self.lines = []\n    def emit(self, rec):\n        self.lines.append(rec.lineno)\ndef run():\n    lg = logging.getLogger('ryjin_lh')\n    h = H()\n    lg.addHandler(h)\n    try:\n        lg.warning('hi')\n    finally:\n        lg.removeHandler(h)\n    return h.lines[0]\n",
    );
    let lh_fail = parse_llm(&repo_lh.run(&[
        "run",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--replay-cache",
        "tests",
    ]));
    assert_eq!(
        lh_fail["failed"], 1,
        "logging.Handler record.lineno shift must fail: {lh_fail}"
    );

    // dis.get_instructions column shift invalidation
    let repo_gi = TempRepo::new("dis_get_instructions_col");
    repo_gi.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n[tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
    );
    repo_gi.write("src/helper.py", "def f():\n    return 1\n");
    repo_gi.write(
        "tests/test_gi.py",
        "import dis, helper\ndef test_gi():\n    assert any(i.positions and i.positions.col_offset == 11 for i in dis.get_instructions(helper.f))\n",
    );
    assert_eq!(
        parse_llm(&repo_gi.run(&[
            "run",
            "--cold",
            "-n",
            "1",
            "--llm",
            "--replay-cache",
            "tests"
        ]))["passed"],
        1
    );
    repo_gi.write("src/helper.py", "def f():\n    return  1\n");
    let gi_fail = parse_llm(&repo_gi.run(&[
        "run",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--replay-cache",
        "tests",
    ]));
    assert_eq!(
        gi_fail["failed"], 1,
        "dis.get_instructions column shift must fail: {gi_fail}"
    );

    // import-time CODE = f.__code__ line shift invalidation
    let repo_imp = TempRepo::new("import_time_code_line");
    repo_imp.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n[tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
    );
    repo_imp.write(
        "src/helper.py",
        "def f():\n    return 1\nCODE = f.__code__\n",
    );
    repo_imp.write(
        "tests/test_imp.py",
        "from helper import CODE\ndef test_imp():\n    assert 'line 1' in repr(CODE)\n",
    );
    assert_eq!(
        parse_llm(&repo_imp.run(&[
            "run",
            "--cold",
            "-n",
            "1",
            "--llm",
            "--replay-cache",
            "tests"
        ]))["passed"],
        1
    );
    repo_imp.write(
        "src/helper.py",
        "# shifted\ndef f():\n    return 1\nCODE = f.__code__\n",
    );
    let imp_fail = parse_llm(&repo_imp.run(&[
        "run",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--replay-cache",
        "tests",
    ]));
    assert_eq!(
        imp_fail["failed"], 1,
        "import-time f.__code__ line shift must fail: {imp_fail}"
    );

    // anonymous lambda f = lambda: 1; repr(f.__code__) line shift invalidation
    let repo_lam = TempRepo::new("lambda_code_line");
    repo_lam.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n[tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
    );
    repo_lam.write("src/helper.py", "f = lambda: 1\n");
    repo_lam.write(
        "tests/test_lam.py",
        "import helper\ndef test_lam():\n    assert 'line 1' in repr(helper.f.__code__)\n",
    );
    assert_eq!(
        parse_llm(&repo_lam.run(&[
            "run",
            "--cold",
            "-n",
            "1",
            "--llm",
            "--replay-cache",
            "tests"
        ]))["passed"],
        1
    );
    repo_lam.write("src/helper.py", "# shifted\nf = lambda: 1\n");
    let lam_fail = parse_llm(&repo_lam.run(&[
        "run",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--replay-cache",
        "tests",
    ]));
    assert_eq!(
        lam_fail["failed"], 1,
        "lambda __code__ line shift must fail: {lam_fail}"
    );

    // import-time anonymous lambda CODE = (lambda: 1).__code__ line shift invalidation
    let repo_ilam = TempRepo::new("import_time_lambda_code_line");
    repo_ilam.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n[tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
    );
    repo_ilam.write("src/helper.py", "CODE = (lambda: 1).__code__\n");
    repo_ilam.write(
        "tests/test_ilam.py",
        "from helper import CODE\ndef test_ilam():\n    assert 'line 1' in repr(CODE)\n",
    );
    assert_eq!(
        parse_llm(&repo_ilam.run(&[
            "run",
            "--cold",
            "-n",
            "1",
            "--llm",
            "--replay-cache",
            "tests"
        ]))["passed"],
        1
    );
    repo_ilam.write("src/helper.py", "# shifted\nCODE = (lambda: 1).__code__\n");
    let ilam_fail = parse_llm(&repo_ilam.run(&[
        "run",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--replay-cache",
        "tests",
    ]));
    assert_eq!(
        ilam_fail["failed"], 1,
        "import-time lambda __code__ line shift must fail: {ilam_fail}"
    );
}
