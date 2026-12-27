#![cfg(unix)]
//! Integration tests for active in-flight hang diagnostics on `--timeout` and external
//! `SIGTERM`, plus PID-tagged temporary directory cleanup and dead-PID sweeping.

use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempRepo {
    path: PathBuf,
    python: String,
}

impl TempRepo {
    fn new(prefix: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "ryjin_hang_diag_{prefix}_{}_{id}",
            std::process::id()
        ));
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
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ryjin"));
        cmd.arg("--root").arg(&self.path).args(args);
        cmd.current_dir(&self.path);
        cmd.env_remove("PYTEST_ADDOPTS");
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

struct DirCleanupGuard(Vec<PathBuf>);

impl Drop for DirCleanupGuard {
    fn drop(&mut self) {
        for p in &self.0 {
            let _ = fs::remove_dir_all(p);
        }
    }
}

fn parse_jsonl(bytes: &[u8]) -> Vec<Value> {
    String::from_utf8_lossy(bytes)
        .lines()
        .filter(|l| l.trim_start().starts_with('{'))
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .collect()
}

fn find_tempdirs_for_pid(pid: u32) -> Vec<PathBuf> {
    let prefixes = [
        format!("ryjin_run_{pid}_"),
        format!("ryjin_sz_{pid}_"),
        format!("ryjin_cold_{pid}_"),
        format!("ryjin_spawn_{pid}_"),
        format!("ryjin_spool_{pid}_"),
    ];
    let mut found = Vec::new();
    if let Ok(rd) = fs::read_dir(std::env::temp_dir()) {
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if prefixes.iter().any(|p| name.starts_with(p)) {
                found.push(entry.path());
            }
        }
    }
    found
}

fn set_dir_mtime_past(python: &str, dirs: &[&Path], age_secs: u64) {
    let mut cmd = Command::new(python);
    cmd.arg("-c").arg(
        "import os, sys, time\nage = float(sys.argv[1])\nts = time.time() - age\nfor p in sys.argv[2:]:\n    os.utime(p, (ts, ts))\n",
    );
    cmd.arg(age_secs.to_string());
    for d in dirs {
        cmd.arg(d);
    }
    let st = cmd.status().unwrap();
    assert!(st.success(), "failed to backdate mtime on test dirs");
}

#[test]
fn timeout_reports_exact_hung_node_id_junit_and_cleans_tempdirs() {
    let repo = TempRepo::new("timeout_fork");
    repo.write(
        "tests/test_fast.py",
        "import time\n\ndef test_quick():\n    time.sleep(0.15)\n    assert True\n",
    );
    repo.write(
        "tests/test_hang.py",
        concat!(
            "import os, pathlib, time\n\n",
            "def test_forever():\n",
            "    pathlib.Path('host_pid.txt').write_text(str(os.getppid()))\n",
            "    time.sleep(30)\n",
        ),
    );

    let junit_path = repo.path.join("junit.xml");
    let start = Instant::now();
    let out = repo.run(&[
        "--timeout",
        "2",
        "--backend",
        "fork",
        "--cold",
        "-n",
        "2",
        "--llm",
        "--junitxml",
        junit_path.to_str().unwrap(),
        "--python",
        &repo.python,
    ]);
    assert!(!out.status.success());
    assert!(
        start.elapsed().as_secs_f64() < 12.0,
        "timeout did not terminate promptly"
    );

    let stdout_s = String::from_utf8_lossy(&out.stdout);
    let stderr_s = String::from_utf8_lossy(&out.stderr);
    let evs = parse_jsonl(&out.stdout);
    let summary = evs
        .iter()
        .find(|e| e["t"] == "summary")
        .unwrap_or_else(|| panic!("missing summary event; stdout={stdout_s}\nstderr={stderr_s}"));
    assert_eq!(summary["timed_out"].as_bool(), Some(true));

    let hang_fail = evs
        .iter()
        .find(|e| e["t"] == "fail" && e["id"].as_str() == Some("tests/test_hang.py::test_forever"))
        .unwrap_or_else(|| {
            panic!(
                "expected exact hung node_id in fail JSONL; stdout={stdout_s}\nstderr={stderr_s}"
            )
        });
    assert_eq!(hang_fail["exc_type"].as_str(), Some("TimeoutError"));
    let msg = hang_fail["msg"].as_str().unwrap_or("");
    assert!(
        msg.contains("worker ")
            && msg.contains("tests/test_hang.py::test_forever")
            && msg.contains("in-flight"),
        "expected worker id and elapsed seconds in fail msg: {msg}"
    );
    assert!(
        stderr_s.contains("tests/test_hang.py::test_forever") && stderr_s.contains("worker "),
        "expected exact hung node_id and worker id on stderr: {stderr_s}"
    );

    let junit_xml = fs::read_to_string(&junit_path).expect("junit.xml must be written on timeout");
    assert!(
        junit_xml.contains("test_forever"),
        "junit.xml missing timed-out test_forever: {junit_xml}"
    );
    assert!(
        junit_xml.contains("test_quick"),
        "junit.xml missing completed partial test_quick: {junit_xml}"
    );

    let host_pid: u32 = fs::read_to_string(repo.path.join("host_pid.txt"))
        .expect("host_pid.txt must be written by hung worker")
        .trim()
        .parse()
        .unwrap();
    let leftovers = find_tempdirs_for_pid(host_pid);
    assert!(
        leftovers.is_empty(),
        "found leftover temp dirs for exited host pid {host_pid}: {leftovers:?}"
    );
}

