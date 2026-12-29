//! Integration and unit tests for ambiguity-safe space-separated `--cov <SOURCE>`,
//! `--cov-report=` post-run coverage handling, and `--replay-cache` soundness upgrades
//! (volatile env filtering, `--inline-snapshot=disable`, `--test-shard` opt-out,
//! mixed shards with `::` / `--test-part`, multi-worker capsule chunk merging, and
//! `[tool.ryjin.replay].allow_pure_binaries` verification).

use ryjin::cli::RunConfig;
use ryjin::pytest_config::ActivePytestSettings;
use ryjin::replay_cache::fingerprint::{
    hash_config_files, is_volatile_replay_env_key, read_replay_allow_pure_binaries,
};
use ryjin::replay_cache::{
    CapsuleRecord, DataReadEntry, UsedBinaryEntry, compute_scope_key,
    inline_snapshot_is_readonly_or_none, is_replay_enabled, maybe_prepare_replay_plan,
    merge_and_persist_replay_response, merge_capsule_chunks, used_binaries_fresh,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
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
        let path = std::env::temp_dir().join(format!(
            "ryjin_v040_dcg_cli_{prefix}_{}_{id}",
            std::process::id()
        ));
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
        Self { path, python }
    }

    fn write(&self, rel: &str, contents: &str) {
        let full = self.path.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(full, contents).unwrap();
    }

    fn run_with_env(&self, args: &[&str], envs: &[(&str, &str)]) -> std::process::Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ryjin"));
        cmd.arg("--root")
            .arg(&self.path)
            .args(["--python", &self.python])
            .args(args)
            .current_dir(&self.path)
            .env_remove("PYTEST_ADDOPTS")
            .stdin(Stdio::null());
        for (k, v) in envs {
            cmd.env(k, v);
        }
        cmd.output().expect("failed to execute ryjin")
    }

    fn run(&self, args: &[&str]) -> std::process::Output {
        self.run_with_env(args, &[])
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn parse_llm_summary(stdout: &[u8]) -> Value {
    let text = String::from_utf8_lossy(stdout);
    text.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|v| v.get("t").and_then(Value::as_str) == Some("summary"))
        .unwrap_or_else(|| panic!("missing --llm summary line in stdout:\n{text}"))
}

fn dummy_settings(root: &Path) -> ActivePytestSettings {
    ryjin::pytest_config::resolve_active_settings(root, None, &[], None, &[])
}

