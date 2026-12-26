//! Integration tests for addopts/PYTEST_ADDOPTS pre-merge, exit code parity,
//! `--require-tests`, enriched `--llm` summaries, strict passthrough contract,
//! daemon management, CI cold defaults, and environment diagnostics.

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
        let path =
            std::env::temp_dir().join(format!("ryjin_cli_pt_{prefix}_{}_{id}", std::process::id()));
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
        cmd.env_remove("PYTEST_ADDOPTS");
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

fn parse_jsonl(stdout: &[u8]) -> Vec<Value> {
    let text = String::from_utf8_lossy(stdout);
    let mut out = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let val: Value = serde_json::from_str(trimmed).unwrap_or_else(|e| {
            panic!("non-JSONL line in stdout: `{trimmed}` ({e})\nfull:\n{text}")
        });
        out.push(val);
    }
    out
}

fn parse_summary(stdout: &[u8]) -> Value {
    parse_jsonl(stdout)
        .into_iter()
        .rev()
        .find(|v| v["t"] == "summary")
        .unwrap_or_else(|| {
            panic!(
                "no summary JSONL line in stdout:\n{}",
                String::from_utf8_lossy(stdout)
            )
        })
}

fn init_git_repo(dir: &Path) {
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "test@example.com"][..],
        &["config", "user.name", "Test"][..],
        &["add", "."][..],
        &["commit", "-q", "-m", "initial"][..],
    ] {
        let st = Command::new("git")
            .current_dir(dir)
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(st.success(), "git {args:?} failed");
    }
}

#[test]
fn addopts_and_pytest_addopts_drive_cov_fail_under_and_override() {
    let repo = TempRepo::new("addopts_cov");
    repo.write(
        "pyproject.toml",
        "[tool.pytest.ini_options]\naddopts = \"--cov=pkg --cov-fail-under=100\"\n",
    );
    repo.write("pkg/__init__.py", "");
    repo.write(
        "pkg/math_ops.py",
        "def covered(x):\n    return x + 1\n\ndef uncovered(x):\n    return x - 1\n",
    );
    repo.write(
        "tests/test_math.py",
        "from pkg.math_ops import covered\n\ndef test_covered():\n    assert covered(2) == 3\n",
    );

    // Without CLI `--cov`, `addopts` drives coverage and fails with exit code 1.
    let fail_out = repo.run(&["--cold", "-n", "1", "--llm", "--python", &repo.python]);
    assert_eq!(
        fail_out.status.code(),
        Some(1),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&fail_out.stdout),
        String::from_utf8_lossy(&fail_out.stderr)
    );
    let sum = parse_summary(&fail_out.stdout);
    assert_eq!(sum["status"].as_str(), Some("failed"));
    assert_eq!(sum["cov_fail_under_failed"].as_bool(), Some(true));
    assert_eq!(sum["execution_mode"].as_str(), Some("native"));

    // `-o addopts=` clears configured `addopts`, so tests pass with exit code 0.
    let ov_out = repo.run(&[
        "--cold",
        "-n",
        "1",
        "-o",
        "addopts=",
        "--llm",
        "--python",
        &repo.python,
    ]);
    assert_eq!(
        ov_out.status.code(),
        Some(0),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&ov_out.stdout),
        String::from_utf8_lossy(&ov_out.stderr)
    );
    let ov_sum = parse_summary(&ov_out.stdout);
    assert_eq!(ov_sum["status"].as_str(), Some("passed"));
    assert_eq!(ov_sum["passed"].as_u64(), Some(1));

    // `PYTEST_ADDOPTS` drives coverage even when `-o addopts=` clears pyproject addopts.
    let env_out = repo.run_with_env(
        &[
            "--cold",
            "-n",
            "1",
            "-o",
            "addopts=",
            "--llm",
            "--python",
            &repo.python,
        ],
        &[("PYTEST_ADDOPTS", "--cov=pkg --cov-fail-under=100")],
    );
    assert_eq!(
        env_out.status.code(),
        Some(1),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&env_out.stdout),
        String::from_utf8_lossy(&env_out.stderr)
    );
    assert_eq!(
        parse_summary(&env_out.stdout)["cov_fail_under_failed"].as_bool(),
        Some(true)
    );
}