#[test]
fn timeout_reports_exact_hung_node_id_on_auto_and_spawn_backends() {
    for backend in ["auto", "spawn"] {
        let repo = TempRepo::new(&format!("timeout_{backend}"));
        repo.write(
            "tests/test_hang.py",
            concat!(
                "import os, pathlib, time\n\n",
                "def test_forever():\n",
                "    pathlib.Path('pids.txt').write_text(f'{os.getpid()}\\n{os.getppid()}\\n')\n",
                "    time.sleep(30)\n",
            ),
        );
        let junit_path = repo.path.join("junit.xml");
        let start = Instant::now();
        let out = repo.run(&[
            "--timeout",
            "1.5",
            "--backend",
            backend,
            "--cold",
            "-n",
            "1",
            "--llm",
            "--junitxml",
            junit_path.to_str().unwrap(),
            "--python",
            &repo.python,
        ]);
        assert!(
            !out.status.success(),
            "backend={backend} must fail on timeout"
        );
        assert!(
            start.elapsed().as_secs_f64() < 12.0,
            "backend={backend} timeout took too long"
        );
        let stdout_s = String::from_utf8_lossy(&out.stdout);
        let stderr_s = String::from_utf8_lossy(&out.stderr);
        let evs = parse_jsonl(&out.stdout);
        let hang_fail = evs
            .iter()
            .find(|e| e["t"] == "fail" && e["id"].as_str() == Some("tests/test_hang.py::test_forever"))
            .unwrap_or_else(|| {
                panic!("backend={backend} missing exact hung node_id; stdout={stdout_s}\nstderr={stderr_s}")
            });
        assert_eq!(hang_fail["exc_type"].as_str(), Some("TimeoutError"));
        assert!(
            stderr_s.contains("tests/test_hang.py::test_forever"),
            "backend={backend} missing hung node_id on stderr: {stderr_s}"
        );
        let junit_xml = fs::read_to_string(&junit_path).expect("junit.xml must exist");
        assert!(
            junit_xml.contains("test_forever"),
            "backend={backend} junit.xml missing test_forever: {junit_xml}"
        );

        let pid_txt = fs::read_to_string(repo.path.join("pids.txt")).unwrap();
        for line in pid_txt.lines() {
            if let Ok(pid) = line.trim().parse::<u32>() {
                let leftovers = find_tempdirs_for_pid(pid);
                assert!(
                    leftovers.is_empty(),
                    "backend={backend} leaked temp dirs for pid {pid}: {leftovers:?}"
                );
            }
        }
    }
}

#[test]
fn sigterm_on_cold_run_reports_inflight_node_id_and_cleans_tempdirs() {
    for backend in ["fork", "auto"] {
        let repo = TempRepo::new(&format!("sigterm_{backend}"));
        let marker = repo.path.join("started.flag");
        repo.write(
            "tests/test_hang.py",
            concat!(
                "import os, pathlib, time\n\n",
                "def test_forever():\n",
                "    tmp = pathlib.Path('started.flag.tmp')\n",
                "    tmp.write_text(f'{os.getpid()}\\n{os.getppid()}\\n')\n",
                "    tmp.replace('started.flag')\n",
                "    time.sleep(30)\n",
            ),
        );

        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ryjin"));
        cmd.arg("--root")
            .arg(&repo.path)
            .args([
                "--cold",
                "--backend",
                backend,
                "-n",
                "1",
                "--python",
                &repo.python,
                "tests/test_hang.py",
            ])
            .current_dir(&repo.path)
            .env_remove("PYTEST_ADDOPTS")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let child = cmd.spawn().expect("failed to spawn ryjin --cold");
        let ryjin_pid = child.id();

        let wait_deadline = Instant::now() + Duration::from_secs(15);
        while !marker.exists() && Instant::now() < wait_deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            marker.exists(),
            "backend={backend} test_forever never reached in-flight state"
        );
        let marker_txt = fs::read_to_string(&marker).unwrap();
        let recorded_pids: Vec<u32> = marker_txt
            .lines()
            .filter_map(|l| l.trim().parse::<u32>().ok())
            .collect();

        // Give the test a brief moment so elapsed seconds is measurable, then send SIGTERM.
        std::thread::sleep(Duration::from_millis(80));
        let kill_st = Command::new("kill")
            .args(["-TERM", &ryjin_pid.to_string()])
            .status()
            .unwrap();
        assert!(kill_st.success(), "kill -TERM failed");

        let out = child.wait_with_output().expect("wait_with_output failed");
        assert!(!out.status.success());
        let stderr_s = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr_s.contains("tests/test_hang.py::test_forever")
                && stderr_s.contains("worker 0")
                && stderr_s.contains("in-flight"),
            "backend={backend} expected in-flight node_id + worker + elapsed on stderr, got:\n{stderr_s}"
        );

        let mut checked_pids = vec![ryjin_pid];
        checked_pids.extend(recorded_pids);
        for pid in checked_pids {
            let leftovers = find_tempdirs_for_pid(pid);
            assert!(
                leftovers.is_empty(),
                "backend={backend} left temp dirs after SIGTERM for pid {pid}: {leftovers:?}"
            );
        }
    }
}