#[test]
fn volatile_env_filter_and_inline_snapshot_readonly_mode() {
    for volatile in [
        "_",
        "SHLVL",
        "PWD",
        "OLDPWD",
        "RYJIN_RPC_TOKEN",
        "COVERAGE_FILE",
        "PYTEST_CURRENT_TEST",
        "TERM",
        "COLUMNS",
        "LINES",
        "TMPDIR",
        "TMP",
        "TEMP",
        "CI",
        "GITHUB_RUN_ID",
        "RUNNER_TEMP",
        "ACTIONS_RUNTIME_TOKEN",
        "CI_JOB_ID",
    ] {
        assert!(
            is_volatile_replay_env_key(volatile),
            "expected `{volatile}` to be filtered as volatile"
        );
    }
    for stable in ["PYTHONPATH", "MY_APP_MODE", "TZ", "LC_ALL"] {
        assert!(
            !is_volatile_replay_env_key(stable),
            "expected `{stable}` to remain in replay scope key"
        );
    }

    assert!(inline_snapshot_is_readonly_or_none(None));
    assert!(inline_snapshot_is_readonly_or_none(Some("")));
    assert!(inline_snapshot_is_readonly_or_none(Some("disable")));
    assert!(inline_snapshot_is_readonly_or_none(Some(" disable , ")));
    assert!(!inline_snapshot_is_readonly_or_none(Some("create")));
    assert!(!inline_snapshot_is_readonly_or_none(Some("disable,fix")));

    let mut cfg = RunConfig {
        replay_cache: true,
        inline_snapshot: Some("disable".to_string()),
        paths: vec!["tests/a.py".to_string(), "tests/b.py::test_one".to_string()],
        ..RunConfig::default()
    };
    assert!(is_replay_enabled(&cfg));

    cfg.inline_snapshot = Some("create".to_string());
    assert!(!is_replay_enabled(&cfg));

    // Scope key distinguishes `None` vs `Some("disable")`, strips `--test-part`,
    // and hashes `allow_pure_binaries`.
    let repo = TempRepo::new("scope_key");
    let mut settings = dummy_settings(&repo.path);
    settings.has_active_external_plugins = false;
    let mut base_cfg = RunConfig {
        replay_cache: true,
        ..RunConfig::default()
    };
    let py = Path::new("/usr/bin/python3");
    let k_none = compute_scope_key(
        &base_cfg,
        &settings,
        py,
        None,
        &[],
        &[],
        false,
        None,
        &[],
        None,
    );
    let k_disable = compute_scope_key(
        &base_cfg,
        &settings,
        py,
        None,
        &[],
        &[],
        false,
        Some("disable"),
        &[],
        None,
    );
    assert_ne!(k_none, k_disable);

    base_cfg.extra_cli_args = vec!["--test-part=tests/big.py@1/4".to_string()];
    let k_with_part_eq = compute_scope_key(
        &base_cfg,
        &settings,
        py,
        None,
        &[],
        &[],
        false,
        None,
        &[],
        None,
    );
    base_cfg.extra_cli_args = vec!["--test-part".to_string(), "tests/big.py@2/4".to_string()];
    let k_with_part_sep = compute_scope_key(
        &base_cfg,
        &settings,
        py,
        None,
        &[],
        &[],
        false,
        None,
        &[],
        None,
    );
    assert_eq!(k_none, k_with_part_eq);
    assert_eq!(k_none, k_with_part_sep);

    // Collection-sensitive runs preserve targets and raw `--test-part` in the scope key.
    let k_sel_a = compute_scope_key(
        &base_cfg,
        &settings,
        py,
        None,
        &[],
        &[],
        false,
        None,
        &[],
        Some(&["tests/a.py".to_string()]),
    );
    let k_sel_b = compute_scope_key(
        &base_cfg,
        &settings,
        py,
        None,
        &[],
        &[],
        false,
        None,
        &[],
        Some(&["tests/b.py".to_string()]),
    );
    assert_ne!(k_sel_a, k_sel_b);

    let k_ruff = compute_scope_key(
        &base_cfg,
        &settings,
        py,
        None,
        &[],
        &[],
        false,
        None,
        &["ruff".to_string()],
        None,
    );
    assert_ne!(k_none, k_ruff);
}