#[test]
fn exit_code_5_no_tests_affected_require_tests_and_enriched_llm_summary() {
    let repo = TempRepo::new("exit_codes_llm");
    repo.write("app.py", "def inc(x):\n    return x + 1\n");
    repo.write("unrelated.py", "X = 1\n");
    repo.write(
        "tests/test_app.py",
        "from app import inc\n\ndef test_inc():\n    assert inc(1) == 2\n",
    );
    init_git_repo(&repo.path);

    // 1. Standard run enriches `--llm` summary with all required fields.
    let ok_out = repo.run(&["--cold", "-n", "1", "--llm", "--python", &repo.python]);
    assert_eq!(ok_out.status.code(), Some(0));
    let ok_sum = parse_summary(&ok_out.stdout);
    assert_eq!(ok_sum["status"].as_str(), Some("passed"));
    assert_eq!(ok_sum["execution_mode"].as_str(), Some("native"));
    assert!(ok_sum["backend"].is_string());
    assert!(ok_sum["python"].as_str().is_some_and(|s| !s.is_empty()));
    assert_eq!(ok_sum["collected"].as_u64(), Some(1));
    assert_eq!(ok_sum["selected"].as_u64(), Some(1));
    assert_eq!(ok_sum["executed"].as_u64(), Some(1));
    assert!(ok_sum.get("fallback_reason").is_some());

    // 2. `ryjin -k no_matched` exits 5 (NO_TESTS_COLLECTED) with `status = no_matching_tests`.
    let nomatch = repo.run(&[
        "--cold",
        "-n",
        "1",
        "-k",
        "no_matched",
        "--llm",
        "--python",
        &repo.python,
    ]);
    assert_eq!(
        nomatch.status.code(),
        Some(5),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&nomatch.stdout),
        String::from_utf8_lossy(&nomatch.stderr)
    );
    let nm_sum = parse_summary(&nomatch.stdout);
    assert_eq!(nm_sum["status"].as_str(), Some("no_matching_tests"));
    assert_eq!(nm_sum["execution_mode"].as_str(), Some("native"));
    assert_eq!(nm_sum["executed"].as_u64(), Some(0));

    // 3. `--affected` with 0 impacted tests exits 0 by default, and exits 5 with `--require-tests`.
    let aff0 = repo.run(&[
        "--cold",
        "-n",
        "1",
        "--affected",
        "unrelated.py",
        "--llm",
        "--python",
        &repo.python,
    ]);
    assert_eq!(
        aff0.status.code(),
        Some(0),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&aff0.stdout),
        String::from_utf8_lossy(&aff0.stderr)
    );
    assert_eq!(
        parse_summary(&aff0.stdout)["status"].as_str(),
        Some("no_affected_tests")
    );

    repo.write("unrelated.py", "X = 2\n");
    let aff0_req = repo.run(&[
        "--cold",
        "-n",
        "1",
        "--affected",
        "unrelated.py",
        "--require-tests",
        "--llm",
        "--python",
        &repo.python,
    ]);
    assert_eq!(
        aff0_req.status.code(),
        Some(5),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&aff0_req.stdout),
        String::from_utf8_lossy(&aff0_req.stderr)
    );
    assert_eq!(
        parse_summary(&aff0_req.stdout)["status"].as_str(),
        Some("no_affected_tests")
    );

    // 4. Semantic early cutoff reports `status = semantic_early_cutoff` and honors `--require-tests`.
    repo.write(
        "app.py",
        "# comment-only edit\ndef inc(x):\n    return x + 1\n",
    );
    let cut_ok = repo.run(&[
        "--cold",
        "-n",
        "1",
        "--affected",
        "app.py",
        "--llm",
        "--python",
        &repo.python,
    ]);
    // First affected run records hashes; second identical edit hits semantic early cutoff.
    assert_eq!(cut_ok.status.code(), Some(0));
    let cut_hit = repo.run(&[
        "--cold",
        "-n",
        "1",
        "--affected",
        "app.py",
        "--llm",
        "--python",
        &repo.python,
    ]);
    assert_eq!(cut_hit.status.code(), Some(0));
    let cut_sum = parse_summary(&cut_hit.stdout);
    assert_eq!(cut_sum["status"].as_str(), Some("semantic_early_cutoff"));
    assert_eq!(cut_sum["early_cutoff"].as_bool(), Some(true));

    let cut_req = repo.run(&[
        "--cold",
        "-n",
        "1",
        "--affected",
        "app.py",
        "--require-tests",
        "--llm",
        "--python",
        &repo.python,
    ]);
    assert_eq!(cut_req.status.code(), Some(5));
}

