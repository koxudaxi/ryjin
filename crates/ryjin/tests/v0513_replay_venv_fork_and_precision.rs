use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn ryjin_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_ryjin"))
}

fn find_python() -> String {
    if let Ok(p) = std::env::var("RYJIN_TEST_PYTHON")
        && !p.is_empty()
    {
        return p;
    }
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let workspace = manifest.parent().and_then(Path::parent).unwrap();
    for rel in [".venv/bin/python", ".venv/Scripts/python.exe"] {
        let cand = workspace.join(rel);
        if cand.is_file() {
            return cand.to_string_lossy().to_string();
        }
    }
    if cfg!(windows) {
        "python".to_string()
    } else {
        "python3".to_string()
    }
}

struct TempRepo {
    path: PathBuf,
}

impl TempRepo {
    fn new(prefix: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("ryjin_v0513_{prefix}_{pid}_{id}"));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn write(&self, rel: &str, content: &str) {
        let p = self.path.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&p, content).unwrap();
    }

    fn run_with_python(&self, py: &str, args: &[&str]) -> Output {
        let mut cmd = Command::new(ryjin_bin());
        cmd.env("RYJIN_NO_DAEMON", "1")
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .args([
                args[0],
                "--root",
                self.path.to_str().unwrap(),
                "--python",
                py,
            ])
            .args(&args[1..]);
        cmd.output().expect("failed to execute ryjin")
    }

    fn run(&self, args: &[&str]) -> Output {
        let py = find_python();
        self.run_with_python(&py, args)
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn parse_llm(out: &Output) -> Value {
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let last = stdout
        .lines()
        .rev()
        .find(|l| l.trim_start().starts_with('{'))
        .unwrap_or_else(|| panic!("no JSON summary.\nstdout:\n{stdout}\nstderr:\n{stderr}"));
    serde_json::from_str(last)
        .unwrap_or_else(|e| panic!("invalid JSON: {e}\nline:\n{last}\nstderr:\n{stderr}"))
}

#[test]
fn replay_ignores_in_project_venv_code_attr_reads() {
    let repo = TempRepo::new("venv_sig");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n[tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
    );
    repo.write("src/helper.py", "def ok():\n    return 1\n");
    let site_dir = repo
        .path
        .join(".venv")
        .join("lib")
        .join("python3.14")
        .join("site-packages");
    fs::create_dir_all(&site_dir).unwrap();
    fs::write(repo.path.join(".venv").join("pyvenv.cfg"), "home = /usr\n").unwrap();
    fs::write(
        site_dir.join("fakepkg.py"),
        "def parse(version):\n    return version\n",
    )
    .unwrap();
    repo.write(
        "tests/test_sig.py",
        &format!(
            "import inspect, sys\nsys.path.insert(0, {})\nfrom fakepkg import parse\ndef test_sig():\n    assert list(inspect.signature(parse).parameters) == ['version']\n",
            serde_json::to_string(site_dir.to_str().unwrap()).unwrap()
        ),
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
    assert_eq!(rec["passed"], 1, "{rec}");
    let hit = parse_llm(&repo.run(&[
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
        "in-project .venv code reads must not cause missing fingerprint misses: {hit}"
    );
}

#[cfg(unix)]
#[test]
fn replay_fork_broadened_for_sessionfinish_autouse_and_reports_nofork() {
    let cases: &[(&str, &str, &str)] = &[
        (
            "sessionfinish",
            "def pytest_sessionfinish(session):\n    pass\n",
            "",
        ),
        (
            "autouse_session",
            "import pytest\n@pytest.fixture(scope='session', autouse=True)\ndef s():\n    return 1\n",
            "",
        ),
        (
            "unused_session_tmp_path",
            "import pytest\n@pytest.fixture(scope='session')\ndef s():\n    return 1\n",
            "tmp_path",
        ),
    ];
    for (name, conftest, fx) in cases {
        let repo = TempRepo::new(name);
        repo.write(
            "pyproject.toml",
            "[project]\nname = \"x\"\nversion = \"0\"\n[tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
        );
        repo.write(
            "src/a.py",
            "REG = []\ndef make():\n    return 1\ndef fill():\n    REG.append(make())\ndef get():\n    if not REG:\n        fill()\n    return REG[0]\n",
        );
        repo.write("tests/conftest.py", conftest);
        let pids = repo.path.join("pids.txt");
        for i in 0..3 {
            repo.write(
                &format!("tests/test_{i}.py"),
                &format!(
                    "import os, pathlib\nfrom a import get\ndef test_{i}({fx}):\n    with pathlib.Path({}).open('a') as f:\n        f.write(f'{{os.getpid()}}\\n')\n    assert get() == 1\n",
                    serde_json::to_string(pids.to_str().unwrap()).unwrap()
                ),
            );
        }
        let rec = parse_llm(&repo.run(&[
            "run",
            "--cold",
            "-n",
            "1",
            "--llm",
            "--replay-cache",
            "tests",
        ]));
        assert_eq!(rec["passed"], 3, "{name}: {rec}");
        let mut uniq: Vec<String> = fs::read_to_string(&pids)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        uniq.sort();
        uniq.dedup();
        assert_eq!(
            uniq.len(),
            3,
            "{name}: expected 3 forked pids, got {uniq:?}"
        );
        repo.write(
            "src/a.py",
            "REG = []\ndef make():\n    return 2\ndef fill():\n    REG.append(make())\ndef get():\n    if not REG:\n        fill()\n    return REG[0]\n",
        );
        let after = parse_llm(&repo.run(&[
            "run",
            "--cold",
            "-n",
            "1",
            "--llm",
            "--replay-cache",
            "tests",
        ]));
        assert_eq!(
            after["failed"], 3,
            "{name}: all 3 must fail after edit: {after}"
        );
    }

    // Package fixture falls back to in-worker and reports replay_nofork_reasons.
    let repo_pkg = TempRepo::new("pkg_nofork_reason");
    repo_pkg.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n",
    );
    repo_pkg.write(
        "tests/conftest.py",
        "import pytest\n@pytest.fixture(scope='package')\ndef pf():\n    return 1\n",
    );
    repo_pkg.write(
        "tests/test_pkg.py",
        "def test_pkg(pf):\n    assert pf == 1\n",
    );
    let out = repo_pkg.run(&[
        "run",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--replay-cache",
        "tests",
    ]);
    let res = parse_llm(&out);
    assert_eq!(res["passed"], 1, "{res}");
    let reasons = res["replay_nofork_reasons"]
        .as_array()
        .expect("expected replay_nofork_reasons");
    assert!(
        reasons
            .iter()
            .any(|r| r.as_str().is_some_and(|s| s.contains("package-scoped"))),
        "unexpected reasons: {res}"
    );
    let _ = fs::remove_dir_all(repo_pkg.path.join(".ryjin_cache"));
    let term_out = repo_pkg.run(&["run", "--cold", "-n", "1", "--replay-cache", "tests"]);
    let stderr = String::from_utf8_lossy(&term_out.stderr);
    assert!(
        stderr.contains("recorded without per-file fork"),
        "expected stderr diagnostic on non-llm run, got:\n{stderr}"
    );

    // autouse session fixture with yield finalizer + pytest_sessionfinish runs setup/teardown once.
    let repo_once = TempRepo::new("session_yield_once_sf");
    repo_once.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n",
    );
    let log_p = repo_once.path.join("events.txt");
    repo_once.write(
        "tests/conftest.py",
        &format!(
            "import pathlib, pytest\nLOG = pathlib.Path({})\n@pytest.fixture(scope='session', autouse=True)\ndef s():\n    with LOG.open('a') as f:\n        f.write('setup\\n')\n    yield\n    with LOG.open('a') as f:\n        f.write('teardown\\n')\ndef pytest_sessionfinish(session):\n    pass\n",
            serde_json::to_string(log_p.to_str().unwrap()).unwrap()
        ),
    );
    repo_once.write("tests/test_a.py", "def test_a():\n    assert True\n");
    repo_once.write("tests/test_b.py", "def test_b():\n    assert True\n");
    let once_res = parse_llm(&repo_once.run(&[
        "run",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--replay-cache",
        "tests",
    ]));
    assert_eq!(once_res["passed"], 2, "{once_res}");
    let events: Vec<String> = fs::read_to_string(&log_p)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        events,
        vec!["setup", "teardown"],
        "autouse session fixture with yield must run setup/teardown once across forks: {events:?}"
    );
}

#[test]
fn replay_precision_for_names_dis_ast_lineno_and_code_names_with_lru() {
    let bodies: &[(&str, &str, bool)] = &[
        ("plain", "return 1", false),
        (
            "local_positions",
            "positions = [1]; return positions[0]",
            false,
        ),
        (
            "frame_f_back",
            "frame = sys._getframe(); return 1 if frame.f_back else 0",
            false,
        ),
        (
            "frame_f_code_name",
            "return 1 if sys._getframe().f_code.co_name else 0",
            false,
        ),
        ("ast_lineno", "return ast.parse('1').body[0].lineno", false),
        ("dis_opmap", "return OPS['NOP'] * 0 + 1", false),
        (
            "co_names_plain",
            "return 1 if one.__code__.co_names else 0",
            false,
        ),
        (
            "co_names_lru",
            "return 1 if one.__code__.co_names else 0",
            true,
        ),
    ];
    for (name, body, cached) in bodies {
        let repo = TempRepo::new(name);
        repo.write(
            "pyproject.toml",
            "[project]\nname = \"x\"\nversion = \"0\"\n[tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
        );
        let extra = if body.contains("OPS") {
            "import dis\nOPS = dis.opmap\n"
        } else {
            ""
        };
        repo.write(
            "src/helper.py",
            &format!("import ast, sys\n{extra}def one():\n    {body}\n"),
        );
        let dec = if *cached {
            "@functools.lru_cache\n"
        } else {
            ""
        };
        repo.write(
            "src/other.py",
            &format!(
                "import functools\ndef first():\n    return 1\n{dec}def used():\n    return 1\n"
            ),
        );
        repo.write(
            "tests/test_slow.py",
            "import warnings, helper, other\ndef test_slow():\n    with warnings.catch_warnings():\n        assert helper.one() + other.used() == 2\n",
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
        assert_eq!(rec["passed"], 1, "{name}: {rec}");
        repo.write(
            "src/other.py",
            &format!("import functools\ndef first():\n    # a note\n    return 1\n{dec}def used():\n    return 1\n"),
        );
        let hit = parse_llm(&repo.run(&[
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
            "{name}: comment edit in other.py must replay: {hit}"
        );
    }
}

#[test]
fn replay_handles_gc_reused_code_ids_collection_shared_state_and_formatter_file() {
    // Dynamic modules collected and discarded (id(code) reuse).
    let repo_gc = TempRepo::new("gc_code_reuse");
    repo_gc.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n",
    );
    for i in 0..40 {
        repo_gc.write(
            &format!("tests/parts/b_{i}.py"),
            &format!("X = {i}\ndef f(a, b):\n    return a + b + {i}\n"),
        );
    }
    repo_gc.write(
        "tests/test_gc.py",
        "import gc, pathlib, runpy\nP = pathlib.Path(__file__).parent / 'parts'\ndef test_gc():\n    for i in range(40):\n        assert runpy.run_path(str(P / f'b_{i}.py'))['f'](1, 2) == 3 + i\n        gc.collect()\n",
    );
    assert_eq!(
        parse_llm(&repo_gc.run(&[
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
    repo_gc.write(
        "tests/parts/b_37.py",
        "X = 37\ndef f(a, b):\n    return a + b + 38\n",
    );
    let gc_fail = parse_llm(&repo_gc.run(&[
        "run",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--replay-cache",
        "tests",
    ]));
    assert_eq!(
        gc_fail["failed"], 1,
        "GC reused code id edit must fail: {gc_fail}"
    );

    // Collection-time parametrize populating shared REG list used by another file.
    let repo_col = TempRepo::new("col_shared_list");
    repo_col.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n[tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
    );
    repo_col.write("src/pkg/__init__.py", "");
    repo_col.write(
        "src/pkg/a1.py",
        "REG = []\ndef fill():\n    REG.append(make())\ndef get():\n    if not REG:\n        fill()\n    return REG[0]\ndef make():\n    return 1\n",
    );
    repo_col.write(
        "tests/test_a1_a.py",
        "import pytest\nfrom pkg import a1\n@pytest.mark.parametrize('x', [a1.get()])\ndef test_a(x):\n    assert x\n",
    );
    repo_col.write(
        "tests/test_a1_b.py",
        "from pkg import a1\ndef test_b():\n    assert a1.get() == 1\n",
    );
    assert_eq!(
        parse_llm(&repo_col.run(&[
            "run",
            "--cold",
            "-n",
            "1",
            "--llm",
            "--replay-cache",
            "tests"
        ]))["passed"],
        2
    );
    repo_col.write(
        "src/pkg/a1.py",
        "REG = []\ndef fill():\n    REG.append(make())\ndef get():\n    if not REG:\n        fill()\n    return REG[0]\ndef make():\n    return 2\n",
    );
    let col_fail = parse_llm(&repo_col.run(&[
        "run",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--replay-cache",
        "tests",
    ]));
    assert_eq!(
        col_fail["failed"], 1,
        "collection-time shared state edit must fail test_b: {col_fail}"
    );

    // logging.Formatter format loaded from external data file (%(lineno)d).
    let repo_d4 = TempRepo::new("fmt_lineno_file");
    repo_d4.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n[tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
    );
    repo_d4.write("src/pkg/__init__.py", "");
    repo_d4.write(
        "src/pkg/d4.py",
        "import logging\ndef f():\n    logging.getLogger('d4').warning('x')\n",
    );
    repo_d4.write("tests/data/d4.txt", "%(lineno)d");
    repo_d4.write(
        "tests/test_d4.py",
        "import io, logging, pathlib\nfrom pkg import d4\nD = pathlib.Path(__file__).parent / 'data'\ndef test_d4():\n    s = io.StringIO()\n    h = logging.StreamHandler(s)\n    h.setFormatter(logging.Formatter((D / 'd4.txt').read_text()))\n    logging.getLogger('d4').addHandler(h)\n    d4.f()\n    assert s.getvalue() == '3\\n'\n",
    );
    assert_eq!(
        parse_llm(&repo_d4.run(&[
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
    repo_d4.write(
        "src/pkg/d4.py",
        "import logging\n# shifted\ndef f():\n    logging.getLogger('d4').warning('x')\n",
    );
    let d4_fail = parse_llm(&repo_d4.run(&[
        "run",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--replay-cache",
        "tests",
    ]));
    assert_eq!(
        d4_fail["failed"], 1,
        "external formatter %(lineno)d shift must fail: {d4_fail}"
    );
}

#[cfg(unix)]
#[test]
fn replay_caps_splits_with_durations_and_recovers_after_os_exit() {
    let repo = TempRepo::new("cap_splits");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n",
    );
    let pids = repo.path.join("pids.txt");
    repo.write(
        "tests/test_many.py",
        &format!(
            "import os, pathlib, time, pytest\n@pytest.mark.parametrize('x', range(60))\ndef test_x(x):\n    with pathlib.Path({}).open('a') as f:\n        f.write(f'{{os.getpid()}}\\n')\n    time.sleep(0.002)\n",
            serde_json::to_string(pids.to_str().unwrap()).unwrap()
        ),
    );
    let r1 = parse_llm(&repo.run(&[
        "run",
        "--cold",
        "-n",
        "3",
        "--llm",
        "--replay-cache",
        "tests",
    ]));
    assert_eq!(r1["passed"], 60, "{r1}");
    let _ = fs::remove_file(&pids);
    let _ = fs::remove_file(repo.path.join(".ryjin_cache").join("replay_v1.json"));
    let r2 = parse_llm(&repo.run(&[
        "run",
        "--cold",
        "-n",
        "3",
        "--llm",
        "--replay-cache",
        "tests",
    ]));
    assert_eq!(r2["passed"], 60, "{r2}");
    let mut uniq: Vec<String> = fs::read_to_string(&pids)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    uniq.sort();
    uniq.dedup();
    assert!(
        uniq.len() <= 3,
        "expected <= 3 processes with durations known, got {}",
        uniq.len()
    );

    let _ = fs::remove_file(&pids);
    let _ = fs::remove_file(repo.path.join(".ryjin_cache").join("replay_v1.json"));
    let r3 = parse_llm(&repo.run(&[
        "run",
        "--cold",
        "-n",
        "3",
        "--dist=loadfile",
        "--llm",
        "--replay-cache",
        "tests",
    ]));
    assert_eq!(r3["passed"], 60, "{r3}");
    let mut uniq_lf: Vec<String> = fs::read_to_string(&pids)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    uniq_lf.sort();
    uniq_lf.dedup();
    assert_eq!(
        uniq_lf.len(),
        1,
        "expected 1 process with --dist=loadfile, got {}",
        uniq_lf.len()
    );

    // os._exit(3) test followed by test_after reports both in JUnit XML.
    let repo_exit = TempRepo::new("os_exit_report");
    repo_exit.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n",
    );
    repo_exit.write(
        "tests/test_crash.py",
        "import os\ndef test_dies():\n    os._exit(3)\ndef test_after():\n    pass\n",
    );
    let jxml = repo_exit.path.join("j.xml");
    let out = repo_exit.run(&[
        "run",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--replay-cache",
        &format!("--junitxml={}", jxml.to_str().unwrap()),
        "tests",
    ]);
    let res = parse_llm(&out);
    assert_eq!(res["failed"], 1, "{res}");
    assert_eq!(res["passed"], 1, "{res}");
    let xml = fs::read_to_string(&jxml).unwrap();
    assert!(
        xml.contains("name=\"test_dies\""),
        "missing test_dies in JUnit:\n{xml}"
    );
    assert!(
        xml.contains("name=\"test_after\""),
        "missing test_after in JUnit:\n{xml}"
    );
}

#[cfg(unix)]
#[test]
fn replay_keeps_mutable_session_fixture_and_orders_sessionfinish_after_teardown() {
    // Mutable yielding session fixture keeps test-side mutations across teardown.
    let repo_mut = TempRepo::new("mutable_session_fx");
    repo_mut.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n",
    );
    repo_mut.write(
        "tests/conftest.py",
        "import pytest\n@pytest.fixture(scope='session')\ndef data():\n    items = []\n    yield items\n    assert items == [1]\n",
    );
    repo_mut.write(
        "tests/test_mut.py",
        "def test_mut(data):\n    data.append(1)\n",
    );
    let mut_res = parse_llm(&repo_mut.run(&[
        "run",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--replay-cache",
        "tests",
    ]));
    assert_eq!(mut_res["passed"], 1, "{mut_res}");
    assert_eq!(mut_res["failed"], 0, "{mut_res}");
    let reasons = mut_res["replay_nofork_reasons"]
        .as_array()
        .expect("expected replay_nofork_reasons for mutable session fixture");
    assert!(
        reasons.iter().any(|r| r
            .as_str()
            .is_some_and(|s| s.contains("mutable session fixture"))),
        "unexpected reasons: {mut_res}"
    );

    // Session fixture yielding None with post-yield teardown checking module-level state runs in-worker
    // and finalizes before pytest_sessionfinish.
    let repo_td_ord = TempRepo::new("sf_after_teardown_module_state");
    repo_td_ord.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n",
    );
    repo_td_ord.write(
        "tests/conftest.py",
        "import pytest\nEVENTS = []\n@pytest.fixture(scope='session')\ndef s():\n    yield\n    assert 'from_test' in EVENTS\n    EVENTS.append('finalized')\ndef pytest_sessionfinish(session, exitstatus):\n    assert EVENTS == ['from_test', 'finalized'], EVENTS\n",
    );
    repo_td_ord.write(
        "tests/test_0.py",
        "import conftest\ndef test_0(s):\n    conftest.EVENTS.append('from_test')\n",
    );
    let td_ord_res = parse_llm(&repo_td_ord.run(&[
        "run",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--replay-cache",
        "tests",
    ]));
    assert_eq!(td_ord_res["passed"], 1, "{td_ord_res}");
    assert_eq!(td_ord_res["failed"], 0, "{td_ord_res}");

    // Setup-only yield session fixture with pytest_sessionfinish still forks per file.
    let repo_ord = TempRepo::new("sf_setup_only_yield_fork");
    repo_ord.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n",
    );
    let pids = repo_ord.path.join("pids.txt");
    repo_ord.write(
        "tests/conftest.py",
        "import pytest\nEVENTS = []\n@pytest.fixture(scope='session')\ndef s():\n    EVENTS.append('setup')\n    yield\ndef pytest_sessionfinish(session, exitstatus):\n    assert EVENTS == ['setup'], EVENTS\n",
    );
    for i in 0..2 {
        repo_ord.write(
            &format!("tests/test_{i}.py"),
            &format!(
                "import os, pathlib\ndef test_{i}(s):\n    with pathlib.Path({}).open('a') as f:\n        f.write(f'{{os.getpid()}}\\n')\n",
                serde_json::to_string(pids.to_str().unwrap()).unwrap()
            ),
        );
    }
    let ord_res = parse_llm(&repo_ord.run(&[
        "run",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--replay-cache",
        "tests",
    ]));
    assert_eq!(ord_res["passed"], 2, "{ord_res}");
    assert_eq!(ord_res["failed"], 0, "{ord_res}");
    let mut uniq: Vec<String> = fs::read_to_string(&pids)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    uniq.sort();
    uniq.dedup();
    assert_eq!(
        uniq.len(),
        2,
        "setup-only yield session fixture with sessionfinish must still fork per file: {uniq:?}"
    );

    // Flaky-failing session fixture preserves its cached setup error instead of retrying on fallback.
    let repo_flaky_sf = TempRepo::new("flaky_session_setup_err");
    repo_flaky_sf.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n",
    );
    repo_flaky_sf.write(
        "tests/conftest.py",
        "import pytest\nCALLS = 0\n@pytest.fixture(scope='session')\ndef flaky_sf():\n    global CALLS\n    CALLS += 1\n    if CALLS == 1:\n        raise RuntimeError('setup boom')\n    return 1\n",
    );
    repo_flaky_sf.write(
        "tests/test_flaky_sf.py",
        "def test_flaky_sf(flaky_sf):\n    assert flaky_sf == 1\n",
    );
    let flaky_res = parse_llm(&repo_flaky_sf.run(&[
        "run",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--replay-cache",
        "tests",
    ]));
    assert_eq!(flaky_res["failed"], 1, "{flaky_res}");
    assert_eq!(flaky_res["passed"], 0, "{flaky_res}");

    // Coupled pytest_runtest_logreport + pytest_sessionfinish runs in-worker and sees all reports.
    let repo_coupled = TempRepo::new("coupled_sf_logreport");
    repo_coupled.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n",
    );
    repo_coupled.write(
        "tests/conftest.py",
        "REPORTS = []\ndef pytest_runtest_logreport(report):\n    if report.when == 'call':\n        REPORTS.append(report.nodeid)\ndef pytest_sessionfinish(session, exitstatus):\n    assert len(REPORTS) == 2, REPORTS\n",
    );
    repo_coupled.write("tests/test_a.py", "def test_a():\n    assert True\n");
    repo_coupled.write("tests/test_b.py", "def test_b():\n    assert True\n");
    let coupled_res = parse_llm(&repo_coupled.run(&[
        "run",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--replay-cache",
        "tests",
    ]));
    assert_eq!(coupled_res["passed"], 2, "{coupled_res}");
    assert_eq!(coupled_res["failed"], 0, "{coupled_res}");
}

#[test]
fn replay_invalidates_ext_code_lineno_stored_frames_dis_star_gen_frame_and_f_lineno_cache() {
    // External site-packages helper reading fn.__code__.co_firstlineno invalidates on line shift.
    let repo_ext = TempRepo::new("ext_code_lineno");
    repo_ext.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n[tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
    );
    let site_dir = repo_ext
        .path
        .join(".venv")
        .join("lib")
        .join("python3.14")
        .join("site-packages");
    fs::create_dir_all(&site_dir).unwrap();
    fs::write(
        repo_ext.path.join(".venv").join("pyvenv.cfg"),
        "home = /usr\n",
    )
    .unwrap();
    fs::write(
        site_dir.join("exthelper.py"),
        "def first_line(fn):\n    return fn.__code__.co_firstlineno\n",
    )
    .unwrap();
    repo_ext.write("src/target.py", "def f():\n    return 1\n");
    repo_ext.write(
        "tests/test_ext.py",
        &format!(
            "import sys\nsys.path.insert(0, {})\nimport exthelper, target\ndef test_ext():\n    assert exthelper.first_line(target.f) == 1\n",
            serde_json::to_string(site_dir.to_str().unwrap()).unwrap()
        ),
    );
    assert_eq!(
        parse_llm(&repo_ext.run(&[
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
    repo_ext.write("src/target.py", "# shifted\ndef f():\n    return 1\n");
    let ext_after = parse_llm(&repo_ext.run(&[
        "run",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--replay-cache",
        "tests",
    ]));
    assert_eq!(
        ext_after["failed"], 1,
        "external co_firstlineno reader must invalidate on line shift: {ext_after}"
    );

    // Stored frame passed to repr() and str() invalidates on comment line shift.
    for expr in ["repr(frame)", "str(frame)"] {
        let label = if expr.starts_with("repr") {
            "stored_repr"
        } else {
            "stored_str"
        };
        let repo_fr = TempRepo::new(label);
        repo_fr.write(
            "pyproject.toml",
            "[project]\nname = \"x\"\nversion = \"0\"\n",
        );
        repo_fr.write(
            "tests/test_fr.py",
            &format!(
                "import sys\ndef test_fr():\n    frame = sys._getframe()\n    assert 'line 4' in {expr}\n"
            ),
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
            "tests/test_fr.py",
            &format!(
                "import sys\ndef test_fr():\n    frame = sys._getframe()\n    # shift line\n    assert 'line 4' in {expr}\n"
            ),
        );
        let fr_after = parse_llm(&repo_fr.run(&[
            "run",
            "--cold",
            "-n",
            "1",
            "--llm",
            "--replay-cache",
            "tests",
        ]));
        assert_eq!(
            fr_after["failed"], 1,
            "{expr} on stored frame must invalidate on line shift: {fr_after}"
        );
    }

    // `from dis import *` preserves position tracking for column-only edits.
    let repo_dis = TempRepo::new("dis_star");
    repo_dis.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n[tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
    );
    repo_dis.write("src/target.py", "def f():\n    return 1\n");
    repo_dis.write(
        "tests/test_dis.py",
        "from dis import *\nimport target\ndef test_dis():\n    ins = [i for i in get_instructions(target.f) if i.opname == 'RETURN_VALUE']\n    assert ins[0].positions.col_offset == 11\n",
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
    repo_dis.write("src/target.py", "def f():\n    return   1\n");
    let dis_after = parse_llm(&repo_dis.run(&[
        "run",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--replay-cache",
        "tests",
    ]));
    assert_eq!(
        dis_after["failed"], 1,
        "from dis import * must invalidate on column-only edit: {dis_after}"
    );

    // Suspended generator gi_frame.f_lineno invalidates when lines shift inside gen().
    let repo_gen = TempRepo::new("gen_frame_lineno");
    repo_gen.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n[tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
    );
    repo_gen.write("src/genmod.py", "def gen():\n    yield 1\n");
    repo_gen.write(
        "tests/test_gen.py",
        "import genmod\ndef test_gen():\n    g = genmod.gen()\n    next(g)\n    assert g.gi_frame.f_lineno == 2\n",
    );
    assert_eq!(
        parse_llm(&repo_gen.run(&[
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
    repo_gen.write("src/genmod.py", "def gen():\n    # shifted\n    yield 1\n");
    let gen_after = parse_llm(&repo_gen.run(&[
        "run",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--replay-cache",
        "tests",
    ]));
    assert_eq!(
        gen_after["failed"], 1,
        "gi_frame.f_lineno must invalidate when generator line shifts: {gen_after}"
    );

    // Function mentioning f_lineno with global cache still propagates value.txt read to second file.
    let repo_cache = TempRepo::new("f_lineno_state_bucket");
    repo_cache.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n[tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
    );
    repo_cache.write("tests/data/value.txt", "ok");
    repo_cache.write(
        "src/reader.py",
        "import pathlib, sys\nCACHE = {}\ndef read_val(p):\n    _ = sys._getframe().f_lineno\n    if 'v' not in CACHE:\n        CACHE['v'] = pathlib.Path(p).read_text().strip()\n    return CACHE['v']\n",
    );
    repo_cache.write(
        "tests/conftest.py",
        "import pytest\n@pytest.fixture(scope='package')\ndef pf():\n    return 1\n",
    );
    repo_cache.write(
        "tests/test_a.py",
        "import pathlib, reader\nP = pathlib.Path(__file__).parent / 'data' / 'value.txt'\ndef test_a(pf):\n    assert reader.read_val(P) == 'ok'\n",
    );
    repo_cache.write(
        "tests/test_b.py",
        "import pathlib, reader\nP = pathlib.Path(__file__).parent / 'data' / 'value.txt'\ndef test_b(pf):\n    assert reader.read_val(P) == 'ok'\n",
    );
    assert_eq!(
        parse_llm(&repo_cache.run(&[
            "run",
            "--cold",
            "-n",
            "1",
            "--llm",
            "--replay-cache",
            "tests"
        ]))["passed"],
        2
    );
    repo_cache.write("tests/data/value.txt", "changed");
    let cache_after = parse_llm(&repo_cache.run(&[
        "run",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--replay-cache",
        "tests",
    ]));
    assert_eq!(
        cache_after["failed"], 2,
        "f_lineno function with global cache must propagate data dep to both files: {cache_after}"
    );

    // Dictionary-based LogRecord lineno access via vars(caplog.records[0])['lineno'] invalidates on shift.
    let repo_vars_log = TempRepo::new("vars_caplog_lineno");
    repo_vars_log.write(
        "pyproject.toml",
        "[project]\nname = \"x\"\nversion = \"0\"\n[tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
    );
    repo_vars_log.write(
        "src/logmod.py",
        "import logging\ndef emit():\n    logging.getLogger('v').warning('hi')\n",
    );
    repo_vars_log.write(
        "tests/test_vars_log.py",
        "import logmod\ndef test_vars_log(caplog):\n    logmod.emit()\n    assert vars(caplog.records[0])['lineno'] == 3\n",
    );
    assert_eq!(
        parse_llm(&repo_vars_log.run(&[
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
    repo_vars_log.write(
        "src/logmod.py",
        "import logging\n# shifted\ndef emit():\n    logging.getLogger('v').warning('hi')\n",
    );
    let vars_log_after = parse_llm(&repo_vars_log.run(&[
        "run",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--replay-cache",
        "tests",
    ]));
    assert_eq!(
        vars_log_after["failed"], 1,
        "vars(caplog.records[0])['lineno'] must invalidate on line shift: {vars_log_after}"
    );
}