#[test]
fn test_shard_and_node_only_targets_disable_replay_while_mixed_shards_plan() {
    let repo = TempRepo::new("mixed_plan");
    repo.write(
        "pyproject.toml",
        "[tool.pytest.ini_options]\ntestpaths = [\"tests\"]\n",
    );
    repo.write("tests/test_a.py", "def test_a():\n    assert True\n");
    repo.write(
        "tests/test_b.py",
        "def test_b1():\n    assert True\n\ndef test_b2():\n    assert True\n",
    );
    let mut settings = dummy_settings(&repo.path);
    settings.has_active_external_plugins = false;
    let py = Path::new(&repo.python);
    let py_files = vec!["test_*.py".to_string()];

    // `--test-shard` in CLI extra args disables replay.
    let mut cfg = RunConfig {
        replay_cache: true,
        extra_cli_args: vec!["--test-shard=1/4".to_string()],
        ..RunConfig::default()
    };
    assert!(
        maybe_prepare_replay_plan(
            &repo.path,
            &cfg,
            &settings,
            py,
            &[],
            &[],
            &[],
            false,
            &py_files,
            None,
        )
        .is_none()
    );

    // `--test-shard` in addopts also disables replay.
    cfg.extra_cli_args.clear();
    let mut shard_settings = settings.clone();
    shard_settings.addopts_tokens = vec!["--test-shard".to_string(), "2/4".to_string()];
    assert!(
        maybe_prepare_replay_plan(
            &repo.path,
            &cfg,
            &shard_settings,
            py,
            &[],
            &[],
            &[],
            false,
            &py_files,
            None,
        )
        .is_none()
    );

    // Node-id-only targets return `None`.
    assert!(
        maybe_prepare_replay_plan(
            &repo.path,
            &cfg,
            &settings,
            py,
            &["tests/test_b.py::test_b1".to_string()],
            &[],
            &[],
            false,
            &py_files,
            None,
        )
        .is_none()
    );

    // Mixed `--test-part` splits `test_a.py` (whole) from `test_b.py` (partial).
    cfg.extra_cli_args = vec!["--test-part=tests/test_b.py@1/2".to_string()];
    let plan = maybe_prepare_replay_plan(
        &repo.path,
        &cfg,
        &settings,
        py,
        &[],
        &[],
        &[],
        false,
        &py_files,
        Some("disable"),
    )
    .expect("mixed --test-part plan should be created");
    assert!(plan.partial_files.contains("tests/test_b.py"));
    assert!(!plan.partial_files.contains("tests/test_a.py"));
    assert_eq!(
        plan.dirty_test_files,
        vec!["tests/test_a.py", "tests/test_b.py"]
    );
}

