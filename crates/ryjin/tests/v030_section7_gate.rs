//! Cross-lane end-to-end verification tests for integrated v0.3.0 behavior.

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
            std::env::temp_dir().join(format!("ryjin_s7_{prefix}_{}_{id}", std::process::id()));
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

    fn run(&self, args: &[&str]) -> std::process::Output {
        Command::new(Self::bin())
            .arg("--root")
            .arg(&self.path)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .expect("failed to execute ryjin")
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

#[test]
fn cross_lane_import_time_and_branch_coverage_with_exclude_also() {
    let mut repo = TempRepo::new("cov_branch_e2e");
    repo.stop_daemon = true;
    repo.write(
        "pyproject.toml",
        "[tool.coverage.run]\nsource = [\"pkg\"]\n[tool.coverage.report]\nexclude_also = [\"if DEBUG_FLAG:\"]\n",
    );
    repo.write("pkg/__init__.py", "");
    repo.write(
        "pkg/pricing.py",
        "def price(x):\n    if (\n        x > 0\n    ):\n        return x * 2\n    return 0\n\ndef debug_only():\n    if DEBUG_FLAG:\n        return 1\n    return 2\n",
    );
    repo.write(
        "tests/test_pricing.py",
        "from pkg.pricing import price\n\ndef test_pos():\n    assert price(3) == 6\n",
    );

    for run_args in [
        &[
            "--cold",
            "-n",
            "1",
            "--cov=pkg",
            "--cov-branch",
            "--cov-report=json:cov.json",
            "--python",
            &repo.python,
        ][..],
        &[
            "--warm",
            "-n",
            "1",
            "--cov=pkg",
            "--cov-branch",
            "--cov-report=json:cov.json",
            "--python",
            &repo.python,
        ][..],
        &[
            "--warm",
            "-n",
            "1",
            "--cov=pkg",
            "--cov-branch",
            "--cov-report=json:cov.json",
            "--python",
            &repo.python,
        ][..],
    ] {
        let out = repo.run(run_args);
        assert!(
            out.status.success(),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let doc: Value =
            serde_json::from_str(&fs::read_to_string(repo.path.join("cov.json")).unwrap()).unwrap();
        assert_eq!(doc["meta"]["branch_coverage"], true);
        let file = &doc["files"]["pkg/pricing.py"];
        let executed: Vec<u64> = file["executed_lines"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_u64)
            .collect();
        // Both import-time `def price(x):` (line 1) and multi-line `if (` (line 2) must be hit.
        assert!(executed.contains(&1), "executed={executed:?}");
        assert!(executed.contains(&2), "executed={executed:?}");
        assert!(executed.contains(&5), "executed={executed:?}");
        assert!(
            file["summary"]["num_branches"].as_u64().unwrap_or(0) >= 2,
            "file={file}"
        );
        assert!(
            file["summary"]["covered_branches"].as_u64().unwrap_or(0) >= 1,
            "file={file}"
        );
        let missing: Vec<u64> = file["missing_lines"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_u64)
            .collect();
        assert!(
            !missing.contains(&9),
            "exclude_also must skip line 9: {missing:?}"
        );
        assert!(
            !missing.contains(&10),
            "exclude_also must skip line 10: {missing:?}"
        );
    }
    assert!(repo.path.join(".ryjin_cache/.gitignore").is_file());
    assert!(repo.path.join(".ryjin_cache/CACHEDIR.TAG").is_file());
}

#[test]
fn cross_lane_doctor_compat_and_init_commands() {
    let repo = TempRepo::new("doctor_init");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"demo\"\nversion = \"0.0.0\"\n",
    );
    repo.write("tests/test_ok.py", "def test_ok():\n    assert True\n");

    let doc_out = repo.run(&["doctor", "--compat", "--json"]);
    assert!(
        doc_out.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&doc_out.stdout),
        String::from_utf8_lossy(&doc_out.stderr)
    );
    let doc: Value = serde_json::from_slice(&doc_out.stdout).unwrap();
    assert!(doc["plugins"].is_array(), "doc={doc}");
    assert!(doc["recommended_backend"].is_string(), "doc={doc}");
    assert!(doc["migration_safe"].is_boolean(), "doc={doc}");

    let init_out = repo.run(&["init", "--agents", "--claude"]);
    assert!(
        init_out.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&init_out.stdout),
        String::from_utf8_lossy(&init_out.stderr)
    );
    let agents = fs::read_to_string(repo.path.join("AGENTS.md")).unwrap();
    assert!(agents.contains("--expect-red"));
    assert!(agents.contains("--affected"));
    assert!(agents.contains("--probe"));
    let skill = fs::read_to_string(repo.path.join(".claude/skills/ryjin/SKILL.md")).unwrap();
    assert!(skill.contains("--llm --locals"));
}

#[test]
fn cross_lane_affected_non_py_and_require_tests_exit_codes() {
    let repo = TempRepo::new("affected_non_py");
    repo.write("tests/test_ok.py", "def test_ok():\n    assert True\n");
    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(&repo.path)
            .args(args)
            .output()
            .expect("git command failed");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init"]);
    run_git(&["config", "user.email", "test@example.com"]);
    run_git(&["config", "user.name", "Test"]);
    run_git(&["add", "."]);
    run_git(&["commit", "-m", "init"]);

    // Clean tree: `--affected` returns 0 (`no_affected_tests`), while `--require-tests` returns 5.
    let zero_ok = repo.run(&["--cold", "--affected", "--llm", "--python", &repo.python]);
    assert_eq!(zero_ok.status.code(), Some(0));
    let sum: Value = String::from_utf8_lossy(&zero_ok.stdout)
        .lines()
        .filter_map(|ln| serde_json::from_str::<Value>(ln).ok())
        .find(|v| v["t"] == "summary")
        .unwrap();
    assert_eq!(sum["status"], "no_affected_tests");

    let zero_req = repo.run(&[
        "--cold",
        "--affected",
        "--require-tests",
        "--llm",
        "--python",
        &repo.python,
    ]);
    assert_eq!(zero_req.status.code(), Some(5));

    // Adding a repo-level data file forces conservative full-suite execution.
    repo.write("resources/rules.json", "{\"enabled\": true}\n");
    let data_out = repo.run(&["--cold", "--affected", "--llm", "--python", &repo.python]);
    assert_eq!(data_out.status.code(), Some(0));
    let dsum: Value = String::from_utf8_lossy(&data_out.stdout)
        .lines()
        .filter_map(|ln| serde_json::from_str::<Value>(ln).ok())
        .find(|v| v["t"] == "summary")
        .unwrap();
    assert_eq!(dsum["executed"], 1, "summary={dsum}");
    assert_eq!(dsum["passed"], 1, "summary={dsum}");
}