#[test]
fn strict_passthrough_conflicts_pure_llm_jsonl_plan_and_timeout() {
    let repo = TempRepo::new("strict_pt");
    repo.write(
        "tests/test_pt.py",
        r#"
def test_pass():
    print("noisy stdout should never leak into --llm jsonl")
    assert 1 + 1 == 2

def test_secret_fail():
    api_key = "sk-supersecretvalue1234567890"
    assert api_key == "nope"
"#,
    );

    // 1. `--shard` + unknown flag exits with code 4 (CLI conflict).
    let conflict = repo.run(&[
        "--shard",
        "1/2",
        "--some-unknown-plugin-flag",
        "--python",
        &repo.python,
    ]);
    assert_eq!(
        conflict.status.code(),
        Some(4),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&conflict.stdout),
        String::from_utf8_lossy(&conflict.stderr)
    );
    assert!(String::from_utf8_lossy(&conflict.stderr).contains("--shard"));

    // 2. `ryjin plan --json` reports `mode: "passthrough"` + `reason`.
    let plan = repo.run(&["plan", "--json", "--pdb", "tests/"]);
    assert_eq!(plan.status.code(), Some(0));
    let pv: Value = serde_json::from_slice(&plan.stdout).unwrap();
    assert_eq!(pv["mode"].as_str(), Some("passthrough"));
    assert!(pv["reason"].as_str().is_some_and(|r| r.contains("--pdb")));

    // 3. `--llm` passthrough emits pure JSONL on stdout, 1-line notice on stderr, and redacts secrets.
    let pt_llm = repo.run(&["-s", "--llm", "--python", &repo.python, "tests/test_pt.py"]);
    assert_eq!(
        pt_llm.status.code(),
        Some(1),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&pt_llm.stdout),
        String::from_utf8_lossy(&pt_llm.stderr)
    );
    let stderr = String::from_utf8_lossy(&pt_llm.stderr);
    assert!(
        stderr.contains("ryjin: passthrough to pytest (reason:"),
        "expected stderr passthrough notice: {stderr}"
    );
    let events = parse_jsonl(&pt_llm.stdout);
    assert!(
        events.iter().any(|e| e["t"] == "passthrough"),
        "expected passthrough event: {events:?}"
    );
    let fail_ev = events
        .iter()
        .find(|e| e["t"] == "fail")
        .expect("expected fail event");
    let fail_msg = fail_ev["msg"].as_str().unwrap_or("");
    assert!(
        !fail_msg.contains("sk-supersecretvalue1234567890"),
        "secret leaked in passthrough --llm failure: {fail_msg}"
    );
    assert!(
        fail_msg.contains("***REDACTED***"),
        "expected redaction marker in passthrough --llm failure: {fail_msg}"
    );
    let sum = events
        .iter()
        .find(|e| e["t"] == "summary")
        .expect("expected summary event");
    assert_eq!(sum["execution_mode"].as_str(), Some("passthrough"));
    assert_eq!(sum["status"].as_str(), Some("failed"));
    assert_eq!(sum["passed"].as_u64(), Some(1));
    assert_eq!(sum["failed"].as_u64(), Some(1));
    assert_eq!(sum["collected"].as_u64(), Some(2));
    assert_eq!(sum["selected"].as_u64(), Some(2));
    assert_eq!(sum["executed"].as_u64(), Some(2));

    // 4. Rust `--timeout` supervises passthrough child process.
    repo.write(
        "tests/test_hang.py",
        "import time\ndef test_hang():\n    time.sleep(10)\n",
    );
    let to_out = repo.run(&[
        "-s",
        "--llm",
        "--timeout",
        "0.6",
        "--python",
        &repo.python,
        "tests/test_hang.py",
    ]);
    assert_eq!(to_out.status.code(), Some(1));
    let to_sum = parse_summary(&to_out.stdout);
    assert_eq!(to_sum["timed_out"].as_bool(), Some(true));
    assert_eq!(to_sum["execution_mode"].as_str(), Some("passthrough"));
}

