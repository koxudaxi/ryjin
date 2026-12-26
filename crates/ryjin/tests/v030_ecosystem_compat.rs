//! Integration tests for `time-machine` process isolation, `.dist-info/entry_points.txt`
//! `[pytest11]` plugin discovery with denylist filtering, `worker_id` / `testrun_uid`
//! compatibility under `-W error`, `pytest_django` routing, and native CLI flag parity.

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
    stop_daemon: bool,
}

impl TempRepo {
    fn new(prefix: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("ryjin_eco_{prefix}_{}_{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        let python = std::env::var("RYJIN_TEST_PYTHON")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                let dcg_py = Path::new("/Users/koudai/dcg-remote/bench/.venv/bin/python");
                if dcg_py.exists() && Command::new(dcg_py).arg("--version").output().is_ok() {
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

    fn run_with_env(&self, args: &[&str], extra_env: &[(&str, &str)]) -> std::process::Output {
        let mut cmd = Command::new(Self::bin());
        cmd.arg("--root")
            .arg(&self.path)
            .args(args)
            .stdin(Stdio::null());
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.output().expect("failed to run ryjin")
    }

    fn run(&self, args: &[&str]) -> std::process::Output {
        self.run_with_env(args, &[])
    }

    fn has_module(&self, mod_name: &str) -> bool {
        Command::new(&self.python)
            .args([
                "-c",
                &format!(
                    "import importlib.util, sys; sys.exit(0 if importlib.util.find_spec({mod_name:?}) else 1)"
                ),
            ])
            .status()
            .is_ok_and(|s| s.success())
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

fn parse_summary(bytes: &[u8]) -> Value {
    String::from_utf8_lossy(bytes)
        .lines()
        .filter_map(|ln| serde_json::from_str::<Value>(ln).ok())
        .find(|v| v["t"] == "summary")
        .unwrap_or_else(|| {
            panic!(
                "missing summary JSONL line in:\n{}",
                String::from_utf8_lossy(bytes)
            )
        })
}

#[test]
fn time_machine_real_and_simulated_subinterp_isolation() {
    let mut sim = TempRepo::new("tm_sim");
    sim.stop_daemon = true;
    // Inject `_time_machine` dynamically during collection so static AST scanning does not
    // preempt sub-interpreter boot, verifying the post-collection runtime guard and daemon retention.
    sim.write(
        "tests/test_dyn_tm.py",
        r#"
import sys, types
sys.modules["_time" + "_machine"] = types.ModuleType("_time" + "_machine")

def test_a():
    assert True

def test_b():
    assert True
"#,
    );
    let sim_out1 = sim.run(&[
        "-p",
        "no:time_machine",
        "-n",
        "2",
        "--llm",
        "--python",
        &sim.python,
    ]);
    assert!(
        sim_out1.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&sim_out1.stdout),
        String::from_utf8_lossy(&sim_out1.stderr),
    );
    let sum1 = parse_summary(&sim_out1.stdout);
    assert_eq!(sum1["passed"].as_u64(), Some(2));
    assert_ne!(
        sum1["backend"].as_str(),
        Some("pep734-subinterp"),
        "dynamic _time_machine import must never execute on pep734-subinterp: {sum1}"
    );

    let sim_out2 = sim.run(&[
        "-p",
        "no:time_machine",
        "-n",
        "2",
        "--llm",
        "--python",
        &sim.python,
    ]);
    assert!(
        sim_out2.status.success(),
        "daemon must stay alive after retaining unclosed sub-interpreter: stderr={}",
        String::from_utf8_lossy(&sim_out2.stderr),
    );
    assert_eq!(parse_summary(&sim_out2.stdout)["passed"].as_u64(), Some(2));

    let real = TempRepo::new("tm_real");
    if !real.has_module("time_machine") {
        return;
    }
    let real_epoch = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    real.write(
        "tests/test_tm_ny.py",
        &format!(
            r#"
import datetime as dt
import os, time
from zoneinfo import ZoneInfo
import pytest
import time_machine

REAL_EPOCH = {real_epoch:.1}
ORIG_TZ = os.environ.get("TZ")

@time_machine.travel(dt.datetime(2020, 1, 2, 12, 0, tzinfo=ZoneInfo("America/New_York")), tick=False)
def test_decorator_ny():
    now = dt.datetime.now(dt.timezone.utc)
    assert now.year == 2020 and now.month == 1 and now.day == 2
    assert abs(time_machine.escape_hatch.time.time() - REAL_EPOCH) < 120.0
    time.sleep(0.05)
    assert dt.datetime.now(dt.timezone.utc).year == 2020

def test_after_decorator_clock_is_restored():
    assert abs(time.time() - REAL_EPOCH) < 120.0
    assert os.environ.get("TZ") == ORIG_TZ

@pytest.mark.time_machine(dt.datetime(2021, 6, 15, 9, 30, tzinfo=ZoneInfo("Asia/Tokyo")), tick=False)
@pytest.mark.parametrize("delta", [0, 1, 2])
def test_marker_with_parametrize(delta):
    assert dt.datetime.now(dt.timezone.utc).year == 2021
    assert delta in (0, 1, 2)
"#
        ),
    );
    real.write(
        "tests/test_tm_tokyo.py",
        &format!(
            r#"
import datetime as dt
import os, time
from zoneinfo import ZoneInfo

REAL_EPOCH = {real_epoch:.1}
ORIG_TZ = os.environ.get("TZ")

def test_fixture_travel(time_machine):
    time_machine.move_to(dt.datetime(2019, 11, 5, 8, 0, tzinfo=ZoneInfo("Asia/Tokyo")), tick=False)
    time.sleep(0.05)
    assert dt.datetime.now(dt.timezone.utc).year == 2019

def test_after_fixture_clock_is_restored():
    assert abs(time.time() - REAL_EPOCH) < 120.0
    assert os.environ.get("TZ") == ORIG_TZ
"#
        ),
    );
    let out = real.run(&["--cold", "-n", "2", "--llm", "--python", &real.python]);
    assert!(
        out.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let sum = parse_summary(&out.stdout);
    assert_eq!(sum["passed"].as_u64(), Some(7));
    assert_eq!(sum["failed"].as_u64(), Some(0));
    assert_ne!(
        sum["backend"].as_str(),
        Some("pep734-subinterp"),
        "time-machine suite must route to process-isolated workers: {sum}"
    );
}

#[test]
fn dist_info_pytest11_discovery_denylist_and_explicit_plugin_flags() {
    let repo = TempRepo::new("pytest11_scan");
    let site_dir = repo.path.join("fake_site");
    fs::create_dir_all(site_dir.join("custom_plug-0.1.0.dist-info")).unwrap();
    fs::create_dir_all(site_dir.join("sugar-0.1.0.dist-info")).unwrap();
    fs::write(
        site_dir.join("custom_plug.py"),
        r#"
import pytest

@pytest.fixture
def discovered_magic():
    return "from-entry-point"
"#,
    )
    .unwrap();
    fs::write(
        site_dir.join("custom_plug-0.1.0.dist-info/entry_points.txt"),
        "[pytest11]\ncustom_plug = custom_plug\n",
    )
    .unwrap();
    fs::write(
        site_dir.join("sugar_mod.py"),
        "raise RuntimeError('denylisted sugar plugin must not load')\n",
    )
    .unwrap();
    fs::write(
        site_dir.join("sugar-0.1.0.dist-info/entry_points.txt"),
        "[pytest11]\nsugar = sugar_mod\n",
    )
    .unwrap();
    repo.write(
        "extra_local_plug.py",
        r#"
import pytest

@pytest.fixture
def explicit_magic():
    return "from-cli-p"
"#,
    );
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"demo\"\nversion = \"0.0.0\"\n",
    );
    repo.write(
        "tests/test_plugins.py",
        r#"
def test_auto_discovered(discovered_magic, explicit_magic):
    assert discovered_magic == "from-entry-point"
    assert explicit_magic == "from-cli-p"
"#,
    );
    let site_str = site_dir.to_string_lossy().into_owned();
    let out = repo.run_with_env(
        &[
            "--cold",
            "-n",
            "1",
            "-p",
            "extra_local_plug",
            "--llm",
            "--python",
            &repo.python,
        ],
        &[("PYTHONPATH", &site_str)],
    );
    assert!(
        out.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert_eq!(parse_summary(&out.stdout)["passed"].as_u64(), Some(1));

    // `-p no:custom_plug` disables the auto-discovered plugin.
    let dis = repo.run_with_env(
        &[
            "--cold",
            "-n",
            "1",
            "-p",
            "no:custom_plug",
            "-p",
            "extra_local_plug",
            "--llm",
            "--python",
            &repo.python,
        ],
        &[("PYTHONPATH", &site_str)],
    );
    assert!(!dis.status.success());
    assert!(
        String::from_utf8_lossy(&dis.stdout).contains("discovered_magic"),
        "expected missing fixture error when custom_plug disabled: {}",
        String::from_utf8_lossy(&dis.stdout),
    );
}

#[test]
fn xdist_compat_fixtures_under_w_error_and_pytest_django_routing() {
    let mut repo = TempRepo::new("xdist_compat");
    repo.stop_daemon = true;
    repo.write(
        "tests/test_w1.py",
        r#"
import json, os, pathlib, re, time

def test_worker_info_1(worker_id, testrun_uid):
    time.sleep(0.05)
    assert re.fullmatch(r"[0-9a-f]{32}", testrun_uid)
    out = pathlib.Path("seen_workers.jsonl")
    with out.open("a", encoding="utf-8") as fh:
        fh.write(json.dumps({
            "wid": worker_id,
            "uid": testrun_uid,
            "env_wid": os.environ.get("PYTEST_XDIST_WORKER"),
            "env_cnt": os.environ.get("PYTEST_XDIST_WORKER_COUNT"),
        }) + "\n")
"#,
    );
    repo.write(
        "tests/test_w2.py",
        r#"
import json, os, pathlib, re, time

def test_worker_info_2(worker_id, testrun_uid):
    time.sleep(0.05)
    assert re.fullmatch(r"[0-9a-f]{32}", testrun_uid)
    out = pathlib.Path("seen_workers.jsonl")
    with out.open("a", encoding="utf-8") as fh:
        fh.write(json.dumps({
            "wid": worker_id,
            "uid": testrun_uid,
            "env_wid": os.environ.get("PYTEST_XDIST_WORKER"),
            "env_cnt": os.environ.get("PYTEST_XDIST_WORKER_COUNT"),
        }) + "\n")
"#,
    );

    // `-n 1` yields `master` with zero warnings under `-W error`.
    let out1 = repo.run(&[
        "--cold",
        "-n",
        "1",
        "-W",
        "error",
        "--llm",
        "--python",
        &repo.python,
    ]);
    assert!(
        out1.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out1.stdout),
        String::from_utf8_lossy(&out1.stderr),
    );
    let rows1: Vec<Value> = fs::read_to_string(repo.path.join("seen_workers.jsonl"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(rows1.iter().all(|r| r["wid"] == "master"));

    // `-n 2` across spawn backend yields distinct workers (`gw0`, `gw1`), env vars, and shared `testrun_uid`.
    let _ = fs::remove_file(repo.path.join("seen_workers.jsonl"));
    let out2 = repo.run(&[
        "--backend",
        "spawn",
        "-n",
        "2",
        "-W",
        "error",
        "--llm",
        "--python",
        &repo.python,
    ]);
    assert!(
        out2.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out2.stdout),
        String::from_utf8_lossy(&out2.stderr),
    );
    let rows2: Vec<Value> = fs::read_to_string(repo.path.join("seen_workers.jsonl"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let uids2: BTreeSet<String> = rows2
        .iter()
        .map(|r| r["uid"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        uids2.len(),
        1,
        "expected shared testrun_uid across workers: {rows2:?}"
    );
    let wids2: BTreeSet<String> = rows2
        .iter()
        .map(|r| r["wid"].as_str().unwrap().to_string())
        .collect();
    assert!(wids2.is_subset(&BTreeSet::from(["gw0".to_string(), "gw1".to_string()])));
    assert!(
        rows2
            .iter()
            .all(|r| r["env_wid"] == r["wid"] && r["env_cnt"] == "2")
    );

    // Second run generates a fresh `testrun_uid`.
    let _ = fs::remove_file(repo.path.join("seen_workers.jsonl"));
    let out3 = repo.run(&[
        "--backend",
        "spawn",
        "-n",
        "2",
        "-W",
        "error",
        "--llm",
        "--python",
        &repo.python,
    ]);
    assert!(out3.status.success());
    let rows3: Vec<Value> = fs::read_to_string(repo.path.join("seen_workers.jsonl"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let uids3: BTreeSet<String> = rows3
        .iter()
        .map(|r| r["uid"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(uids3.len(), 1);
    assert_ne!(
        uids2, uids3,
        "subsequent run must produce a fresh testrun_uid"
    );

    // Simulated `pytest_django` entry point forces process-isolated workers.
    let dj_site = repo.path.join("dj_site");
    fs::create_dir_all(dj_site.join("pytest_django-4.0.0.dist-info")).unwrap();
    fs::write(dj_site.join("pytest_django.py"), "# stub\n").unwrap();
    fs::write(
        dj_site.join("pytest_django-4.0.0.dist-info/entry_points.txt"),
        "[pytest11]\ndjango = pytest_django\n",
    )
    .unwrap();
    let _ = fs::remove_file(repo.path.join("seen_workers.jsonl"));
    let dj_out = repo.run_with_env(
        &[
            "--cold",
            "-n",
            "2",
            "-W",
            "error",
            "--llm",
            "--python",
            &repo.python,
        ],
        &[("PYTHONPATH", dj_site.to_str().unwrap())],
    );
    assert!(
        dj_out.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&dj_out.stdout),
        String::from_utf8_lossy(&dj_out.stderr),
    );
    let dj_sum = parse_summary(&dj_out.stdout);
    assert_ne!(dj_sum["backend"].as_str(), Some("pep734-subinterp"));
}

#[test]
fn new_cli_flags_stay_native_end_to_end() {
    let repo = TempRepo::new("cli_flags_e2e");
    repo.write("custom_pytest.ini", "[pytest]\npython_files = check_*.py\n");
    repo.write("pkg/__init__.py", "");
    repo.write(
        "pkg/mod.py",
        "def fn_a():\n    return 1\n\ndef fn_b():\n    return 2\n",
    );
    repo.write(
        "tests/a/test_dup.py",
        "import pytest\nimport warnings\nfrom pkg.mod import fn_a\n\ndef test_dup_ok(tmp_path):\n    warnings.warn('ignore me', UserWarning)\n    assert fn_a() == 1 and tmp_path.is_dir()\n\n@pytest.mark.parametrize('v', [1, 2])\ndef test_param(v):\n    assert v == 1\n",
    );
    repo.write(
        "tests/b/test_dup.py",
        "from pkg.mod import fn_b\n\ndef test_dup_b():\n    assert fn_b() == 2\n",
    );
    repo.write(
        "tests/test_skip_glob.py",
        "def test_should_be_ignored():\n    assert False\n",
    );
    repo.write(
        "checks/check_ini.py",
        "def test_from_custom_ini():\n    assert True\n",
    );

    let custom_bt = repo.path.join("my_bt");
    let out = repo.run(&[
        "--cold",
        "-n",
        "2",
        "--disable-warnings",
        "--import-mode=importlib",
        "--ignore-glob=*skip_glob.py",
        "--deselect=tests/a/test_dup.py::test_param[2]",
        "--basetemp",
        custom_bt.to_str().unwrap(),
        "--dist=loadfile",
        "--cov",
        "--cov-report=json:cov1.json",
        "--llm",
        "--python",
        &repo.python,
        "tests",
    ]);
    assert!(
        out.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert_eq!(parse_summary(&out.stdout)["passed"].as_u64(), Some(3));
    assert!(custom_bt.exists(), "custom --basetemp must be created");

    // `-c custom_pytest.ini` discovers `checks/check_ini.py`.
    let ini_out = repo.run(&[
        "--cold",
        "-n",
        "1",
        "-c",
        "custom_pytest.ini",
        "--dist=no",
        "--llm",
        "--python",
        &repo.python,
        "checks",
    ]);
    assert!(
        ini_out.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&ini_out.stdout),
        String::from_utf8_lossy(&ini_out.stderr),
    );
    assert_eq!(parse_summary(&ini_out.stdout)["passed"].as_u64(), Some(1));

    // `--cov-append` merges hits across separate runs.
    let cov_a = repo.run(&[
        "--cold",
        "-n",
        "1",
        "--cov",
        "--cov-report=json:cov_append.json",
        "--llm",
        "--python",
        &repo.python,
        "tests/a/test_dup.py::test_dup_ok",
    ]);
    assert!(cov_a.status.success());
    let cov_b = repo.run(&[
        "--cold",
        "-n",
        "1",
        "--cov",
        "--cov-append",
        "--cov-report=json:cov_append.json",
        "--llm",
        "--python",
        &repo.python,
        "tests/b/test_dup.py::test_dup_b",
    ]);
    assert!(cov_b.status.success());
    let merged_cov: Value =
        serde_json::from_str(&fs::read_to_string(repo.path.join("cov_append.json")).unwrap())
            .unwrap();
    let lines = merged_cov["files"]["pkg/mod.py"]["executed_lines"]
        .as_array()
        .unwrap();
    assert!(
        lines.iter().any(|l| l.as_u64() == Some(2)) && lines.iter().any(|l| l.as_u64() == Some(5)),
        "expected both fn_a and fn_b lines merged by --cov-append: {merged_cov}"
    );

    // `--no-cov-on-fail` suppresses coverage report output when a test fails.
    repo.write("tests/test_fail.py", "def test_boom():\n    assert False\n");
    let no_cov = repo.run(&[
        "--cold",
        "-n",
        "1",
        "--cov",
        "--no-cov-on-fail",
        "--cov-report=json:should_not_exist.json",
        "--llm",
        "--python",
        &repo.python,
        "tests/test_fail.py",
    ]);
    assert!(!no_cov.status.success());
    assert!(
        !repo.path.join("should_not_exist.json").exists(),
        "--no-cov-on-fail must suppress coverage report emission"
    );
}

#[test]
fn basetemp_root_is_rejected_without_deleting_existing_files() {
    let repo = TempRepo::new("basetemp_guard");
    repo.write("gw0/sentinel.txt", "keep-me");
    repo.write("tests/test_ok.py", "def test_ok():\n    assert True\n");
    let out = repo.run(&[
        "--cold",
        "-n",
        "1",
        "--basetemp=.",
        "--python",
        &repo.python,
    ]);
    assert!(!out.status.success(), "expected --basetemp=. to fail");
    assert_eq!(
        fs::read_to_string(repo.path.join("gw0/sentinel.txt")).unwrap(),
        "keep-me"
    );
}

#[test]
fn effective_python_files_ignore_glob_and_explicit_hazard_audit() {
    let repo = TempRepo::new("pyfiles_glob_hazard");
    repo.write("other.ini", "[pytest]\npython_files = check_*.py\n");
    repo.write("tests/check_a.py", "def test_a():\n    assert False\n");
    repo.write("tests/test_b.py", "def test_b():\n    assert True\n");

    let k_out = repo.run(&[
        "--cold",
        "-n",
        "1",
        "-c",
        "other.ini",
        "-k",
        "test_a",
        "--llm",
        "--python",
        &repo.python,
    ]);
    assert!(
        !k_out.status.success(),
        "expected failing check_a.py to run"
    );
    assert_eq!(parse_summary(&k_out.stdout)["failed"].as_u64(), Some(1));

    let aff_out = repo.run(&[
        "--cold",
        "-n",
        "1",
        "-c",
        "other.ini",
        "--affected",
        "tests/check_a.py",
        "--llm",
        "--python",
        &repo.python,
    ]);
    assert!(!aff_out.status.success(), "affected check_a.py must fail");
    assert_eq!(parse_summary(&aff_out.stdout)["failed"].as_u64(), Some(1));

    // Python `fnmatch`: `tests/**/test_bad.py` does NOT ignore `tests/test_bad.py`.
    let g_repo = TempRepo::new("fnmatch_ignore_glob");
    g_repo.write(
        "tests/test_bad.py",
        "def test_special():\n    assert False\n",
    );
    g_repo.write("tests/test_ok.py", "def test_ok():\n    assert True\n");
    let g_out = g_repo.run(&[
        "--cold",
        "-n",
        "1",
        "--ignore-glob=tests/**/test_bad.py",
        "-k",
        "special",
        "--llm",
        "--python",
        &g_repo.python,
    ]);
    assert!(
        !g_out.status.success(),
        "tests/**/test_bad.py must not match tests/test_bad.py"
    );
    assert_eq!(parse_summary(&g_out.stdout)["failed"].as_u64(), Some(1));

    // Explicit file outside `python_files` still receives process-global hazard audit.
    let h_repo = TempRepo::new("explicit_hazard");
    h_repo.write(
        "pyproject.toml",
        "[tool.pytest.ini_options]\npython_files = [\"other*.py\"]\n",
    );
    h_repo.write(
        "test_env.py",
        "def test_env(monkeypatch):\n    monkeypatch.setenv('RYJIN_EXPLICIT_TEST', '1')\n    assert True\n",
    );
    let h_out = h_repo.run(&[
        "--cold",
        "-n",
        "2",
        "--llm",
        "--python",
        &h_repo.python,
        "test_env.py",
    ]);
    assert!(
        h_out.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&h_out.stdout),
        String::from_utf8_lossy(&h_out.stderr),
    );
    let h_sum = parse_summary(&h_out.stdout);
    assert_ne!(
        h_sum["backend"].as_str(),
        Some("pep734-subinterp"),
        "expected process isolation for explicit test_env.py: {h_sum}"
    );
}

#[test]
fn coverage_config_errors_multiline_source_and_testpaths_scope() {
    let repo = TempRepo::new("cov_cfg_scope");
    repo.write("pkg/__init__.py", "");
    repo.write("pkg/used.py", "def add(a, b):\n    return a + b\n");
    repo.write("other.py", "def unused():\n    return 99\n");
    repo.write(
        "tests/test_used.py",
        "def test_add():\n    from pkg.used import add\n    assert add(1, 2) == 3\n",
    );

    // Missing `--cov-config` must fail instead of silently disabling fail_under/source.
    let missing = repo.run(&[
        "--cold",
        "-n",
        "1",
        "--cov",
        "--cov-config=nosuch.ini",
        "--python",
        &repo.python,
    ]);
    assert!(!missing.status.success());

    // Multiline INI `source =` restricts coverage to `pkg`.
    repo.write(
        "cov_multi.ini",
        "[run]\nsource =\n    pkg\n[report]\nfail_under = 100\n",
    );
    let multi = repo.run(&[
        "--cold",
        "-n",
        "1",
        "--cov",
        "--cov-config=cov_multi.ini",
        "--cov-report=json:cov_multi.json",
        "--llm",
        "--python",
        &repo.python,
    ]);
    assert!(
        multi.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&multi.stdout),
        String::from_utf8_lossy(&multi.stderr),
    );
    assert_eq!(
        parse_summary(&multi.stdout)["cov_pct"].as_f64(),
        Some(100.0)
    );
    let multi_json: Value =
        serde_json::from_str(&fs::read_to_string(repo.path.join("cov_multi.json")).unwrap())
            .unwrap();
    assert!(multi_json["files"].get("pkg/used.py").is_some());
    assert!(multi_json["files"].get("other.py").is_none());

    // Config-only `fail_under` prints the configured threshold on failure.
    repo.write(
        "cov_fail.ini",
        "[run]\nsource =\n    pkg\n    other.py\n[report]\nfail_under = 95\n",
    );
    let fail_cfg = repo.run(&[
        "--cold",
        "-n",
        "1",
        "--cov",
        "--cov-config=cov_fail.ini",
        "--python",
        &repo.python,
    ]);
    assert_eq!(fail_cfg.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&fail_cfg.stderr).contains("95.0%"),
        "expected effective fail_under threshold in stderr: {}",
        String::from_utf8_lossy(&fail_cfg.stderr)
    );

    // Broad `python_files = *.py` with `testpaths = tests` still tracks `app.py` for coverage and `--expect-red`.
    let tp = TempRepo::new("cov_testpaths");
    tp.write(
        "pyproject.toml",
        "[tool.pytest.ini_options]\npython_files = [\"*.py\"]\ntestpaths = [\"tests\"]\n",
    );
    tp.write("app.py", "def compute(x):\n    return x + 1\n");
    tp.write(
        "tests/case.py",
        "from app import compute\ndef test_compute():\n    assert compute(1) == 999\n",
    );
    let red_out = tp.run(&[
        "--cold",
        "-n",
        "1",
        "--expect-red",
        "--llm",
        "--python",
        &tp.python,
    ]);
    assert!(
        red_out.status.success(),
        "expected valid_red when app.py is exercised: stdout={} stderr={}",
        String::from_utf8_lossy(&red_out.stdout),
        String::from_utf8_lossy(&red_out.stderr),
    );
    assert_eq!(
        parse_summary(&red_out.stdout)["red_status"].as_str(),
        Some("valid_red")
    );
    tp.write(
        "tests/case.py",
        "from app import compute\ndef test_compute():\n    assert compute(1) == 2\n",
    );
    let cov_out = tp.run(&[
        "--cold",
        "-n",
        "1",
        "--cov",
        "--cov-report=json:cov_tp.json",
        "--llm",
        "--python",
        &tp.python,
    ]);
    assert!(cov_out.status.success());
    let cov_json: Value =
        serde_json::from_str(&fs::read_to_string(tp.path.join("cov_tp.json")).unwrap()).unwrap();
    assert!(
        cov_json["files"].get("app.py").is_some(),
        "expected app.py in coverage files: {cov_json}"
    );
    assert!(
        cov_json["files"].get("tests/case.py").is_none(),
        "expected collected test file tests/case.py excluded from coverage: {cov_json}"
    );
}

#[test]
fn plugin_identity_autoload_opt_out_hypothesis_terminal_and_cacheprovider() {
    let repo = TempRepo::new("plugin_regressions");
    repo.write("tests/test_plain.py", "def test_ok():\n    assert True\n");

    // `-p no:terminal` succeeds without `-q` error.
    let no_term = repo.run(&[
        "--cold",
        "-n",
        "1",
        "-p",
        "no:terminal",
        "--llm",
        "--python",
        &repo.python,
    ]);
    assert!(
        no_term.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&no_term.stdout),
        String::from_utf8_lossy(&no_term.stderr),
    );

    // `-p no:cacheprovider` must not create `.pytest_cache` on failing or passing runs.
    let cp_repo = TempRepo::new("no_cacheprovider");
    cp_repo.write("tests/test_fail.py", "def test_fail():\n    assert False\n");
    let no_cp_fail = cp_repo.run(&[
        "--cold",
        "-n",
        "1",
        "-p",
        "no:cacheprovider",
        "--llm",
        "--python",
        &cp_repo.python,
    ]);
    assert!(!no_cp_fail.status.success());
    assert!(
        !cp_repo.path.join(".pytest_cache").exists(),
        "-p no:cacheprovider must not create .pytest_cache on failure"
    );
    cp_repo.write("tests/test_fail.py", "def test_ok():\n    assert True\n");
    let no_cp_pass = cp_repo.run(&[
        "--cold",
        "-n",
        "1",
        "-p",
        "no:cacheprovider",
        "--llm",
        "--python",
        &cp_repo.python,
    ]);
    assert!(no_cp_pass.status.success());
    assert!(
        !cp_repo.path.join(".pytest_cache").exists(),
        "-p no:cacheprovider must not create .pytest_cache on pass"
    );

    // Caller `PYTEST_DISABLE_PLUGIN_AUTOLOAD=1` suppresses automatic `[pytest11]` loading.
    let site_dir = repo.path.join("auto_site");
    fs::create_dir_all(site_dir.join("boom_plug-0.1.0.dist-info")).unwrap();
    fs::write(
        site_dir.join("boom_plug.py"),
        "raise RuntimeError('should not autoload')\n",
    )
    .unwrap();
    fs::write(
        site_dir.join("boom_plug-0.1.0.dist-info/entry_points.txt"),
        "[pytest11]\nboom_plug = boom_plug\n",
    )
    .unwrap();
    let no_auto = repo.run_with_env(
        &["--cold", "-n", "1", "--llm", "--python", &repo.python],
        &[
            ("PYTHONPATH", site_dir.to_str().unwrap()),
            ("PYTEST_DISABLE_PLUGIN_AUTOLOAD", "1"),
        ],
    );
    assert!(
        no_auto.status.success(),
        "PYTEST_DISABLE_PLUGIN_AUTOLOAD=1 must block autoload: stdout={} stderr={}",
        String::from_utf8_lossy(&no_auto.stdout),
        String::from_utf8_lossy(&no_auto.stderr),
    );

    // Empty `pytest.ini` stops `addopts` discovery before `pyproject.toml`.
    let ini_repo = TempRepo::new("empty_pytest_ini");
    ini_repo.write("pytest.ini", "");
    ini_repo.write(
        "pyproject.toml",
        "[tool.pytest.ini_options]\naddopts = \"-p missing_ryjin_plugin\"\n",
    );
    ini_repo.write("tests/test_ok.py", "def test_ok():\n    assert True\n");
    let ini_out = ini_repo.run(&["--cold", "-n", "1", "--llm", "--python", &ini_repo.python]);
    assert!(
        ini_out.status.success(),
        "empty pytest.ini must stop pyproject addopts discovery: stdout={} stderr={}",
        String::from_utf8_lossy(&ini_out.stdout),
        String::from_utf8_lossy(&ini_out.stderr),
    );

    // Optional checks when AnyIO / Hypothesis are installed in the test interpreter.
    let probe = Command::new(&repo.python)
        .args(["-c", "import importlib.util as u; print(int(u.find_spec('anyio') is not None), int(u.find_spec('hypothesis') is not None))"])
        .output()
        .unwrap();
    let flags = String::from_utf8_lossy(&probe.stdout);
    let mut parts = flags.split_whitespace();
    let has_anyio = parts.next() == Some("1");
    let has_hyp = parts.next() == Some("1");

    if has_anyio {
        let a_repo = TempRepo::new("anyio_alias");
        a_repo.write(
            "tests/test_anyio.py",
            "def test_hasplugin(pytestconfig):\n    assert pytestconfig.pluginmanager.hasplugin('anyio')\n",
        );
        let a_out = a_repo.run(&[
            "--cold",
            "-n",
            "1",
            "-p",
            "anyio",
            "--llm",
            "--python",
            &a_repo.python,
        ]);
        assert!(
            a_out.status.success(),
            "-p anyio must not double-register: stdout={} stderr={}",
            String::from_utf8_lossy(&a_out.stdout),
            String::from_utf8_lossy(&a_out.stderr),
        );
    }
    if has_hyp {
        let hyp_repo = TempRepo::new("hyp_running_flag");
        hyp_repo.write(
            "tests/test_hyp_flag.py",
            "import hypothesis.core\n\ndef test_flag():\n    assert hypothesis.core.running_under_pytest is True\n",
        );
        let h_out = hyp_repo.run(&["--cold", "-n", "1", "--llm", "--python", &hyp_repo.python]);
        assert!(
            h_out.status.success(),
            "hypothesis.core.running_under_pytest must be True: stdout={} stderr={}",
            String::from_utf8_lossy(&h_out.stdout),
            String::from_utf8_lossy(&h_out.stderr),
        );
    }
}

#[test]
fn workspace_explicit_config_keeps_member_relative_nodeids_and_lf() {
    let repo = TempRepo::new("ws_cfg_nodeids");
    repo.write(
        "pyproject.toml",
        "[tool.uv.workspace]\nmembers = [\"packages/*\"]\n",
    );
    repo.write("custom.ini", "[pytest]\npython_files = test_*.py\n");
    repo.write(
        "packages/alpha/pyproject.toml",
        "[project]\nname = \"alpha\"\nversion = \"0.1.0\"\n",
    );
    repo.write(
        "packages/alpha/test_alpha.py",
        "def test_a():\n    assert False\n\ndef test_b():\n    assert True\n",
    );
    let out1 = repo.run(&[
        "--cold",
        "-n",
        "1",
        "-c",
        "custom.ini",
        "--llm",
        "--python",
        &repo.python,
    ]);
    assert!(!out1.status.success());
    let s1 = String::from_utf8_lossy(&out1.stdout);
    assert!(
        s1.contains("packages/alpha/test_alpha.py::test_a")
            && !s1.contains("packages/alpha/packages/alpha/"),
        "expected single-prefixed workspace node ID: {s1}"
    );
    let out2 = repo.run(&[
        "--cold",
        "-n",
        "1",
        "-c",
        "custom.ini",
        "--lf",
        "--lfnf=none",
        "--llm",
        "--python",
        &repo.python,
    ]);
    assert!(!out2.status.success());
    assert_eq!(parse_summary(&out2.stdout)["failed"].as_u64(), Some(1));
}

#[test]
fn user_worker_id_override_pins_and_loadscope_keeps_parametrize_together() {
    let repo = TempRepo::new("user_wid_pin");
    repo.write(
        "conftest.py",
        r#"
import os, pathlib, pytest

@pytest.fixture(scope="session")
def worker_id():
    with pathlib.Path("custom_wid_pids.txt").open("a", encoding="utf-8") as fh:
        fh.write(f"{os.getpid()}\n")
    return "custom-wid"
"#,
    );
    repo.write(
        "tests/test_a.py",
        "import time\ndef test_a(worker_id):\n    time.sleep(0.03)\n    assert worker_id == 'custom-wid'\n",
    );
    repo.write(
        "tests/test_b.py",
        "import time\ndef test_b(worker_id):\n    time.sleep(0.03)\n    assert worker_id == 'custom-wid'\n",
    );
    repo.write("tests/test_c.py", "def test_c():\n    assert True\n");
    repo.write("tests/test_d.py", "def test_d():\n    assert True\n");
    let pin_out = repo.run(&[
        "--cold",
        "-n",
        "2",
        "--backend",
        "fork",
        "--llm",
        "--python",
        &repo.python,
    ]);
    assert!(
        pin_out.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&pin_out.stdout),
        String::from_utf8_lossy(&pin_out.stderr),
    );
    let pids: BTreeSet<String> = fs::read_to_string(repo.path.join("custom_wid_pids.txt"))
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        pids.len(),
        1,
        "expected custom non-autouse session worker_id fixture pinned to one worker, got {pids:?}"
    );

    let ls = TempRepo::new("loadscope_param");
    ls.write(
        "tests/test_big.py",
        r#"
import os, pathlib, pytest

PID_LOG = pathlib.Path("ls_pids.txt")

@pytest.mark.parametrize("i", range(6000))
def test_many(i):
    if i % 500 == 0:
        with PID_LOG.open("a", encoding="utf-8") as fh:
            fh.write(f"{os.getpid()}\n")
    assert i >= 0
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
        String::from_utf8_lossy(&ls_out.stderr),
    );
    assert_eq!(parse_summary(&ls_out.stdout)["passed"].as_u64(), Some(6000));
    let ls_pids: BTreeSet<String> = fs::read_to_string(ls.path.join("ls_pids.txt"))
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        ls_pids.len(),
        1,
        "expected --dist=loadscope to keep one parametrized function on a single worker, got {ls_pids:?}"
    );
}