#[test]
fn merge_capsule_chunks_unions_fields_and_fails_closed_on_digest_conflicts() {
    let mut cov_a = BTreeMap::new();
    cov_a.insert("pkg/a.py".to_string(), vec![10, 2]);
    let mut cov_b = BTreeMap::new();
    cov_b.insert("pkg/a.py".to_string(), vec![2, 20]);
    cov_b.insert("pkg/b.py".to_string(), vec![5]);

    let mut br_a = BTreeMap::new();
    br_a.insert("pkg/a.py".to_string(), vec![[1, 2]]);
    let mut br_b = BTreeMap::new();
    br_b.insert("pkg/a.py".to_string(), vec![[1, 2], [2, -1]]);

    let mut dyn_a = BTreeMap::new();
    dyn_a.insert(
        "tests/test_big.py".to_string(),
        vec!["pkg/a.py".to_string()],
    );
    let mut dyn_b = BTreeMap::new();
    dyn_b.insert(
        "tests/test_big.py".to_string(),
        vec!["pkg/b.py".to_string()],
    );

    let base_read = DataReadEntry {
        rel_path: "data/schema.json".to_string(),
        size: 12,
        mtime_ns: 100,
        blake3: "blake3:aaa".to_string(),
    };
    let base_bin = UsedBinaryEntry {
        path: "/usr/bin/ruff".to_string(),
        size: 1000,
        mtime_ns: 200,
        blake3: "blake3:bbb".to_string(),
    };

    let chunk_a = CapsuleRecord {
        test_file: "tests/test_big.py".to_string(),
        passed: 3,
        failed: 0,
        skipped: 1,
        reruns: 1,
        flaky: 0,
        hermetic: true,
        is_partial_slice: false,
        live_nodes: Vec::new(),
        file_poisoned: false,
        touched_symbols: vec![("pkg/a.py".to_string(), "fn_a".to_string())],
        touched_modules: vec!["pkg/a.py".to_string()],
        data_reads: vec![base_read.clone()],
        used_binaries: vec![base_bin.clone()],
        volatile_env: BTreeMap::new(),
        has_volatile_env: false,
        cov_lines: cov_a,
        branch_arcs: br_a,
        dyn_reach: dyn_a,
        test_cases: vec![json!({"id": "test_1"})],
        cleared_lastfailed: vec!["tests/test_big.py::test_1".to_string()],
        phase_durations: vec![json!({"id": "test_1", "call": 0.1})],
        duration_ms: 12.5,
        collected_test_files: vec!["tests/test_big.py".to_string()],
    };
    let chunk_b = CapsuleRecord {
        test_file: "tests/test_big.py".to_string(),
        passed: 4,
        failed: 0,
        skipped: 0,
        reruns: 0,
        flaky: 1,
        hermetic: true,
        is_partial_slice: false,
        live_nodes: Vec::new(),
        file_poisoned: false,
        touched_symbols: vec![
            ("pkg/a.py".to_string(), "fn_a".to_string()),
            ("pkg/b.py".to_string(), "fn_b".to_string()),
        ],
        touched_modules: vec!["pkg/a.py".to_string(), "pkg/b.py".to_string()],
        data_reads: vec![base_read.clone()],
        used_binaries: vec![base_bin.clone()],
        volatile_env: BTreeMap::new(),
        has_volatile_env: false,
        cov_lines: cov_b,
        branch_arcs: br_b,
        dyn_reach: dyn_b,
        test_cases: vec![json!({"id": "test_2"})],
        cleared_lastfailed: vec!["tests/test_big.py::test_2".to_string()],
        phase_durations: vec![json!({"id": "test_2", "call": 0.2})],
        duration_ms: 7.5,
        collected_test_files: vec!["tests/test_big.py".to_string()],
    };

    let merged = merge_capsule_chunks(chunk_a.clone(), chunk_b.clone());
    assert!(merged.hermetic);
    assert_eq!(merged.passed, 7);
    assert_eq!(merged.skipped, 1);
    assert_eq!(merged.reruns, 1);
    assert_eq!(merged.flaky, 1);
    assert!((merged.duration_ms - 20.0).abs() < 1e-9);
    assert_eq!(merged.touched_symbols.len(), 2);
    assert_eq!(merged.touched_modules, vec!["pkg/a.py", "pkg/b.py"]);
    assert_eq!(merged.data_reads.len(), 1);
    assert_eq!(merged.used_binaries.len(), 1);
    assert_eq!(merged.cov_lines["pkg/a.py"], vec![2, 10, 20]);
    assert_eq!(merged.cov_lines["pkg/b.py"], vec![5]);
    assert_eq!(merged.branch_arcs["pkg/a.py"], vec![[1, 2], [2, -1]]);
    assert_eq!(
        merged.dyn_reach["tests/test_big.py"],
        vec!["pkg/a.py", "pkg/b.py"]
    );
    assert_eq!(merged.test_cases.len(), 2);
    assert_eq!(merged.phase_durations.len(), 2);

    // Conflicting `data_reads` digest marks merged capsule non-hermetic.
    let mut bad_read = chunk_b.clone();
    bad_read.data_reads[0].blake3 = "blake3:different".to_string();
    assert!(!merge_capsule_chunks(chunk_a.clone(), bad_read).hermetic);

    // Conflicting `used_binaries` digest marks merged capsule non-hermetic.
    let mut bad_bin = chunk_b;
    bad_bin.used_binaries[0].blake3 = "blake3:different".to_string();
    assert!(!merge_capsule_chunks(chunk_a, bad_bin).hermetic);
}