#[test]
fn daemon_list_stop_all_and_missing_pytest_diagnostic() {
    let repo = TempRepo::new("daemon_diag");
    repo.write("tests/test_ok.py", "def test_ok():\n    assert True\n");

    // Start a warm daemon, confirm `daemon list --json` sees it, then `daemon stop --all` stops it.
    let start = repo.run(&["daemon", "start", "--python", &repo.python]);
    assert!(
        start.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&start.stdout),
        String::from_utf8_lossy(&start.stderr)
    );
    let list = repo.run(&["daemon", "list", "--json"]);
    assert!(list.status.success());
    let daemons: Vec<Value> = serde_json::from_slice(&list.stdout).unwrap();
    assert!(
        !daemons.is_empty(),
        "expected active daemon in `ryjin daemon list --json`"
    );

    let stop_all = repo.run(&["daemon", "stop", "--all"]);
    assert!(stop_all.status.success());
    assert!(String::from_utf8_lossy(&stop_all.stdout).contains("Stopped"));

    // Missing-pytest diagnostic using a fake executable script that fails `import pytest`.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let fake_py = repo.path.join("fake_no_pytest_python");
        fs::write(&fake_py, "#!/bin/sh\nexit 1\n").unwrap();
        fs::set_permissions(&fake_py, fs::Permissions::from_mode(0o755)).unwrap();

        let diag = repo.run(&["--cold", "-n", "1", "--python", fake_py.to_str().unwrap()]);
        assert!(!diag.status.success());
        let err = String::from_utf8_lossy(&diag.stderr);
        assert!(err.contains("selected via --python"), "stderr={err}");
        assert!(err.contains("uv add --dev pytest"), "stderr={err}");
        assert!(
            err.contains("pip install \"ryjin[pytest]\""),
            "stderr={err}"
        );
        assert!(err.contains("uvx --with pytest ryjin"), "stderr={err}");
    }

    // CI=true defaults to cold mode unless `--warm` is set.
    let ci_cold = repo.run_with_env(
        &["-n", "1", "--python", &repo.python],
        &[("CI", "true"), ("RYJIN_DAEMON", "0")],
    );
    assert!(ci_cold.status.success());
    let ci_stdout = String::from_utf8_lossy(&ci_cold.stdout);
    assert!(
        ci_stdout.contains("[mode=cold,"),
        "expected cold mode under CI=true: {ci_stdout}"
    );

    // Parallel run failure on an unverified repo emits a 1-line stderr hint.
    let par_fail = TempRepo::new("parallel_fail_hint");
    par_fail.write("tests/test_a.py", "def test_fail_a():\n    assert False\n");
    par_fail.write("tests/test_b.py", "def test_ok_b():\n    assert True\n");
    let pf_out = par_fail.run(&["--cold", "-n", "2", "--python", &par_fail.python]);
    assert_eq!(pf_out.status.code(), Some(1));
    let pf_err = String::from_utf8_lossy(&pf_out.stderr);
    assert!(
        pf_err.contains("ryjin -n 1") && pf_err.contains("ryjin doctor"),
        "expected parallel failure hint in stderr: {pf_err}"
    );
}

