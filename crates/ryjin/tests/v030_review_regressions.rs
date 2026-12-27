//! Integration regression tests for configuration scoping, coverage filters,
//! plugin isolation, warning contexts, and workspace discovery semantics.

use serde_json::Value;
use std::collections::BTreeSet;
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
        let path =
            std::env::temp_dir().join(format!("ryjin_r3_{prefix}_{}_{id}", std::process::id()));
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
        self.run_with_env(args, &[])
    }

    fn run_with_env(&self, args: &[&str], envs: &[(&str, &str)]) -> std::process::Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ryjin"));
        cmd.arg("--root").arg(&self.path).args(args);
        cmd.current_dir(&self.path);
        for (k, v) in envs {
            cmd.env(k, v);
        }
        cmd.output().unwrap()
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = Command::new(env!("CARGO_BIN_EXE_ryjin"))
            .arg("--root")
            .arg(&self.path)
            .args(["daemon", "stop"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn parse_summary(stdout: &[u8]) -> Value {
    let text = String::from_utf8_lossy(stdout);
    text.lines()
        .rev()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|v| v["t"] == "summary")
        .unwrap_or_else(|| panic!("no summary JSONL line in stdout:\n{text}"))
}

fn has_module(python: &str, mod_name: &str) -> bool {
    Command::new(python)
        .args(["-c", &format!("import {mod_name}")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn init_git_repo(path: &Path) {
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "test@example.com"][..],
        &["config", "user.name", "Test"][..],
        &["add", "."][..],
        &["commit", "-q", "-m", "init"][..],
    ] {
        assert!(
            Command::new("git")
                .args(args)
                .current_dir(path)
                .status()
                .unwrap()
                .success()
        );
    }
}

#[test]
fn active_config_inline_snapshot_and_branch_diff_cov_gate() {
    if has_module(&TempRepo::new("probe_is").python, "inline_snapshot") {
        let repo = TempRepo::new("active_cfg_is");
        repo.write(
            "pyproject.toml",
            "[tool.pytest.ini_options]\naddopts = \"--inline-snapshot=fix\"\n",
        );
        repo.write("custom.ini", "[pytest]\n");
        let orig =
            "from inline_snapshot import snapshot\n\ndef test_s():\n    assert 2 == snapshot(1)\n";
        repo.write("tests/test_s.py", orig);
        let out = repo.run(&[
            "--cold",
            "-n",
            "1",
            "-c",
            "custom.ini",
            "--llm",
            "--python",
            &repo.python,
        ]);
        assert!(!out.status.success());
        assert_eq!(
            fs::read_to_string(repo.path.join("tests/test_s.py")).unwrap(),
            orig,
            "inactive pyproject.toml --inline-snapshot=fix must not rewrite test source"
        );
    }

    let dc = TempRepo::new("branch_diff_cov");
    if has_module(&dc.python, "pytest_cov") {
        dc.write("pkg/__init__.py", "");
        dc.write("pkg/mod.py", "def f(x):\n    return 1\n");
        dc.write("tests/test_mod.py", "def test_ok():\n    assert True\n");
        init_git_repo(&dc.path);
        dc.write(".coveragerc", "[run]\nsource = pkg\nbranch = true\n");
        dc.write(
            "pkg/mod.py",
            "def f(x):\n    if x:\n        return 1\n    return 2\n",
        );
        let out = dc.run(&[
            "--cold",
            "-n",
            "1",
            "--cov",
            "--diff-cov",
            "--diff-cov-fail-under=100",
            "--python",
            &dc.python,
        ]);
        assert_eq!(
            out.status.code(),
            Some(1),
            "branch coverage passthrough must enforce --diff-cov-fail-under=100: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn testpaths_audit_globs_spaces_rootdir_and_doctest_affected() {
    // 1. `-c alt.ini` with `testpaths = specs` audits `specs/` for both `-k` and isolation.
    let tp = TempRepo::new("audit_testpaths");
    tp.write("alt.ini", "[pytest]\ntestpaths = specs\n");
    tp.write(
        "tests/test_unrelated.py",
        "def test_u():\n    assert True\n",
    );
    tp.write(
        "specs/test_wanted.py",
        "def test_wanted(monkeypatch):\n    monkeypatch.setenv('RYJIN_TP_ISO', '1')\n    assert False\n",
    );
    let k_out = tp.run(&[
        "--cold", "-n", "1", "-c", "alt.ini", "-k", "wanted", "--llm", "--python", &tp.python,
    ]);
    assert!(
        !k_out.status.success(),
        "-c alt.ini testpaths=specs -k wanted must run specs/test_wanted.py: stdout={}",
        String::from_utf8_lossy(&k_out.stdout)
    );
    let iso_out = tp.run(&[
        "--cold", "-n", "2", "-c", "alt.ini", "--llm", "--python", &tp.python,
    ]);
    assert!(!iso_out.status.success());
    assert_ne!(
        parse_summary(&iso_out.stdout)["backend"].as_str(),
        Some("pep734-subinterp"),
        "monkeypatch.setenv inside testpaths=specs must force process isolation"
    );

    // 2. Glob `testpaths = */unit` and unmatched fallback.
    let gl = TempRepo::new("testpaths_glob");
    gl.write(
        "pyproject.toml",
        "[tool.pytest.ini_options]\ntestpaths = [\"*/unit\"]\n",
    );
    gl.write("a/unit/test_bad.py", "def test_bad():\n    assert False\n");
    let gl_out = gl.run(&[
        "--cold",
        "-n",
        "1",
        "--affected",
        "a/unit/test_bad.py",
        "--llm",
        "--python",
        &gl.python,
    ]);
    assert!(
        !gl_out.status.success(),
        "testpaths=*/unit must select a/unit/test_bad.py"
    );

    let fb = TempRepo::new("testpaths_fallback");
    fb.write(
        "pyproject.toml",
        "[tool.pytest.ini_options]\ntestpaths = [\"no_match_*\"]\n",
    );
    fb.write("tests/test_bad.py", "def test_bad():\n    assert False\n");
    let fb_out = fb.run(&[
        "--cold",
        "-n",
        "1",
        "--affected",
        "tests/test_bad.py",
        "--llm",
        "--python",
        &fb.python,
    ]);
    assert!(
        !fb_out.status.success(),
        "unmatched testpaths must fall back to full discovery"
    );

    // 3. TOML array entries containing spaces are preserved.
    let sp = TempRepo::new("testpaths_spaces");
    sp.write(
        "pyproject.toml",
        "[tool.pytest.ini_options]\ntestpaths = [\"unit tests\"]\n",
    );
    sp.write("unit tests/test_y.py", "def test_y():\n    assert False\n");
    let sp_out = sp.run(&[
        "--cold",
        "-n",
        "1",
        "--affected",
        "unit tests/test_y.py",
        "--llm",
        "--python",
        &sp.python,
    ]);
    assert!(
        !sp_out.status.success(),
        "testpaths with spaces must select unit tests/test_y.py"
    );

    // 4. `-c alt/pytest.ini` from parent dir ignores `testpaths` when invocation_dir != rootdir.
    let inv = TempRepo::new("inv_vs_rootdir");
    inv.write("alt/pytest.ini", "[pytest]\ntestpaths = sub\n");
    inv.write("test_outside.py", "def test_out():\n    assert False\n");
    let inv_out = inv.run(&[
        "--cold",
        "-n",
        "1",
        "-c",
        "alt/pytest.ini",
        "--affected",
        "test_outside.py",
        "--llm",
        "--python",
        &inv.python,
    ]);
    assert!(
        !inv_out.status.success(),
        "-c alt/pytest.ini from parent dir must collect test_outside.py"
    );

    // 5. Standalone doctest module under `-c doctest.ini --affected calc.py`.
    let dt = TempRepo::new("standalone_doctest_aff");
    dt.write("doctest.ini", "[pytest]\naddopts = --doctest-modules\n");
    dt.write(
        "calc.py",
        "def inc(x):\n    \"\"\"\n    >>> inc(1)\n    99\n    \"\"\"\n    return x + 1\n",
    );
    let dt_out = dt.run(&[
        "--cold",
        "-n",
        "1",
        "-c",
        "doctest.ini",
        "--affected",
        "calc.py",
        "--llm",
        "--python",
        &dt.python,
    ]);
    assert!(
        !dt_out.status.success(),
        "standalone doctest module calc.py must run and fail under --affected"
    );
}

#[test]
fn semantic_cache_scopes_plugins_and_addopts_selection() {
    let repo = TempRepo::new("sem_plugin_scope");
    let site = repo.path.join("site");
    fs::create_dir_all(&site).unwrap();
    fs::write(
        site.join("select_only.py"),
        "def pytest_collection_modifyitems(config, items):\n    items[:] = [i for i in items if 'good' in i.name]\n",
    )
    .unwrap();
    repo.write(
        "test_selected.py",
        "def test_good():\n    assert True\n\ndef test_bad():\n    assert False\n",
    );
    let p_run = repo.run_with_env(
        &[
            "--cold",
            "-n",
            "1",
            "-p",
            "select_only",
            "--affected",
            "test_selected.py",
            "--llm",
            "--python",
            &repo.python,
        ],
        &[("PYTHONPATH", site.to_str().unwrap())],
    );
    assert!(
        p_run.status.success(),
        "filtered -p select_only run passes: stdout={}",
        String::from_utf8_lossy(&p_run.stdout)
    );
    let u_run = repo.run(&[
        "--cold",
        "-n",
        "1",
        "--affected",
        "test_selected.py",
        "--llm",
        "--python",
        &repo.python,
    ]);
    assert!(
        !u_run.status.success(),
        "unfiltered --affected must not reuse -p select_only green hash: stdout={}",
        String::from_utf8_lossy(&u_run.stdout)
    );
    let o_run = repo.run(&[
        "--cold",
        "-n",
        "1",
        "-o",
        "addopts=-k good",
        "--affected",
        "test_selected.py",
        "--llm",
        "--python",
        &repo.python,
    ]);
    assert!(o_run.status.success());
    let u2 = repo.run(&[
        "--cold",
        "-n",
        "1",
        "--affected",
        "test_selected.py",
        "--llm",
        "--python",
        &repo.python,
    ]);
    assert!(
        !u2.status.success(),
        "unfiltered --affected must not reuse -o addopts=-k good green hash"
    );
}

#[test]
fn internal_token_trust_append_mode_autoload_zero_hyp_mod_warnings_and_loadscope_ff() {
    // 1. External plugin named `ryjin_demo` is NOT trusted as internal.
    let ext = TempRepo::new("ext_ryjin_prefix");
    let site = ext.path.join("site");
    fs::create_dir_all(site.join("ryjin_demo-0.1.0.dist-info")).unwrap();
    fs::write(
        site.join("acme_plug.py"),
        "def pytest_runtest_call(item):\n    raise RuntimeError('external ryjin_demo executed')\n",
    )
    .unwrap();
    fs::write(
        site.join("ryjin_demo-0.1.0.dist-info/entry_points.txt"),
        "[pytest11]\nryjin_demo = acme_plug\n",
    )
    .unwrap();
    ext.write("tests/test_ok.py", "def test_ok():\n    assert True\n");
    let ext_out = ext.run_with_env(
        &["--cold", "-n", "1", "--llm", "--python", &ext.python],
        &[("PYTHONPATH", site.to_str().unwrap())],
    );
    assert!(
        !ext_out.status.success(),
        "external ryjin_demo plugin hook must not be bypassed: stdout={}",
        String::from_utf8_lossy(&ext_out.stdout)
    );

    // 2. `--import-mode=append` keeps existing PYTHONPATH ahead of `tests/`.
    let app = TempRepo::new("import_append");
    let ext_py = app.path.join("ext_py");
    fs::create_dir_all(&ext_py).unwrap();
    fs::write(ext_py.join("shared_helper.py"), "ORIGIN = 'external'\n").unwrap();
    app.write("tests/shared_helper.py", "ORIGIN = 'tests'\n");
    app.write(
        "tests/test_origin.py",
        "import shared_helper\ndef test_origin():\n    assert shared_helper.ORIGIN == 'external'\n",
    );
    let app_out = app.run_with_env(
        &[
            "--cold",
            "-n",
            "1",
            "--import-mode=append",
            "--llm",
            "--python",
            &app.python,
        ],
        &[("PYTHONPATH", ext_py.to_str().unwrap())],
    );
    assert!(
        app_out.status.success(),
        "--import-mode=append must keep PYTHONPATH ahead of tests/: stdout={} stderr={}",
        String::from_utf8_lossy(&app_out.stdout),
        String::from_utf8_lossy(&app_out.stderr)
    );

    // 3. `PYTEST_DISABLE_PLUGIN_AUTOLOAD=0` still disables autoload (any nonempty value).
    let auto0 = TempRepo::new("autoload_zero");
    let bad_site = auto0.path.join("bad_site");
    fs::create_dir_all(bad_site.join("drop_all-0.1.0.dist-info")).unwrap();
    fs::write(
        bad_site.join("drop_all.py"),
        "def pytest_collection_modifyitems(items):\n    items.clear()\n",
    )
    .unwrap();
    fs::write(
        bad_site.join("drop_all-0.1.0.dist-info/entry_points.txt"),
        "[pytest11]\ndrop_all = drop_all\n",
    )
    .unwrap();
    auto0.write("tests/test_fail.py", "def test_fail():\n    assert False\n");
    let auto0_out = auto0.run_with_env(
        &["--cold", "-n", "1", "--llm", "--python", &auto0.python],
        &[
            ("PYTHONPATH", bad_site.to_str().unwrap()),
            ("PYTEST_DISABLE_PLUGIN_AUTOLOAD", "0"),
        ],
    );
    assert!(
        !auto0_out.status.success(),
        "PYTEST_DISABLE_PLUGIN_AUTOLOAD=0 must suppress autoload plugin"
    );

    // 4. `-p _hypothesis_pytestplugin` with autoload disabled is recognized.
    if has_module(&auto0.python, "hypothesis") {
        let hyp = TempRepo::new("hyp_mod_name");
        hyp.write(
            "tests/test_hyp.py",
            "import hypothesis.core\n\ndef test_flag():\n    assert hypothesis.core.running_under_pytest is True\n",
        );
        let h_out = hyp.run_with_env(
            &[
                "--cold",
                "-n",
                "1",
                "-p",
                "_hypothesis_pytestplugin",
                "--llm",
                "--python",
                &hyp.python,
            ],
            &[("PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1")],
        );
        assert!(
            h_out.status.success(),
            "-p _hypothesis_pytestplugin must not be skipped: stdout={} stderr={}",
            String::from_utf8_lossy(&h_out.stdout),
            String::from_utf8_lossy(&h_out.stderr)
        );
    }

    // 5. `PYTHON_CONTEXT_AWARE_WARNINGS=1` isolates warning filters per symbolic case.
    let cw = TempRepo::new("ctx_aware_warn");
    cw.write(
        "tests/test_cw.py",
        "import warnings, pytest\n@pytest.mark.parametrize('i', [1, 2])\ndef test_w(i):\n    if i == 1:\n        warnings.simplefilter('ignore')\n    warnings.warn('boom', UserWarning)\n",
    );
    let cw_out = cw.run_with_env(
        &[
            "--cold",
            "-n",
            "1",
            "--disable-warnings",
            "-W",
            "error",
            "--llm",
            "--python",
            &cw.python,
        ],
        &[("PYTHON_CONTEXT_AWARE_WARNINGS", "1")],
    );
    assert!(!cw_out.status.success());
    assert_eq!(parse_summary(&cw_out.stdout)["passed"].as_u64(), Some(1));
    assert_eq!(parse_summary(&cw_out.stdout)["failed"].as_u64(), Some(1));

    // 6. `--dist=loadscope --ff` keeps one parametrized function on a single worker.
    let ls = TempRepo::new("loadscope_ff");
    ls.write(
        "tests/test_p.py",
        r#"
import os, pathlib, pytest

LOG = pathlib.Path("lsff_pids.txt")

@pytest.mark.parametrize("i", range(4))
def test_p(i):
    with LOG.open("a", encoding="utf-8") as fh:
        fh.write(f"{os.getpid()}\n")
    if i == 1 and not pathlib.Path("fix_now").exists():
        assert False
"#,
    );
    let r1 = ls.run(&[
        "--cold",
        "-n",
        "2",
        "--dist=loadscope",
        "--backend",
        "fork",
        "--llm",
        "--python",
        &ls.python,
    ]);
    assert!(!r1.status.success());
    let _ = fs::remove_file(ls.path.join("lsff_pids.txt"));
    ls.write("fix_now", "1");
    let r2 = ls.run(&[
        "--cold",
        "-n",
        "2",
        "--dist=loadscope",
        "--ff",
        "--backend",
        "fork",
        "--llm",
        "--python",
        &ls.python,
    ]);
    assert!(r2.status.success());
    let pids: BTreeSet<String> = fs::read_to_string(ls.path.join("lsff_pids.txt"))
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        pids.len(),
        1,
        "loadscope --ff split test_p across workers: {pids:?}"
    );
}

#[test]
fn cov_omit_active_config_stop_and_scoped_lf_and_ignore_parents() {
    // 1. `[run] omit` excludes omitted file from threshold.
    let om = TempRepo::new("cov_omit");
    om.write("pkg/__init__.py", "");
    om.write("pkg/used.py", "def f():\n    return 1\n");
    om.write("pkg/optional.py", "def g():\n    return 2\n");
    om.write(
        "tests/test_u.py",
        "def test_u():\n    from pkg.used import f\n    assert f() == 1\n",
    );
    om.write(
        "cov_omit.ini",
        "[run]\nsource = pkg\nomit = pkg/optional.py\n[report]\nfail_under = 100\n",
    );
    let om_out = om.run(&[
        "--cold",
        "-n",
        "1",
        "--cov",
        "--cov-config=cov_omit.ini",
        "--llm",
        "--python",
        &om.python,
    ]);
    assert!(
        om_out.status.success(),
        "omitted file must not drop coverage below 100%: stdout={} stderr={}",
        String::from_utf8_lossy(&om_out.stdout),
        String::from_utf8_lossy(&om_out.stderr)
    );

    // 2. `.coveragerc` without `branch` stops fallthrough to `pyproject.toml` `branch = true`.
    let br = TempRepo::new("cov_stop_default");
    br.write(".coveragerc", "[run]\nsource = pkg\n");
    br.write("pyproject.toml", "[tool.coverage.run]\nbranch = true\n");
    br.write("pkg/__init__.py", "");
    br.write(
        "pkg/used.py",
        "def f(x):\n    y = 0\n    if x:\n        y = 1\n    return y\n",
    );
    br.write(
        "tests/test_u.py",
        "def test_u():\n    from pkg.used import f\n    assert f(True) == 1\n",
    );
    let br_out = br.run(&[
        "--cold", "-n", "1", "--cov", "--llm", "--python", &br.python,
    ]);
    assert!(
        br_out.status.success(),
        ".coveragerc must stop fallthrough to pyproject.toml branch=true: stdout={} stderr={}",
        String::from_utf8_lossy(&br_out.stdout),
        String::from_utf8_lossy(&br_out.stderr)
    );
    assert!(parse_summary(&br_out.stdout)["backend"].as_str().is_some());

    // 3. `--lf` resolves relative CLI targets against invocation_root when `-c alt/custom.ini`.
    let lfr = TempRepo::new("lf_inv_root");
    lfr.write("alt/custom.ini", "[pytest]\n");
    lfr.write(
        "alt/tests/test_dupe.py",
        "def test_d():\n    assert False\n",
    );
    lfr.write("tests/test_dupe.py", "def test_d():\n    assert True\n");
    let lfr1 = lfr.run(&[
        "--cold",
        "-n",
        "1",
        "-c",
        "alt/custom.ini",
        "--llm",
        "--python",
        &lfr.python,
    ]);
    assert!(!lfr1.status.success());
    let lfr2 = lfr.run(&[
        "--cold",
        "-n",
        "1",
        "-c",
        "alt/custom.ini",
        "--lf",
        "tests/test_dupe.py",
        "--llm",
        "--python",
        &lfr.python,
    ]);
    assert!(
        lfr2.status.success(),
        "--lf tests/test_dupe.py must target top-level passing file, not alt/tests/test_dupe.py: stdout={}",
        String::from_utf8_lossy(&lfr2.stdout)
    );

    // 4. Implicit `--lf` respects active `testpaths`.
    let lft = TempRepo::new("lf_testpaths");
    lft.write("unit.ini", "[pytest]\ntestpaths = tests/unit\n");
    lft.write("tests/unit/test_u.py", "def test_u():\n    assert True\n");
    lft.write(
        "tests/integration/test_i.py",
        "def test_i():\n    assert False\n",
    );
    let lft1 = lft.run(&["--cold", "-n", "1", "--llm", "--python", &lft.python]);
    assert!(!lft1.status.success());
    let lft2 = lft.run(&[
        "--cold",
        "-n",
        "1",
        "-c",
        "unit.ini",
        "--lf",
        "--llm",
        "--python",
        &lft.python,
    ]);
    assert!(
        lft2.status.success(),
        "implicit --lf under testpaths=tests/unit must skip tests/integration: stdout={}",
        String::from_utf8_lossy(&lft2.stdout)
    );

    // 5. `--ignore-glob` matches parent directories for generated `--affected` targets.
    let igp = TempRepo::new("aff_ignore_parent_glob");
    igp.write(
        "tests/slow/test_slow.py",
        "def test_slow():\n    assert False\n",
    );
    let igp_out = igp.run(&[
        "--cold",
        "-n",
        "1",
        "--affected",
        "tests/slow/test_slow.py",
        "--ignore-glob=tests/sl*ow",
        "--llm",
        "--python",
        &igp.python,
    ]);
    assert!(
        igp_out.status.success(),
        "--ignore-glob=tests/sl*ow must exclude tests/slow/test_slow.py: stdout={}",
        String::from_utf8_lossy(&igp_out.stdout)
    );
}

#[test]
fn workspace_addopts_pyfiles_affected_ignores_testpaths_and_basetemp() {
    let ws = TempRepo::new("ws_r3");
    ws.write(
        "pyproject.toml",
        "[tool.uv.workspace]\nmembers = [\"packages/*\"]\n",
    );
    ws.write(
        "packages/alpha/pyproject.toml",
        "[project]\nname = \"alpha\"\nversion = \"0.1.0\"\n",
    );
    ws.write(
        "packages/alpha/tests/test_bad.py",
        "def test_bad():\n    assert False\n",
    );
    ws.write(
        "packages/beta/pyproject.toml",
        "[project]\nname = \"beta\"\nversion = \"0.1.0\"\n",
    );
    ws.write(
        "packages/beta/tests/test_ok.py",
        "def test_ok():\n    assert True\n",
    );
    ws.write(
        "tests/check_bad.py",
        "def test_root_bad():\n    assert False\n",
    );

    // 1. Root discovery uses `PYTEST_ADDOPTS='-o python_files=check_*.py'`.
    let r1 = ws.run_with_env(
        &["--cold", "-n", "1", "--llm", "--python", &ws.python],
        &[("PYTEST_ADDOPTS", "-o python_files=check_*.py")],
    );
    assert!(
        !r1.status.success(),
        "PYTEST_ADDOPTS python_files=check_*.py must include root tests/check_bad.py"
    );

    // 2. Workspace `--affected ... --ignore=packages/alpha` respects ignores.
    let r2 = ws.run(&[
        "--cold",
        "-n",
        "1",
        "--affected",
        "packages/alpha/tests/test_bad.py",
        "--ignore=packages/alpha",
        "--llm",
        "--python",
        &ws.python,
    ]);
    assert!(
        r2.status.success(),
        "workspace --affected must honor --ignore=packages/alpha: stdout={}",
        String::from_utf8_lossy(&r2.stdout)
    );

    // 3. Workspace `--basetemp` creates member parent dir before PEP 734 subinterp startup.
    let bt_out = ws.run_with_env(
        &[
            "--cold",
            "-n",
            "1",
            "--basetemp=ws_bt",
            "--llm",
            "--python",
            &ws.python,
            "packages/beta",
        ],
        &[("PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1")],
    );
    assert!(
        bt_out.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&bt_out.stdout),
        String::from_utf8_lossy(&bt_out.stderr)
    );
    assert!(
        ws.path.join("ws_bt/packages__beta").is_dir(),
        "expected member basetemp parent dir created"
    );
    if has_module(&ws.python, "pytest") {
        let bt_sum = parse_summary(&bt_out.stdout);
        let b = bt_sum["backend"].as_str().unwrap_or("");
        assert_ne!(
            b, "cow-fork (pep734-fallback)",
            "workspace --basetemp must not fall back from PEP 734 due to missing parent dir: {b}"
        );
    }

    // 4. Workspace `-c custom.ini` with `testpaths = tests` resolves relative to member rootdir.
    ws.write("custom.ini", "[pytest]\ntestpaths = tests\n");
    let wt = ws.run(&[
        "--cold",
        "-n",
        "1",
        "-c",
        "custom.ini",
        "--affected",
        "packages/alpha/tests/test_bad.py",
        "--llm",
        "--python",
        &ws.python,
    ]);
    assert!(
        !wt.status.success(),
        "workspace -c custom.ini testpaths=tests must select packages/alpha/tests/test_bad.py: stdout={}",
        String::from_utf8_lossy(&wt.stdout)
    );
}

#[test]
fn branch_passthrough_constraints_implicit_cov_positional_and_llm_diagnostics() {
    let repo = TempRepo::new("branch_pt_r4");
    repo.write(".coveragerc", "[run]\nsource = pkg\nbranch = true\n");
    repo.write("pkg/__init__.py", "");
    repo.write(
        "pkg/mod.py",
        "def f(x):\n    y = 0\n    if x:\n        y = 1\n    return y\n",
    );
    repo.write(
        "tests/test_mod.py",
        "from pkg.mod import f\ndef test_m():\n    assert f(True) == 1\n",
    );
    repo.write(
        "tests/test_other_fail.py",
        "def test_other_fail():\n    assert False\n",
    );

    // `[run] branch = true` now runs natively, so `--shard 1/2` succeeds without passthrough rejection.
    if has_module(&repo.python, "pytest_cov") {
        let sh = repo.run(&[
            "--cold",
            "-n",
            "1",
            "--cov",
            "--shard",
            "1/2",
            "--llm",
            "--python",
            &repo.python,
        ]);
        let sh_sum = parse_summary(&sh.stdout);
        assert!(
            sh_sum.get("passed").is_some() && sh_sum.get("failed").is_some(),
            "native branch coverage with --shard 1/2 must execute cleanly: stdout={} stderr={}",
            String::from_utf8_lossy(&sh.stdout),
            String::from_utf8_lossy(&sh.stderr)
        );
        assert_eq!(
            sh_sum["passed"].as_u64().unwrap_or(0) + sh_sum["failed"].as_u64().unwrap_or(0),
            1,
            "expected shard 1/2 to execute 1 of 2 test files: stdout={}",
            String::from_utf8_lossy(&sh.stdout)
        );

        // Implicit coverage flag `--cov-fail-under=100` activates pytest-cov explicitly.
        let imp = repo.run(&[
            "--cold",
            "-n",
            "1",
            "--cov-fail-under=100",
            "--python",
            &repo.python,
            "tests/test_mod.py",
        ]);
        assert!(
            !imp.status.success(),
            "implicit --cov-fail-under=100 must enforce branch coverage under passthrough"
        );

        // Bare `--cov tests/test_mod.py` must not swallow the positional target or run test_other_fail.py.
        let bare = repo.run(&[
            "--cold",
            "-n",
            "1",
            "--cov",
            "--llm",
            "--python",
            &repo.python,
            "tests/test_mod.py",
        ]);
        assert!(
            bare.status.success(),
            "bare --cov tests/test_mod.py must only run test_mod.py: stdout={} stderr={}",
            String::from_utf8_lossy(&bare.stdout),
            String::from_utf8_lossy(&bare.stderr)
        );
        assert_eq!(parse_summary(&bare.stdout)["passed"].as_u64(), Some(1));

        // `--llm -q -q` retains structured failure counts and failure events.
        let qq = repo.run(&[
            "--cold",
            "-n",
            "1",
            "--cov",
            "--llm",
            "-q",
            "-q",
            "--python",
            &repo.python,
            "tests/test_other_fail.py",
        ]);
        assert!(!qq.status.success());
        let qq_sum = parse_summary(&qq.stdout);
        assert_eq!(
            qq_sum["failed"].as_u64(),
            Some(1),
            "expected structured failure count under --llm -q -q: stdout={}",
            String::from_utf8_lossy(&qq.stdout)
        );
    }

    // Missing `pytest-cov` with `branch = true` falls back to native branch coverage.
    let no_cov = TempRepo::new("branch_missing_pytest_cov");
    no_cov.write(".coveragerc", "[run]\nsource = pkg\nbranch = true\n");
    no_cov.write("pkg/__init__.py", "");
    no_cov.write(
        "pkg/mod.py",
        "def f(x):\n    if x:\n        return 1\n    return 2\n",
    );
    no_cov.write(
        "tests/test_ok.py",
        "from pkg.mod import f\ndef test_ok():\n    assert f(True) == 1\n",
    );
    let has_cov = has_module(&no_cov.python, "pytest_cov");
    if !has_cov {
        let out = no_cov.run(&[
            "--cold",
            "-n",
            "1",
            "--cov",
            "--cov-report=json:cov.json",
            "--python",
            &no_cov.python,
        ]);
        assert!(
            out.status.success(),
            "native branch fallback must succeed without pytest-cov: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let doc: Value =
            serde_json::from_str(&fs::read_to_string(no_cov.path.join("cov.json")).unwrap())
                .unwrap();
        assert_eq!(doc["meta"]["branch_coverage"], true);
    }
}

#[test]
fn cov_component_globs_source_over_run_include_and_spaces_in_source() {
    // 1. `[report] omit = pkg/*.py` must not omit `pkg/sub/mod.py`.
    let om = TempRepo::new("cov_comp_glob");
    om.write("pkg/__init__.py", "");
    om.write("pkg/top.py", "def t(): return 1\n");
    om.write("pkg/sub/__init__.py", "");
    om.write("pkg/sub/mod.py", "def m():\n    return 2\n");
    om.write(
        "tests/test_t.py",
        "def test_t():\n    from pkg.top import t\n    assert t() == 1\n",
    );
    om.write(
        "cov.ini",
        "[run]\nsource = pkg\n[report]\nomit = pkg/*.py\nfail_under = 100\n",
    );
    let om_out = om.run(&[
        "--cold",
        "-n",
        "1",
        "--cov",
        "--cov-config=cov.ini",
        "--llm",
        "--python",
        &om.python,
    ]);
    assert_eq!(
        om_out.status.code(),
        Some(1),
        "omit=pkg/*.py must not omit untested pkg/sub/mod.py: stdout={} stderr={}",
        String::from_utf8_lossy(&om_out.stdout),
        String::from_utf8_lossy(&om_out.stderr)
    );

    // 2. `[run] include` is ignored when `source` is configured.
    let inc = TempRepo::new("cov_src_over_inc");
    inc.write("pkg/__init__.py", "");
    inc.write("pkg/api.py", "def a():\n    return 1\n");
    inc.write("pkg/other.py", "def b():\n    return 2\n");
    inc.write(
        "tests/test_a.py",
        "def test_a():\n    from pkg.api import a\n    assert a() == 1\n",
    );
    inc.write(
        "cov.ini",
        "[run]\nsource = pkg\ninclude = pkg/api.py\n[report]\nfail_under = 100\n",
    );
    let inc_out = inc.run(&[
        "--cold",
        "-n",
        "1",
        "--cov",
        "--cov-config=cov.ini",
        "--llm",
        "--python",
        &inc.python,
    ]);
    assert_eq!(
        inc_out.status.code(),
        Some(1),
        "source=pkg must override [run] include=pkg/api.py: stdout={} stderr={}",
        String::from_utf8_lossy(&inc_out.stdout),
        String::from_utf8_lossy(&inc_out.stderr)
    );

    // 3. INI `source = my package` preserves spaces.
    let sp = TempRepo::new("cov_ini_spaces");
    sp.write("my package/code.py", "def f():\n    return 1\n");
    sp.write("tests/test_ok.py", "def test_ok():\n    assert True\n");
    sp.write(
        "cov.ini",
        "[run]\nsource = my package\n[report]\nfail_under = 100\n",
    );
    let sp_out = sp.run(&[
        "--cold",
        "-n",
        "1",
        "--cov",
        "--cov-config=cov.ini",
        "--llm",
        "--python",
        &sp.python,
    ]);
    assert_eq!(
        sp_out.status.code(),
        Some(1),
        "INI source with spaces must measure my package/code.py: stdout={} stderr={}",
        String::from_utf8_lossy(&sp_out.stdout),
        String::from_utf8_lossy(&sp_out.stderr)
    );
}

#[test]
fn discovery_audit_config_validation_plugins_norecursedirs_and_lf_edge_cases() {
    // 1. `testpaths = specs` still audits root `conftest.py` hazards.
    let anc = TempRepo::new("tp_anc_conftest");
    anc.write("pytest.ini", "[pytest]\ntestpaths = specs\n");
    anc.write(
        "conftest.py",
        "import pytest\n@pytest.fixture(autouse=True)\ndef _env(monkeypatch):\n    monkeypatch.setenv('RYJIN_ANC_ENV', '1')\n",
    );
    anc.write("specs/test_s.py", "def test_s():\n    assert True\n");
    let anc_out = anc.run(&["--cold", "-n", "2", "--llm", "--python", &anc.python]);
    assert!(anc_out.status.success());
    assert_ne!(
        parse_summary(&anc_out.stdout)["backend"].as_str(),
        Some("pep734-subinterp"),
        "root conftest.py monkeypatch.setenv must force process isolation under testpaths=specs"
    );

    // 2. External `-p addplug` adding markers disables static `-k` pruning.
    let ap = TempRepo::new("plugin_no_prune");
    let ap_site = ap.path.join("site");
    fs::create_dir_all(&ap_site).unwrap();
    fs::write(
        ap_site.join("addplug.py"),
        "import pytest\ndef pytest_collection_modifyitems(items):\n    for it in items:\n        it.add_marker(pytest.mark.smoke)\n",
    )
    .unwrap();
    ap.write(
        "tests/test_plain.py",
        "def test_plain():\n    assert False\n",
    );
    let ap_out = ap.run_with_env(
        &[
            "--cold", "-n", "1", "-p", "addplug", "-k", "smoke", "--llm", "--python", &ap.python,
        ],
        &[("PYTHONPATH", ap_site.to_str().unwrap())],
    );
    assert!(
        !ap_out.status.success(),
        "-p addplug adding smoke marker must not be pruned by -k smoke"
    );

    // 3. Config content change (`python_functions`) invalidates green semantic hash.
    let cfg_sem = TempRepo::new("cfg_content_sem");
    cfg_sem.write("alt.ini", "[pytest]\n");
    cfg_sem.write(
        "test_bad.py",
        "def test_ok():\n    assert True\n\ndef check_bad():\n    assert False\n",
    );
    let cs1 = cfg_sem.run(&[
        "--cold",
        "-n",
        "1",
        "-c",
        "alt.ini",
        "--affected",
        "test_bad.py",
        "--llm",
        "--python",
        &cfg_sem.python,
    ]);
    assert!(cs1.status.success());
    cfg_sem.write("alt.ini", "[pytest]\npython_functions = test_* check_*\n");
    let cs2 = cfg_sem.run(&[
        "--cold",
        "-n",
        "1",
        "-c",
        "alt.ini",
        "--affected",
        "test_bad.py",
        "--llm",
        "--python",
        &cfg_sem.python,
    ]);
    assert!(
        !cs2.status.success(),
        "editing python_functions in alt.ini must invalidate semantic green hash"
    );

    // 4. Active `norecursedirs` overrides inactive root `pyproject.toml`.
    let nr = TempRepo::new("active_norecurse");
    nr.write(
        "pyproject.toml",
        "[tool.pytest.ini_options]\nnorecursedirs = [\"slow\"]\n",
    );
    nr.write("alt.ini", "[pytest]\n");
    nr.write(
        "tests/slow/test_new.py",
        "def test_new():\n    assert False\n",
    );
    let nr_out = nr.run(&[
        "--cold", "-n", "1", "-c", "alt.ini", "-k", "new", "--llm", "--python", &nr.python,
    ]);
    assert!(
        !nr_out.status.success(),
        "empty -c alt.ini must not inherit norecursedirs=slow from pyproject.toml"
    );

    // 5. `-k` with `--doctest-modules` keeps doctest modules.
    let dtk = TempRepo::new("doctest_k_prune");
    dtk.write("pytest.ini", "[pytest]\naddopts = --doctest-modules\n");
    dtk.write(
        "calc.py",
        "def inc(x):\n    \"\"\"\n    >>> inc(1)\n    99\n    \"\"\"\n    return x + 1\n",
    );
    dtk.write(
        "tests/test_other.py",
        "def test_other():\n    assert True\n",
    );
    let dtk_out = dtk.run(&[
        "--cold",
        "-n",
        "1",
        "-c",
        "pytest.ini",
        "-k",
        "inc",
        "--llm",
        "--python",
        &dtk.python,
    ]);
    assert!(
        !dtk_out.status.success(),
        "-k inc with --doctest-modules must run calc.py doctest"
    );

    // 6. `PYTEST_ADDOPTS='-c other.ini'` selects active config.
    let envc = TempRepo::new("env_addopts_c");
    envc.write("pytest.ini", "[pytest]\ntestpaths = tests/a\n");
    envc.write("other.ini", "[pytest]\ntestpaths = tests/b\n");
    envc.write("tests/a/test_ok.py", "def test_ok():\n    assert True\n");
    envc.write(
        "tests/b/test_fail.py",
        "def test_fail():\n    assert False\n",
    );
    let envc_out = envc.run_with_env(
        &[
            "--cold",
            "-n",
            "1",
            "--affected",
            "tests/b/test_fail.py",
            "--llm",
            "--python",
            &envc.python,
        ],
        &[("PYTEST_ADDOPTS", "-c other.ini")],
    );
    assert!(
        !envc_out.status.success(),
        "PYTEST_ADDOPTS='-c other.ini' must select tests/b/test_fail.py"
    );

    // 7. Missing `-c missing.ini` errors even when `-k unmatched` matches nothing.
    let miss = TempRepo::new("missing_cfg");
    miss.write("test_ok.py", "def test_ok():\n    assert True\n");
    let miss_out = miss.run(&[
        "--cold",
        "-n",
        "1",
        "-c",
        "missing.ini",
        "-k",
        "unmatched",
        "--llm",
        "--python",
        &miss.python,
    ]);
    assert!(
        !miss_out.status.success(),
        "-c missing.ini must fail instead of returning 0 pruned tests"
    );

    // 8. `addopts = --ignore-glob=...` applies to synthesized `-k` targets.
    let igk = TempRepo::new("addopts_ignore_glob_k");
    igk.write("alt.ini", "[pytest]\naddopts = --ignore-glob=tests/sl*ow\n");
    igk.write(
        "tests/slow/test_bad.py",
        "def test_bad():\n    assert False\n",
    );
    igk.write("tests/test_ok.py", "def test_ok():\n    assert True\n");
    let igk_out = igk.run(&[
        "--cold",
        "-n",
        "1",
        "-c",
        "alt.ini",
        "-k",
        "bad",
        "--llm",
        "--python",
        &igk.python,
    ]);
    assert_eq!(
        igk_out.status.code(),
        Some(5),
        "addopts --ignore-glob must exclude tests/slow/test_bad.py even under -k bad: stdout={}",
        String::from_utf8_lossy(&igk_out.stdout)
    );
    assert_eq!(parse_summary(&igk_out.stdout)["failed"].as_u64(), Some(0));

    // 9. Dynamic affected edges are filtered by active `testpaths`.
    let dyn_tp = TempRepo::new("dyn_reach_testpaths");
    dyn_tp.write("pkg.py", "VAL = 1\n");
    dyn_tp.write("unit.ini", "[pytest]\ntestpaths = tests/unit\n");
    dyn_tp.write("tests/unit/test_u.py", "def test_u():\n    assert True\n");
    dyn_tp.write(
        "tests/integration/test_i.py",
        "def test_i():\n    assert False\n",
    );
    dyn_tp.write(
        ".ryjin_cache/dyn_reach_v1.json",
        "{\"edges\":{\"pkg.py\":[\"tests/integration/test_i.py\"]}}",
    );
    let dyn_out = dyn_tp.run(&[
        "--cold",
        "-n",
        "1",
        "-c",
        "unit.ini",
        "--affected",
        "pkg.py",
        "--llm",
        "--python",
        &dyn_tp.python,
    ]);
    assert!(
        dyn_out.status.success(),
        "dynamic reach edge outside testpaths=tests/unit must be filtered out"
    );

    // 10. `--lf` resolves cached failures outside `-c conf/c.ini` root and distinguishes exact file `testpaths`.
    let lfo = TempRepo::new("lf_outside_cfg");
    lfo.write("conf/c.ini", "[pytest]\n");
    lfo.write("tests/test_fail.py", "def test_fail():\n    assert False\n");
    lfo.write(
        "conf/.pytest_cache/v/cache/lastfailed",
        "{\"tests/test_fail.py::test_fail\": true}\n",
    );
    let lfo2 = lfo.run(&[
        "--cold",
        "-n",
        "1",
        "-c",
        "conf/c.ini",
        "--lf",
        "--lfnf=none",
        "--llm",
        "--python",
        &lfo.python,
    ]);
    assert!(
        !lfo2.status.success(),
        "--lf --lfnf=none must rerun cached failure outside conf/ root"
    );

    let lff = TempRepo::new("lf_file_vs_dir");
    lff.write("a.ini", "[pytest]\ntestpaths = tests/cases.py\n");
    lff.write("tests/cases.py", "def test_c():\n    assert False\n");
    let lff1 = lff.run(&[
        "--cold",
        "-n",
        "1",
        "-c",
        "a.ini",
        "--llm",
        "--python",
        &lff.python,
    ]);
    assert!(!lff1.status.success());
    let lff2 = lff.run(&[
        "--cold",
        "-n",
        "1",
        "-c",
        "a.ini",
        "--lf",
        "--lfnf=none",
        "--llm",
        "--python",
        &lff.python,
    ]);
    assert!(
        !lff2.status.success(),
        "exact file testpaths=tests/cases.py must retain its cached failure under --lf"
    );
}

#[test]
fn workspace_inherited_config_and_root_doctests_and_host_plugin_regressions() {
    // 1. Workspace inherited `python_files = ["spec_*.py"]` works for `--affected` and `--lf`.
    let ws = TempRepo::new("ws_inherited_cfg");
    ws.write(
        "pyproject.toml",
        "[tool.uv.workspace]\nmembers = [\"packages/*\"]\n\n[tool.pytest.ini_options]\npython_files = [\"spec_*.py\"]\n",
    );
    ws.write(
        "packages/foo/pyproject.toml",
        "[project]\nname = \"foo\"\nversion = \"0.1.0\"\n",
    );
    ws.write(
        "packages/foo/tests/spec_bad.py",
        "def test_bad():\n    assert False\n",
    );
    let w_aff = ws.run(&[
        "--cold",
        "-n",
        "1",
        "--affected",
        "packages/foo/tests/spec_bad.py",
        "--llm",
        "--python",
        &ws.python,
    ]);
    assert!(
        !w_aff.status.success(),
        "workspace inherited python_files must run packages/foo/tests/spec_bad.py under --affected"
    );
    let w_lf = ws.run(&[
        "--cold",
        "-n",
        "1",
        "--lf",
        "--lfnf=none",
        "--llm",
        "--python",
        &ws.python,
    ]);
    assert!(
        !w_lf.status.success(),
        "workspace inherited python_files must rerun packages/foo/tests/spec_bad.py under --lf"
    );

    // 2. Workspace root suite containing only doctests is retained.
    let wdt = TempRepo::new("ws_root_doctest");
    wdt.write(
        "pyproject.toml",
        "[tool.uv.workspace]\nmembers = [\"packages/*\"]\n\n[tool.pytest.ini_options]\naddopts = \"--doctest-modules\"\n",
    );
    wdt.write(
        "tests/calc.py",
        "def f():\n    \"\"\"\n    >>> f()\n    99\n    \"\"\"\n    return 1\n",
    );
    wdt.write(
        "packages/ok/pyproject.toml",
        "[project]\nname = \"ok\"\nversion = \"0.1.0\"\n",
    );
    wdt.write(
        "packages/ok/test_ok.py",
        "def test_ok():\n    assert True\n",
    );
    let wdt_out = wdt.run(&["--cold", "-n", "1", "--llm", "--python", &wdt.python]);
    assert!(
        !wdt_out.status.success(),
        "workspace root doctest-only suite must be retained and fail"
    );

    // 3. External plugin named `ryjin_xdist_compat` is NOT trusted.
    let xp = TempRepo::new("ext_xdist_compat_name");
    let xp_site = xp.path.join("site");
    fs::create_dir_all(xp_site.join("ryjin_xdist_compat-0.1.0.dist-info")).unwrap();
    fs::write(
        xp_site.join("ext_xc.py"),
        "def pytest_runtest_call(item):\n    raise RuntimeError('spoofed plugin ran')\n",
    )
    .unwrap();
    fs::write(
        xp_site.join("ryjin_xdist_compat-0.1.0.dist-info/entry_points.txt"),
        "[pytest11]\nryjin_xdist_compat = ext_xc\n",
    )
    .unwrap();
    xp.write("tests/test_ok.py", "def test_ok():\n    assert True\n");
    let xp_out = xp.run_with_env(
        &["--cold", "-n", "1", "--llm", "--python", &xp.python],
        &[("PYTHONPATH", xp_site.to_str().unwrap())],
    );
    assert!(
        !xp_out.status.success(),
        "external ryjin_xdist_compat plugin hook must not be bypassed"
    );

    // 4. Two distinct `[pytest11]` entry points from one module both load.
    let dp = TempRepo::new("dual_ep_same_mod");
    let dp_site = dp.path.join("site");
    fs::create_dir_all(dp_site.join("dual_ep-0.1.0.dist-info")).unwrap();
    fs::write(
        dp_site.join("plugs.py"),
        "import pytest\nclass First:\n    @pytest.fixture\n    def fx_a(self): return 'A'\nclass Second:\n    @pytest.fixture\n    def fx_b(self): return 'B'\nfirst = First()\nsecond = Second()\n",
    )
    .unwrap();
    fs::write(
        dp_site.join("dual_ep-0.1.0.dist-info/entry_points.txt"),
        "[pytest11]\nmy_a = plugs:first\nmy_b = plugs:second\n",
    )
    .unwrap();
    dp.write(
        "tests/test_dual.py",
        "def test_dual(fx_a, fx_b):\n    assert (fx_a, fx_b) == ('A', 'B')\n",
    );
    let dp_out = dp.run_with_env(
        &["--cold", "-n", "1", "--llm", "--python", &dp.python],
        &[("PYTHONPATH", dp_site.to_str().unwrap())],
    );
    assert!(
        dp_out.status.success(),
        "both entry points from plugs.py must load: stdout={} stderr={}",
        String::from_utf8_lossy(&dp_out.stdout),
        String::from_utf8_lossy(&dp_out.stderr)
    );

    // 5. `--dist=loadscope` pins the whole class when one method requests a session fixture.
    let ls = TempRepo::new("loadscope_sess_pin");
    ls.write(
        "conftest.py",
        "import pytest\n@pytest.fixture(scope='session')\ndef sess_fx(): return 7\n",
    );
    ls.write(
        "tests/test_cls.py",
        r#"
import pathlib, time

class TestScoped:
    @classmethod
    def setup_class(cls):
        with pathlib.Path("setup_count.txt").open("a", encoding="utf-8") as fh:
            fh.write("1\n")

    def test_with_sess(self, sess_fx):
        time.sleep(0.03)
        assert sess_fx == 7

    def test_plain(self):
        time.sleep(0.03)
        assert True

def test_other():
    assert True
"#,
    );
    let ls_out = ls.run(&[
        "--cold",
        "-n",
        "2",
        "--dist=loadscope",
        "--backend",
        "fork",
        "--llm",
        "--python",
        &ls.python,
    ]);
    assert!(
        ls_out.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&ls_out.stdout),
        String::from_utf8_lossy(&ls_out.stderr)
    );
    let count = fs::read_to_string(ls.path.join("setup_count.txt"))
        .unwrap()
        .lines()
        .count();
    assert_eq!(
        count, 1,
        "loadscope must pin whole class when one method requests a session fixture (setup_class ran {count} times)"
    );
}