#[test]
fn allow_pure_binaries_config_hashing_and_invalidation() {
    let repo = TempRepo::new("pure_bins");
    repo.write(
        "pyproject.toml",
        "[tool.ryjin.replay]\nallow_pure_binaries = [\" /usr/local/bin/Ruff \", \"black\", \"ruff\", \"\"]\n",
    );
    repo.write("ruff.toml", "line-length = 100\n");
    repo.write(".ruff.toml", "indent-width = 4\n");

    let bins = read_replay_allow_pure_binaries(&repo.path);
    assert_eq!(bins, vec!["black", "ruff"]);

    let cfg_hashes = hash_config_files(&repo.path, None);
    assert!(cfg_hashes.contains_key("ruff.toml"));
    assert!(cfg_hashes.contains_key(".ruff.toml"));

    let fake_bin = repo.path.join("bin/ruff");
    repo.write("bin/ruff", "#!/bin/sh\necho v1\n");
    let bytes_v1 = fs::read(&fake_bin).unwrap();
    let digest_v1 = format!("blake3:{}", blake3::hash(&bytes_v1).to_hex());
    let meta_v1 = fs::metadata(&fake_bin).unwrap();
    let mtime_v1 = meta_v1
        .modified()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as i128;

    let entry = UsedBinaryEntry {
        path: fake_bin.to_string_lossy().into_owned(),
        size: meta_v1.len(),
        mtime_ns: mtime_v1,
        blake3: digest_v1,
    };
    assert!(used_binaries_fresh(std::slice::from_ref(&entry), &bins));

    // Removing `"ruff"` from `allow_pure_binaries` invalidates the cached binary.
    assert!(!used_binaries_fresh(
        std::slice::from_ref(&entry),
        &["black".to_string()]
    ));

    // Modifying the binary invalidates even when allowed.
    repo.write("bin/ruff", "#!/bin/sh\necho v2-modified\n");
    assert!(!used_binaries_fresh(&[entry], &bins));
}

#[test]
fn merge_and_persist_skips_aborted_runs_and_preserves_partial_file_capsules() {
    let repo = TempRepo::new("persist_partial");
    repo.write(
        "pyproject.toml",
        "[tool.pytest.ini_options]\ntestpaths = [\"tests\"]\n",
    );
    repo.write("tests/test_a.py", "def test_a():\n    assert True\n");
    repo.write(
        "tests/test_b.py",
        "def test_b1():\n    assert True\n\ndef test_b2():\n    assert True\n",
    );
    let mut settings = dummy_settings(&repo.path);
    settings.has_active_external_plugins = false;
    let py = Path::new(&repo.python);
    let py_files = vec!["test_*.py".to_string()];
    let cfg = RunConfig {
        replay_cache: true,
        ..RunConfig::default()
    };

    // 1. Save full-suite capsules via two LPT chunks for `test_b.py` and one for `test_a.py`.
    let plan1 = maybe_prepare_replay_plan(
        &repo.path,
        &cfg,
        &settings,
        py,
        &[],
        &[],
        &[],
        false,
        &py_files,
        None,
    )
    .unwrap();
    let cap_a = CapsuleRecord {
        test_file: "tests/test_a.py".to_string(),
        passed: 1,
        hermetic: true,
        ..CapsuleRecord::default()
    };
    let cap_b_chunk1 = CapsuleRecord {
        test_file: "tests/test_b.py".to_string(),
        passed: 1,
        hermetic: true,
        ..CapsuleRecord::default()
    };
    let cap_b_chunk2 = CapsuleRecord {
        test_file: "tests/test_b.py".to_string(),
        passed: 1,
        hermetic: true,
        ..CapsuleRecord::default()
    };
    let mut resp1 = json!({
        "passed": 3,
        "failed": 0,
        "skipped": 0,
        "replay_capsules": [cap_a, cap_b_chunk1, cap_b_chunk2],
    });
    merge_and_persist_replay_response(&repo.path, plan1, &mut resp1);

    // 2. Mixed shard (`tests/test_a.py` + `tests/test_b.py::test_b1`) hits `test_a.py` and
    //    ignores incoming partial capsule for `test_b.py`, keeping its 2-pass whole capsule.
    let plan2 = maybe_prepare_replay_plan(
        &repo.path,
        &cfg,
        &settings,
        py,
        &[
            "tests/test_a.py".to_string(),
            "tests/test_b.py::test_b1".to_string(),
        ],
        &[],
        &[],
        false,
        &py_files,
        None,
    )
    .unwrap();
    assert_eq!(plan2.replay_hits, 1);
    assert_eq!(plan2.dirty_test_files, vec!["tests/test_b.py::test_b1"]);
    let partial_cap_b = CapsuleRecord {
        test_file: "tests/test_b.py".to_string(),
        passed: 1,
        hermetic: false,
        ..CapsuleRecord::default()
    };
    let mut resp2 = json!({
        "passed": 1,
        "failed": 0,
        "skipped": 0,
        "replay_capsules": [partial_cap_b],
    });
    merge_and_persist_replay_response(&repo.path, plan2, &mut resp2);
    assert_eq!(resp2["passed"].as_u64(), Some(2));

    // 3. Subsequent full run of `tests/test_b.py` still hits the preserved 2-pass whole capsule!
    let plan3 = maybe_prepare_replay_plan(
        &repo.path,
        &cfg,
        &settings,
        py,
        &["tests/test_b.py".to_string()],
        &[],
        &[],
        false,
        &py_files,
        None,
    )
    .unwrap();
    assert_eq!(plan3.replay_hits, 1);
    assert!(plan3.dirty_test_files.is_empty());
    assert_eq!(plan3.replayed_capsules[0].passed, 2);

    // 4. Aborted run with `session_exit_code` or `maxfail_reached` does not overwrite store.
    let mut aborted_resp = json!({
        "passed": 0,
        "failed": 1,
        "skipped": 0,
        "maxfail_reached": true,
        "session_exit_code": 2,
        "replay_capsules": [CapsuleRecord {
            test_file: "tests/test_b.py".to_string(),
            passed: 0,
            failed: 1,
            hermetic: false,
            ..CapsuleRecord::default()
        }],
    });
    let plan4 = maybe_prepare_replay_plan(
        &repo.path,
        &cfg,
        &settings,
        py,
        &["tests/test_b.py".to_string()],
        &[],
        &[],
        false,
        &py_files,
        None,
    )
    .unwrap();
    merge_and_persist_replay_response(&repo.path, plan4, &mut aborted_resp);

    let plan5 = maybe_prepare_replay_plan(
        &repo.path,
        &cfg,
        &settings,
        py,
        &["tests/test_b.py".to_string()],
        &[],
        &[],
        false,
        &py_files,
        None,
    )
    .unwrap();
    assert_eq!(plan5.replay_hits, 1);
}

