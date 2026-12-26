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