#[test]
fn dead_pid_tempdir_sweep_removes_stale_and_preserves_live() {
    let repo = TempRepo::new("sweep");
    repo.write(
        "tests/test_ok.py",
        "def test_ok():\n    assert 1 + 1 == 2\n",
    );

    let tmp_root = std::env::temp_dir();
    let dead_pid = 99_999_999u32;
    let live_pid = std::process::id();
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);

    let stale_run = tmp_root.join(format!("ryjin_run_{dead_pid}_stale_{unique}"));
    let stale_sz = tmp_root.join(format!("ryjin_sz_{dead_pid}_stale_{unique}"));
    let stale_cold = tmp_root.join(format!("ryjin_cold_{dead_pid}_stale_{unique}"));

    let live_run = tmp_root.join(format!("ryjin_run_{live_pid}_live_{unique}"));
    let live_sz = tmp_root.join(format!("ryjin_sz_{live_pid}_live_{unique}"));
    let live_cold = tmp_root.join(format!("ryjin_cold_{live_pid}_live_{unique}"));
    let unrelated_run = tmp_root.join("ryjin_run_20261227");

    let _guard = DirCleanupGuard(vec![
        stale_run.clone(),
        stale_sz.clone(),
        stale_cold.clone(),
        live_run.clone(),
        live_sz.clone(),
        live_cold.clone(),
        unrelated_run.clone(),
    ]);

    for d in [
        &stale_run,
        &stale_sz,
        &stale_cold,
        &live_run,
        &live_sz,
        &live_cold,
        &unrelated_run,
    ] {
        let _ = fs::remove_dir_all(d);
        fs::create_dir_all(d).unwrap();
        fs::write(d.join("marker.txt"), "x").unwrap();
    }
    set_dir_mtime_past(
        &repo.python,
        &[
            stale_run.as_path(),
            stale_sz.as_path(),
            stale_cold.as_path(),
            live_run.as_path(),
            live_sz.as_path(),
            live_cold.as_path(),
            unrelated_run.as_path(),
        ],
        120,
    );

    let out = repo.run(&[
        "--cold",
        "-n",
        "1",
        "--python",
        &repo.python,
        "tests/test_ok.py",
    ]);
    assert!(
        out.status.success(),
        "ryjin run failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    assert!(
        !stale_run.exists(),
        "stale dead-PID dir was not swept: {}",
        stale_run.display()
    );
    assert!(
        !stale_sz.exists(),
        "stale dead-PID dir was not swept: {}",
        stale_sz.display()
    );
    assert!(
        !stale_cold.exists(),
        "stale dead-PID dir was not swept: {}",
        stale_cold.display()
    );

    assert!(
        live_run.exists(),
        "live-PID dir must not be swept: {}",
        live_run.display()
    );
    assert!(
        live_sz.exists(),
        "live-PID dir must not be swept: {}",
        live_sz.display()
    );
    assert!(
        live_cold.exists(),
        "live-PID dir must not be swept: {}",
        live_cold.display()
    );
    assert!(
        unrelated_run.exists(),
        "unrelated dir without PID_suffix format must not be swept: {}",
        unrelated_run.display()
    );
}

#[test]
fn timed_out_cold_run_does_not_block_on_descendant_inheriting_stderr() {
    let repo = TempRepo::new("descendant_stderr");
    repo.write(
        "tests/test_spawn_sleep.py",
        concat!(
            "import subprocess, sys, time\n\n",
            "def test_spawns_detached_sleeper():\n",
            "    subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(4)'], start_new_session=True)\n",
            "    time.sleep(10)\n",
        ),
    );

    let start = Instant::now();
    let out = repo.run(&[
        "--timeout",
        "0.6",
        "--backend",
        "fork",
        "--cold",
        "-n",
        "1",
        "--llm",
        "--python",
        &repo.python,
        "tests/test_spawn_sleep.py",
    ]);
    let elapsed = start.elapsed();
    assert!(!out.status.success(), "expected timeout failure");
    assert!(
        elapsed < Duration::from_secs(3),
        "caller blocked on descendant stderr pipe for {:?}",
        elapsed
    );
}