#[test]
fn end_to_end_volatile_ci_env_and_space_separated_cov_with_empty_report() {
    let repo = TempRepo::new("e2e_cli_replay");
    repo.write(
        "pyproject.toml",
        "[tool.pytest.ini_options]\ntestpaths = [\"tests\"]\n",
    );
    repo.write("pkg/__init__.py", "");
    repo.write("pkg/calc.py", "def add(a, b):\n    return a + b\n");
    repo.write(
        "tests/test_calc.py",
        "from pkg.calc import add\n\ndef test_add():\n    assert add(2, 3) == 5\n",
    );
    repo.write(
        "tests/test_other.py",
        "def test_ok():\n    assert 1 + 1 == 2\n\ndef test_ok2():\n    assert 2 + 2 == 4\n",
    );

    // Space-separated `--cov pkg --cov tests --cov-report=` writes `.coverage` with no term table.
    let cov_out = repo.run(&[
        "--cold",
        "-n",
        "1",
        "--cov",
        "pkg",
        "--cov",
        "tests",
        "--cov-report=",
    ]);
    assert!(
        cov_out.status.success(),
        "space-separated --cov run failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&cov_out.stdout),
        String::from_utf8_lossy(&cov_out.stderr)
    );
    assert!(
        repo.path.join(".coverage").is_file(),
        "expected .coverage datafile to be written"
    );
    let cov_stdout = String::from_utf8_lossy(&cov_out.stdout);
    assert!(
        !cov_stdout.contains("Stmts   Miss  Cover"),
        "expected empty --cov-report= to suppress terminal coverage table:\n{cov_stdout}"
    );

    // Replay cache warm under CI env #1 -> full hit under CI env #2 with volatile vars changed
    // and `--inline-snapshot=disable`.
    let r1 = repo.run_with_env(
        &[
            "--cold",
            "-n",
            "1",
            "--replay-cache",
            "--inline-snapshot=disable",
            "--llm",
        ],
        &[
            ("CI", "true"),
            ("GITHUB_RUN_ID", "111"),
            ("RUNNER_TEMP", "/tmp/runner_a"),
            ("COVERAGE_FILE", ".coverage.shard1"),
        ],
    );
    assert!(
        r1.status.success(),
        "first replay run failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&r1.stdout),
        String::from_utf8_lossy(&r1.stderr)
    );
    let s1 = parse_llm_summary(&r1.stdout);
    assert_eq!(s1["passed"].as_u64(), Some(3));
    assert_eq!(s1["replay_hits"].as_u64(), Some(0));

    let r2 = repo.run_with_env(
        &[
            "--cold",
            "-n",
            "1",
            "--replay-cache",
            "--inline-snapshot=disable",
            "--llm",
        ],
        &[
            ("CI", "1"),
            ("GITHUB_RUN_ID", "222"),
            ("RUNNER_TEMP", "/tmp/runner_b"),
            ("COVERAGE_FILE", ".coverage.shard2"),
        ],
    );
    assert!(
        r2.status.success(),
        "second replay run failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&r2.stdout),
        String::from_utf8_lossy(&r2.stderr)
    );
    let s2 = parse_llm_summary(&r2.stdout);
    assert_eq!(s2["passed"].as_u64(), Some(3));
    assert_eq!(s2["replay_hits"].as_u64(), Some(2));
    assert_eq!(s2["replay_misses"].as_u64(), Some(0));

    // Mixed shard run (`tests/test_calc.py` whole + `tests/test_other.py::test_ok`) hits `test_calc.py`
    // and runs `test_other.py::test_ok` live without clobbering `test_other.py`'s whole capsule.
    let r3 = repo.run(&[
        "--cold",
        "-n",
        "1",
        "--replay-cache",
        "--inline-snapshot=disable",
        "--llm",
        "tests/test_calc.py",
        "tests/test_other.py::test_ok",
    ]);
    assert!(
        r3.status.success(),
        "mixed shard run failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&r3.stdout),
        String::from_utf8_lossy(&r3.stderr)
    );
    let s3 = parse_llm_summary(&r3.stdout);
    assert_eq!(s3["passed"].as_u64(), Some(2));
    assert_eq!(s3["replay_hits"].as_u64(), Some(1));
    assert_eq!(s3["replay_misses"].as_u64(), Some(1));

    // Full run of `tests/test_other.py` still hits its preserved whole-file capsule (2 passed).
    let r4 = repo.run(&[
        "--cold",
        "-n",
        "1",
        "--replay-cache",
        "--inline-snapshot=disable",
        "--llm",
        "tests/test_other.py",
    ]);
    assert!(
        r4.status.success(),
        "preserved capsule run failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&r4.stdout),
        String::from_utf8_lossy(&r4.stderr)
    );
    let s4 = parse_llm_summary(&r4.stdout);
    assert_eq!(s4["passed"].as_u64(), Some(2));
    assert_eq!(s4["replay_hits"].as_u64(), Some(1));
    assert_eq!(s4["replay_misses"].as_u64(), Some(0));
}