#[test]
fn workspace_explicit_member_dir_and_separate_ignore_namespaces() {
    let repo = TempRepo::new("ws_pr10_fixes");
    repo.write(
        "pyproject.toml",
        "[tool.uv.workspace]\nmembers = [\"packages/*\"]\n",
    );
    repo.write(
        "packages/alpha/pyproject.toml",
        "[project]\nname = \"alpha\"\nversion = \"0.1.0\"\n\n[tool.pytest.ini_options]\ntestpaths = [\"unit\"]\naddopts = \"--ignore=extra/test_ignored.py\"\n",
    );
    repo.write(
        "packages/alpha/unit/test_unit.py",
        "def test_unit():\n    assert True\n",
    );
    repo.write(
        "packages/alpha/extra/test_extra.py",
        "def test_extra():\n    assert True\n",
    );
    repo.write(
        "packages/alpha/extra/test_ignored.py",
        "def test_ignored():\n    assert False\n",
    );

    // Explicit member directory `packages/alpha` overrides `testpaths = ["unit"]`
    // while honoring member-configured `--ignore=extra/test_ignored.py`.
    let out = repo.run_with_env(
        &[
            "--cold",
            "-n",
            "1",
            "--llm",
            "--python",
            &repo.python,
            "packages/alpha",
        ],
        // Also verify `-k unit-or-extra` does not false-positive as `-c`!
        &[("PYTEST_ADDOPTS", "-k test_")],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let sum = parse_summary(&out.stdout);
    assert_eq!(sum["passed"].as_u64(), Some(2));
}

#[test]
fn native_extra_cli_args_and_passthrough_subtest_counts() {
    let repo = TempRepo::new("extra_args_subtests");
    repo.write(
        "stub_opt_plugin.py",
        r#"
def pytest_addoption(parser):
    for name, kw in (
        ("--asyncio-mode", {"action": "store", "default": None}),
        ("--reuse-db", {"action": "store_true", "default": False}),
        ("--ds", {"action": "store", "default": None}),
    ):
        try:
            parser.addoption(name, **kw)
        except ValueError:
            pass
"#,
    );
    repo.write(
        "tests/test_opts.py",
        r#"
def test_forwarded_options(request):
    assert request.config.getoption("--log-cli-level") == "INFO"
    assert request.config.getoption("--asyncio-mode") == "auto"
    assert request.config.getoption("--reuse-db") is True
    assert request.config.getoption("--ds") == "proj.settings"
"#,
    );
    let fwd = repo.run(&[
        "--cold",
        "-n",
        "1",
        "-p",
        "stub_opt_plugin",
        "--log-cli-level=INFO",
        "--asyncio-mode=auto",
        "--reuse-db",
        "--ds=proj.settings",
        "--llm",
        "--python",
        &repo.python,
        "tests/test_opts.py",
    ]);
    assert_eq!(
        fwd.status.code(),
        Some(0),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&fwd.stdout),
        String::from_utf8_lossy(&fwd.stderr)
    );
    let fwd_sum = parse_summary(&fwd.stdout);
    assert_eq!(fwd_sum["execution_mode"].as_str(), Some("native"));
    assert_eq!(fwd_sum["passed"].as_u64(), Some(1));

    let has_subtests = Command::new(&repo.python)
        .args([
            "-c",
            "import pytest; raise SystemExit(0 if int(pytest.__version__.split('.')[0]) >= 9 else 1)",
        ])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if has_subtests {
        repo.write(
            "tests/test_sub_pass.py",
            r#"
def test_two_passing_subtests(subtests):
    for i in (1, 2):
        with subtests.test(i=i):
            assert i > 0
"#,
        );
        let sp = repo.run(&[
            "-s",
            "--llm",
            "--python",
            &repo.python,
            "tests/test_sub_pass.py",
        ]);
        assert_eq!(
            sp.status.code(),
            Some(0),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&sp.stdout),
            String::from_utf8_lossy(&sp.stderr)
        );
        let sp_sum = parse_summary(&sp.stdout);
        assert_eq!(sp_sum["execution_mode"].as_str(), Some("passthrough"));
        assert_eq!(sp_sum["selected"].as_u64(), Some(1));
        assert_eq!(sp_sum["executed"].as_u64(), Some(1));
        assert_eq!(sp_sum["passed"].as_u64(), Some(1));
        assert_eq!(sp_sum["failed"].as_u64(), Some(0));

        repo.write(
            "tests/test_sub_fail.py",
            r#"
def test_mixed_subtests(subtests):
    with subtests.test(i=1):
        assert True
    with subtests.test(i=2):
        assert False, "subtest boom"
"#,
        );
        let sf = repo.run(&[
            "-s",
            "--llm",
            "--python",
            &repo.python,
            "tests/test_sub_fail.py",
        ]);
        assert_eq!(
            sf.status.code(),
            Some(1),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&sf.stdout),
            String::from_utf8_lossy(&sf.stderr)
        );
        let sf_evs = parse_jsonl(&sf.stdout);
        assert!(sf_evs.iter().any(|e| e["t"] == "fail"), "{sf_evs:?}");
        let sf_sum = sf_evs.iter().rev().find(|e| e["t"] == "summary").unwrap();
        assert_eq!(sf_sum["selected"].as_u64(), Some(1));
        assert_eq!(sf_sum["executed"].as_u64(), Some(1));
        assert_eq!(sf_sum["passed"].as_u64(), Some(0));
        assert_eq!(sf_sum["failed"].as_u64(), Some(2));
    }
}
