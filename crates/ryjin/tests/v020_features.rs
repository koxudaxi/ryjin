//! End-to-end integration tests for `ryjin v0.2.0` features:
//! supervisor-aggregated JUnit XML / CTRF reports, built-in flaky test reruns,
//! `pytest-env` / `pytest-dotenv` parent pre-application, `syrupy` flag coexistence,
//! live streaming progress output, scoped coverage, and fast single-phase C-extension fallback.

use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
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
            std::env::temp_dir().join(format!("ryjin_v020_{prefix}_{}_{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        let python = std::env::var("RYJIN_TEST_PYTHON")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                let dcg_py = Path::new("/Users/koudai/dcg-remote/bench/.venv/bin/python");
                if dcg_py.exists() {
                    dcg_py.to_string_lossy().to_string()
                } else if cfg!(windows) {
                    "python".to_string()
                } else {
                    "python3".to_string()
                }
            });
        Self {
            path,
            python,
            stop_daemon: false,
        }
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

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(Self::bin());
        c.arg("--root")
            .arg(&self.path)
            .args(args)
            .stdin(Stdio::null());
        c
    }

    fn run(&self, args: &[&str]) -> std::process::Output {
        self.cmd(args).output().expect("failed to run ryjin")
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        if self.stop_daemon {
            let _ = Command::new(Self::bin())
                .arg("--root")
                .arg(&self.path)
                .args(["daemon", "stop", "--python", &self.python])
                .output();
        }
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn parse_jsonl(stdout: &[u8]) -> Vec<Value> {
    String::from_utf8_lossy(stdout)
        .lines()
        .filter_map(|ln| serde_json::from_str::<Value>(ln).ok())
        .collect()
}

fn is_python_314_or_newer(python: &str) -> bool {
    Command::new(python)
        .args([
            "-c",
            "import sys; raise SystemExit(0 if sys.version_info >= (3, 14) else 1)",
        ])
        .status()
        .is_ok_and(|s| s.success())
}

#[test]
fn junitxml_and_ctrf_parallel_aggregation_and_early_cutoff() {
    let repo = TempRepo::new("reports");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"rep\"\nversion = \"0.0.0\"\n\n[tool.pytest.ini_options]\njunit_suite_name = \"custom-suite\"\n",
    );
    repo.write("pkg/__init__.py", "");
    repo.write("pkg/mod.py", "def inc(x: int) -> int:\n    return x + 1\n");
    repo.write(
        "tests/test_alpha.py",
        "import sys, pytest\nfrom pkg.mod import inc\n\ndef test_pass_with_io():\n    print('alpha-out')\n    print('alpha-err', file=sys.stderr)\n    assert inc(1) == 2\n\n@pytest.mark.skip(reason='skip-reason')\ndef test_skipped():\n    pass\n\n@pytest.mark.xfail(reason='known-xfail')\ndef test_xfailed():\n    assert False\n",
    );
    repo.write(
        "tests/test_mod_skip.py",
        "import pytest\npytest.skip('mod-skip', allow_module_level=True)\n",
    );
    repo.write(
        "tests/test_beta.py",
        "def test_fail_ctrl():\n    print('beta-out\\x07')\n    assert 1 == 2, 'boom\\x08'\n",
    );

    let junit = repo.path.join("out/junit.xml");
    let ctrf = repo.path.join("out/ctrf.json");
    let junit_s = junit.to_string_lossy().to_string();
    let ctrf_s = ctrf.to_string_lossy().to_string();

    let out = repo.run(&[
        "--cold",
        "-n",
        "2",
        "--junitxml",
        &junit_s,
        "--ctrf",
        &ctrf_s,
        "--python",
        &repo.python,
    ]);
    assert_eq!(out.status.code(), Some(1));

    let xml = fs::read_to_string(&junit).expect("junit.xml must be written");
    assert!(xml.contains(r#"name="custom-suite""#), "xml={xml}");
    assert!(xml.contains(r#"tests="5""#), "xml={xml}");
    assert!(xml.contains(r#"failures="1""#), "xml={xml}");
    assert!(xml.contains(r#"skipped="3""#), "xml={xml}");
    assert!(
        xml.contains(r#"<skipped type="pytest.xfail" message="known-xfail"></skipped>"#),
        "xml={xml}"
    );
    assert!(
        xml.contains(r#"<testcase classname="" name="tests.test_mod_skip""#),
        "xml={xml}"
    );
    assert!(
        xml.contains(r#"<skipped type="pytest.skip" message="collection skipped">"#),
        "xml={xml}"
    );
    assert!(xml.contains("mod-skip"), "xml={xml}");
    assert!(xml.contains("<failure "), "xml={xml}");
    assert!(xml.contains("beta-out"), "xml={xml}");
    assert!(
        !xml.contains('\x07') && !xml.contains('\x08'),
        "XML 1.0 control chars must be stripped"
    );

    let ctrf_val: Value = serde_json::from_slice(&fs::read(&ctrf).unwrap()).unwrap();
    assert_eq!(ctrf_val["results"]["tool"]["name"], "ryjin");
    assert_eq!(
        ctrf_val["results"]["tool"]["version"],
        env!("CARGO_PKG_VERSION")
    );
    assert_eq!(ctrf_val["results"]["summary"]["tests"], 5);
    assert_eq!(ctrf_val["results"]["summary"]["passed"], 1);
    assert_eq!(ctrf_val["results"]["summary"]["failed"], 1);
    assert_eq!(ctrf_val["results"]["summary"]["skipped"], 3);
    assert_eq!(ctrf_val["results"]["tests"].as_array().unwrap().len(), 5);

    // Fix failure and run once to seed green semantic hashes for early cutoff check.
    repo.write(
        "tests/test_beta.py",
        "def test_pass_beta():\n    assert 2 == 2\n",
    );
    let green = repo.run(&[
        "--cold",
        "-n",
        "2",
        "--affected",
        "pkg/mod.py",
        "--python",
        &repo.python,
    ]);
    // With explicit paths absent on green run we need a full run to record hashes first.
    assert!(green.status.success());

    let seed = repo.run(&["--cold", "-n", "2", "--python", &repo.python]);
    assert!(seed.status.success());
    let seed_aff = repo.run(&[
        "--cold",
        "-n",
        "2",
        "--affected",
        "pkg/mod.py",
        "--python",
        &repo.python,
    ]);
    assert!(seed_aff.status.success());

    // Comment-only edit hits early cutoff and still writes valid 0-test CI reports.
    repo.write(
        "pkg/mod.py",
        "# comment-only edit\ndef inc(x: int) -> int:\n    return x + 1\n",
    );
    let cut_junit = repo.path.join("out/cut_junit.xml");
    let cut_ctrf = repo.path.join("out/cut_ctrf.json");
    let cut = repo.run(&[
        "--cold",
        "-n",
        "2",
        "--affected",
        "pkg/mod.py",
        "--junitxml",
        cut_junit.to_str().unwrap(),
        "--ctrf",
        cut_ctrf.to_str().unwrap(),
        "--llm",
        "--python",
        &repo.python,
    ]);
    assert!(cut.status.success());
    let cut_xml = fs::read_to_string(&cut_junit).unwrap();
    assert!(cut_xml.contains(r#"tests="0""#), "cut_xml={cut_xml}");
    let cut_ctrf_val: Value = serde_json::from_slice(&fs::read(&cut_ctrf).unwrap()).unwrap();
    assert_eq!(cut_ctrf_val["results"]["summary"]["tests"], 0);
}

#[test]
fn flaky_reruns_fixture_reset_only_rerun_and_llm_compact_counts() {
    for backend in ["auto", "spawn"] {
        let repo = TempRepo::new(&format!("flaky_{backend}"));
        repo.write(
            "tests/test_flaky.py",
            concat!(
                "from pathlib import Path\n",
                "import pytest\n\n",
                "STATE = Path(__file__).parent\n\n",
                "class TransientError(RuntimeError):\n",
                "    pass\n\n",
                "class FatalError(RuntimeError):\n",
                "    pass\n\n",
                "@pytest.fixture(scope='session')\n",
                "def sess_counter():\n",
                "    p = STATE / 'sess.txt'\n",
                "    n = int(p.read_text()) if p.exists() else 0\n",
                "    p.write_text(str(n + 1))\n",
                "    return n + 1\n\n",
                "@pytest.fixture\n",
                "def func_counter():\n",
                "    p = STATE / 'func.txt'\n",
                "    n = int(p.read_text()) if p.exists() else 0\n",
                "    p.write_text(str(n + 1))\n",
                "    yield n + 1\n",
                "    td = STATE / 'func_td.txt'\n",
                "    t = int(td.read_text()) if td.exists() else 0\n",
                "    td.write_text(str(t + 1))\n\n",
                "def test_recovers_on_retry(sess_counter, func_counter):\n",
                "    assert sess_counter == 1\n",
                "    if func_counter == 1:\n",
                "        raise TransientError('blip')\n",
                "    assert func_counter == 2\n\n",
                "def test_non_matching_error_not_retried():\n",
                "    p = STATE / 'fatal.txt'\n",
                "    n = int(p.read_text()) if p.exists() else 0\n",
                "    p.write_text(str(n + 1))\n",
                "    raise FatalError('hard')\n\n",
                "@pytest.mark.flaky(reruns=1)\n",
                "def test_marker_flaky():\n",
                "    p = STATE / 'mk.txt'\n",
                "    n = int(p.read_text()) if p.exists() else 0\n",
                "    p.write_text(str(n + 1))\n",
                "    assert n >= 1\n",
            ),
        );

        let junit = repo.path.join("junit.xml");
        let ctrf = repo.path.join("ctrf.json");
        let out = repo.run(&[
            "--cold",
            "-n",
            "1",
            "--backend",
            backend,
            "--reruns",
            "2",
            "--reruns-delay",
            "0.01",
            "--only-rerun",
            "TransientError",
            "--only-rerun",
            "AssertionError",
            "--junitxml",
            junit.to_str().unwrap(),
            "--ctrf",
            ctrf.to_str().unwrap(),
            "--llm",
            "--python",
            &repo.python,
        ]);
        assert_eq!(
            out.status.code(),
            Some(1),
            "backend={backend} stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let evs = parse_jsonl(&out.stdout);
        let sum = evs
            .iter()
            .find(|e| e["t"] == "summary")
            .unwrap_or_else(|| panic!("missing summary for backend={backend}: {evs:?}"));
        assert_eq!(sum["passed"], 2, "backend={backend} sum={sum} evs={evs:?}");
        assert_eq!(sum["failed"], 1, "backend={backend} sum={sum} evs={evs:?}");
        assert_eq!(sum["reruns"], 2, "backend={backend} sum={sum} evs={evs:?}");
        assert_eq!(sum["flaky"], 2, "backend={backend} sum={sum} evs={evs:?}");

        // Function fixture ran & tore down twice; non-matching FatalError ran only once.
        assert_eq!(
            fs::read_to_string(repo.path.join("tests/sess.txt")).unwrap(),
            "1"
        );
        assert_eq!(
            fs::read_to_string(repo.path.join("tests/func.txt")).unwrap(),
            "2"
        );
        assert_eq!(
            fs::read_to_string(repo.path.join("tests/func_td.txt")).unwrap(),
            "2"
        );
        assert_eq!(
            fs::read_to_string(repo.path.join("tests/fatal.txt")).unwrap(),
            "1"
        );

        let xml = fs::read_to_string(&junit).unwrap();
        assert!(xml.contains("[rerun #1]"), "backend={backend} xml={xml}");
        let ctrf_val: Value = serde_json::from_slice(&fs::read(&ctrf).unwrap()).unwrap();
        assert_eq!(ctrf_val["results"]["summary"]["flaky"], 2);
        assert_eq!(ctrf_val["results"]["summary"]["passed"], 2);
        assert_eq!(ctrf_val["results"]["summary"]["failed"], 1);
    }
}

#[test]
fn pytest_env_dotenv_warm_daemon_diff_and_syrupy_flags() {
    let mut repo = TempRepo::new("env_syrupy");
    repo.stop_daemon = true;
    repo.write(
        "pyproject.toml",
        concat!(
            "[project]\nname = \"envproj\"\nversion = \"0.0.0\"\n\n",
            "[tool.pytest.ini_options]\n",
            "env = [\n",
            "  \"RYJIN_BASE=hello\",\n",
            "  \"D:RYJIN_DEF=default_val\",\n",
            "  \"RYJIN_EXPANDED={RYJIN_BASE}-world\",\n",
            "]\n",
            "env_files = [\".env\"]\n",
        ),
    );
    repo.write(".env", "RYJIN_DOTENV_A=first\nRYJIN_DOTENV_TEMP=present\n");
    repo.write(
        "tests/test_env.py",
        concat!(
            "import os\n",
            "def test_env_values():\n",
            "    assert os.environ['RYJIN_BASE'] == 'hello'\n",
            "    assert os.environ['RYJIN_DEF'] == 'default_val'\n",
            "    assert os.environ['RYJIN_EXPANDED'] == 'hello-world'\n",
            "    assert os.environ['RYJIN_DOTENV_A'] == 'first'\n",
            "    assert os.environ['RYJIN_DOTENV_TEMP'] == 'present'\n",
        ),
    );

    let r1 = repo.run(&[
        "-n",
        "2",
        "--snapshot-warn-unused",
        "--snapshot-details",
        "--llm",
        "--python",
        &repo.python,
    ]);
    assert!(
        r1.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&r1.stdout),
        String::from_utf8_lossy(&r1.stderr)
    );

    // Edit `.env`: change one key and remove another; warm daemon must apply diff and restore baseline.
    repo.write(".env", "RYJIN_DOTENV_A=second\n");
    repo.write(
        "tests/test_env.py",
        concat!(
            "import os\n",
            "def test_env_values():\n",
            "    assert os.environ['RYJIN_DOTENV_A'] == 'second'\n",
            "    assert 'RYJIN_DOTENV_TEMP' not in os.environ\n",
        ),
    );
    let r2 = repo.run(&["-n", "2", "--llm", "--python", &repo.python]);
    assert!(
        r2.status.success(),
        "warm daemon did not reload .env diff: stdout={} stderr={}",
        String::from_utf8_lossy(&r2.stdout),
        String::from_utf8_lossy(&r2.stderr)
    );

    // Changing `.env` under `--affected` must conservatively execute the full test suite.
    let r3 = repo.run(&[
        "--affected",
        ".env",
        "-n",
        "2",
        "--llm",
        "--python",
        &repo.python,
    ]);
    assert!(r3.status.success());
    let evs = parse_jsonl(&r3.stdout);
    let sum = evs.iter().find(|e| e["t"] == "summary").unwrap();
    assert_eq!(sum["passed"], 1);
    assert_ne!(sum["early_cutoff"], true);
}

#[test]
fn live_streaming_progress_modes_and_quiet_flag() {
    let mut repo = TempRepo::new("progress");
    repo.stop_daemon = true;
    let mut body = String::from("import pytest\n\n");
    for i in 0..64 {
        body.push_str(&format!("def test_ok_{i}():\n    assert {i} == {i}\n\n"));
    }
    body.push_str("@pytest.mark.skip(reason='s')\ndef test_skip_last():\n    pass\n");
    repo.write("tests/test_many.py", &body);

    for extra in [&["--cold"][..], &[][..]] {
        let mut args = vec!["--progress=always", "-n", "2", "--python", &repo.python];
        args.extend_from_slice(extra);
        let out = repo.run(&args);
        assert!(
            out.status.success(),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("collected 65 items"), "text={text}");
        assert!(text.contains("[100%]"), "text={text}");
        assert!(
            text.contains("64 passed, 0 failed, 1 skipped"),
            "text={text}"
        );
    }

    // `-q` suppresses the `collected` header while keeping progress dots and `[100%]`.
    let q_out = repo.run(&[
        "--progress=always",
        "-q",
        "-n",
        "2",
        "--python",
        &repo.python,
    ]);
    assert!(q_out.status.success());
    let q_text = String::from_utf8_lossy(&q_out.stdout);
    assert!(!q_text.contains("collected 65 items"), "q_text={q_text}");
    assert!(q_text.contains("[100%]"), "q_text={q_text}");

    // `--no-progress` suppresses both `collected` and `[100%]`.
    let np_out = repo.run(&["--no-progress", "-n", "2", "--python", &repo.python]);
    assert!(np_out.status.success());
    let np_text = String::from_utf8_lossy(&np_out.stdout);
    assert!(!np_text.contains("collected 65 items"), "np_text={np_text}");
    assert!(!np_text.contains("[100%]"), "np_text={np_text}");

    // `--llm` always suppresses progress output even if `--progress=always` is passed.
    let llm_out = repo.run(&[
        "--progress=always",
        "--llm",
        "-n",
        "2",
        "--python",
        &repo.python,
    ]);
    assert!(llm_out.status.success());
    for line in String::from_utf8_lossy(&llm_out.stdout).lines() {
        assert!(
            serde_json::from_str::<Value>(line).is_ok(),
            "non-JSONL leaked under --llm: {line:?}"
        );
    }
}

#[test]
fn scoped_coverage_and_fast_subinterp_cext_abort() {
    let mut repo = TempRepo::new("scoped_cov_fb");
    repo.stop_daemon = true;
    repo.write("pkg/__init__.py", "");
    repo.write(
        "pkg/calc.py",
        "def add(a: int, b: int) -> int:\n    return a + b\n",
    );
    repo.write("other/__init__.py", "");
    repo.write("other/unused.py", "def unused():\n    return 123\n");
    repo.write(
        "tests/test_cov.py",
        "from pkg.calc import add\nfrom other.unused import unused\n\ndef test_both():\n    assert add(2, 3) == 5\n    assert unused() == 123\n",
    );

    let cov_json = repo.path.join("cov.json");
    let out = repo.run(&[
        "--cold",
        "-n",
        "1",
        "--cov=pkg",
        &format!("--cov-report=json:{}", cov_json.to_string_lossy()),
        "--python",
        &repo.python,
    ]);
    assert!(
        out.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let data: Value = serde_json::from_slice(&fs::read(&cov_json).unwrap()).unwrap();
    let files = data["files"].as_object().unwrap();
    assert!(files.contains_key("pkg/calc.py"), "files={files:?}");
    assert!(!files.contains_key("other/unused.py"), "files={files:?}");

    if is_python_314_or_newer(&repo.python) {
        let fb_repo = TempRepo::new("subinterp_abort");
        // Record which files actually get imported during sub-interpreter collection:
        // collection must abort after the very first single-phase C-extension ImportError.
        for name in ["test_01.py", "test_02.py", "test_03.py", "test_04.py"] {
            fb_repo.write(
                &format!("tests/{name}"),
                &format!(
                    concat!(
                        "import pathlib\n",
                        "try:\n",
                        "    from concurrent import interpreters as _ci\n",
                        "    _in_sub = _ci.get_current().id != _ci.get_main().id\n",
                        "except Exception:\n",
                        "    _in_sub = False\n",
                        "if _in_sub:\n",
                        "    with open(pathlib.Path(__file__).parent / 'sub_hits.txt', 'a') as f:\n",
                        "        f.write('{name}\\n')\n",
                        "    raise ImportError('module fake_ext does not support loading in subinterpreters')\n",
                        "def test_ok():\n",
                        "    assert True\n",
                    ),
                    name = name,
                ),
            );
        }
        let fb_out = fb_repo
            .cmd(&[
                "--cold",
                "-n",
                "2",
                "--backend",
                "subinterp",
                "-p",
                "no:time_machine",
                "--llm",
                "--python",
                &fb_repo.python,
            ])
            .env("PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1")
            .output()
            .expect("failed to run ryjin");
        assert!(
            fb_out.status.success(),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&fb_out.stdout),
            String::from_utf8_lossy(&fb_out.stderr)
        );
        let hits = fs::read_to_string(fb_repo.path.join("tests/sub_hits.txt")).unwrap_or_default();
        let hit_lines: Vec<&str> = hits.lines().filter(|l| !l.is_empty()).collect();
        assert_eq!(
            hit_lines.len(),
            1,
            "sub-interpreter collection should abort after the first failing file, got: {hit_lines:?}"
        );
    }
}

#[test]
fn review_fixes_scoped_setup_retry_deferred_teardown_and_unrepresented_failures() {
    // 1. Transient module-scoped fixture setup failure retries cleanly while preserving next item.
    let mod_repo = TempRepo::new("rev_mod_setup_retry");
    mod_repo.write(
        "tests/test_mod_retry.py",
        concat!(
            "from pathlib import Path\n",
            "import pytest\n\n",
            "FLAG = Path(__file__).with_name('mod_calls.txt')\n\n",
            "@pytest.fixture(scope='module')\n",
            "def flaky_mod():\n",
            "    n = int(FLAG.read_text()) if FLAG.exists() else 0\n",
            "    FLAG.write_text(str(n + 1))\n",
            "    if n == 0:\n",
            "        raise RuntimeError('transient mod setup')\n",
            "    return 'ready'\n\n",
            "def test_first(flaky_mod):\n",
            "    assert flaky_mod == 'ready'\n\n",
            "def test_second(flaky_mod):\n",
            "    assert flaky_mod == 'ready'\n",
        ),
    );
    let mod_out = mod_repo.run(&[
        "--cold",
        "-n",
        "1",
        "--backend",
        "fork",
        "--reruns",
        "1",
        "--llm",
        "--python",
        &mod_repo.python,
    ]);
    assert!(
        mod_out.status.success(),
        "module setup retry failed: stdout={} stderr={}",
        String::from_utf8_lossy(&mod_out.stdout),
        String::from_utf8_lossy(&mod_out.stderr)
    );
    let mod_sum = parse_jsonl(&mod_out.stdout)
        .into_iter()
        .find(|e| e["t"] == "summary")
        .unwrap();
    assert_eq!(mod_sum["passed"], 2);
    assert_eq!(mod_sum["failed"], 0);
    assert_eq!(mod_sum["reruns"], 1);
    assert_eq!(
        fs::read_to_string(mod_repo.path.join("tests/mod_calls.txt")).unwrap(),
        "2"
    );

    // 2. Failing session finalizer on last item with `--reruns 1` reports teardown error testcase.
    let td_repo = TempRepo::new("rev_deferred_teardown");
    td_repo.write(
        "tests/test_td.py",
        concat!(
            "import pytest\n\n",
            "@pytest.fixture(scope='session')\n",
            "def bad_sess():\n",
            "    yield 'ok'\n",
            "    raise RuntimeError('session teardown boom')\n\n",
            "def test_only(bad_sess):\n",
            "    assert bad_sess == 'ok'\n",
        ),
    );
    let td_junit = td_repo.path.join("junit.xml");
    let td_ctrf = td_repo.path.join("ctrf.json");
    let td_out = td_repo.run(&[
        "--cold",
        "-n",
        "1",
        "--backend",
        "fork",
        "--reruns",
        "1",
        "--junitxml",
        td_junit.to_str().unwrap(),
        "--ctrf",
        td_ctrf.to_str().unwrap(),
        "--llm",
        "--python",
        &td_repo.python,
    ]);
    assert_eq!(
        td_out.status.code(),
        Some(1),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&td_out.stdout),
        String::from_utf8_lossy(&td_out.stderr)
    );
    let td_xml = fs::read_to_string(&td_junit).unwrap();
    assert!(td_xml.contains("session teardown boom"), "td_xml={td_xml}");
    let td_ctrf_val: Value = serde_json::from_slice(&fs::read(&td_ctrf).unwrap()).unwrap();
    assert!(
        td_ctrf_val["results"]["summary"]["failed"]
            .as_u64()
            .unwrap_or(0)
            + td_ctrf_val["results"]["summary"]["other"]
                .as_u64()
                .unwrap_or(0)
            >= 1,
        "td_ctrf={td_ctrf_val}"
    );

    // 3. Raising custom `pytest_sessionfinish` hook appears in JUnit/CTRF even with passing tests.
    let sf_repo = TempRepo::new("rev_sessionfinish_report");
    sf_repo.write(
        "tests/conftest.py",
        "def pytest_sessionfinish(session, exitstatus):\n    raise RuntimeError('finish hook boom')\n",
    );
    sf_repo.write("tests/test_ok.py", "def test_pass():\n    assert True\n");
    let sf_junit = sf_repo.path.join("junit.xml");
    let sf_ctrf = sf_repo.path.join("ctrf.json");
    let sf_out = sf_repo.run(&[
        "--cold",
        "-n",
        "1",
        "--junitxml",
        sf_junit.to_str().unwrap(),
        "--ctrf",
        sf_ctrf.to_str().unwrap(),
        "--llm",
        "--python",
        &sf_repo.python,
    ]);
    assert_eq!(sf_out.status.code(), Some(1));
    if is_python_314_or_newer(&sf_repo.python) {
        let sf_xml = fs::read_to_string(&sf_junit).unwrap();
        assert!(
            sf_xml.contains("sessionfinish") || sf_xml.contains("finish hook boom"),
            "sf_xml={sf_xml}"
        );
        let sf_ctrf_val: Value = serde_json::from_slice(&fs::read(&sf_ctrf).unwrap()).unwrap();
        assert!(
            sf_ctrf_val["results"]["summary"]["failed"]
                .as_u64()
                .unwrap_or(0)
                >= 1,
            "sf_ctrf={sf_ctrf_val}"
        );
    }
}