#[test]
fn p1_regressions_env_reads_canonical_partials_test_part_and_decode_fail_closed() {
    // 1. Test reading `os.getenv("CI")` invalidates replay when `CI` changes.
    let env_repo = TempRepo::new("ci_env_read");
    env_repo.write(
        "pyproject.toml",
        "[tool.pytest.ini_options]\ntestpaths = [\"tests\"]\n",
    );
    env_repo.write(
        "tests/test_env.py",
        "import os\n\ndef test_not_ci():\n    assert os.getenv('CI') != 'true'\n",
    );
    let e1 = env_repo.run_with_env(
        &["--cold", "-n", "1", "--replay-cache", "--llm"],
        &[("CI", "false")],
    );
    assert!(e1.status.success());
    let e2 = env_repo.run_with_env(
        &["--cold", "-n", "1", "--replay-cache", "--llm"],
        &[("CI", "true")],
    );
    assert!(
        !e2.status.success(),
        "CI=true must re-execute and fail instead of replaying"
    );

    // 2. Relative `..` in partial target canonicalizes cleanly and never clobbers whole-file capsule.
    let canon_repo = TempRepo::new("canon_partial");
    canon_repo.write(
        "pyproject.toml",
        "[tool.pytest.ini_options]\ntestpaths = [\"tests\"]\n",
    );
    canon_repo.write("tests/test_a.py", "def test_a():\n    assert True\n");
    canon_repo.write(
        "tests/test_b.py",
        "def test_b1():\n    assert True\n\ndef test_b2():\n    assert False\n",
    );
    let c1 = canon_repo.run(&[
        "--cold",
        "-n",
        "1",
        "--replay-cache",
        "--llm",
        "tests/test_a.py",
        "tests/../tests/test_b.py::test_b1",
    ]);
    assert!(c1.status.success());
    let c2 = canon_repo.run(&[
        "--cold",
        "-n",
        "1",
        "--replay-cache",
        "--llm",
        "tests/test_b.py",
    ]);
    assert!(
        !c2.status.success(),
        "canonical partial target must not cache whole file"
    );

    // 3. Unrecognized `--test-part=1/2` disables replay fail-closed.
    let settings = dummy_settings(&canon_repo.path);
    let py = Path::new(&canon_repo.python);
    let py_files = vec!["test_*.py".to_string()];
    let bad_part_cfg = RunConfig {
        replay_cache: true,
        extra_cli_args: vec!["--test-part=1/2".to_string()],
        ..RunConfig::default()
    };
    assert!(
        maybe_prepare_replay_plan(
            &canon_repo.path,
            &bad_part_cfg,
            &settings,
            py,
            &[],
            &[],
            &[],
            false,
            &py_files,
            None,
        )
        .is_none()
    );

    // 4. Undecodable chunk in `replay_capsules` skips persisting partial store state.
    let dec_repo = TempRepo::new("decode_fail_closed");
    dec_repo.write(
        "pyproject.toml",
        "[tool.pytest.ini_options]\ntestpaths = [\"tests\"]\n",
    );
    dec_repo.write("tests/test_x.py", "def test_x():\n    assert True\n");
    let dec_settings = dummy_settings(&dec_repo.path);
    let dec_cfg = RunConfig {
        replay_cache: true,
        ..RunConfig::default()
    };
    let dec_plan = maybe_prepare_replay_plan(
        &dec_repo.path,
        &dec_cfg,
        &dec_settings,
        py,
        &[],
        &[],
        &[],
        false,
        &py_files,
        None,
    )
    .unwrap();
    let mut bad_resp = json!({
        "passed": 1,
        "failed": 0,
        "skipped": 0,
        "replay_capsules": [
            CapsuleRecord {
                test_file: "tests/test_x.py".to_string(),
                passed: 1,
                hermetic: true,
                ..CapsuleRecord::default()
            },
            {"not_a_capsule": true}
        ]
    });
    merge_and_persist_replay_response(&dec_repo.path, dec_plan, &mut bad_resp);
    let check_plan = maybe_prepare_replay_plan(
        &dec_repo.path,
        &dec_cfg,
        &dec_settings,
        py,
        &[],
        &[],
        &[],
        false,
        &py_files,
        None,
    )
    .unwrap();
    assert_eq!(check_plan.replay_hits, 0);

    // 5. Negative pre-epoch `mtime_ns` deserializes cleanly into `i128`.
    let pre_epoch: DataReadEntry = serde_json::from_value(json!({
        "rel_path": "old.dat",
        "size": 1,
        "mtime_ns": -123456789i64,
        "blake3": "blake3:00"
    }))
    .unwrap();
    assert_eq!(pre_epoch.mtime_ns, -123456789);
}
