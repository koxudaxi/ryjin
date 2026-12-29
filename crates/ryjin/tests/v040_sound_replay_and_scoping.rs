//! Tests for sound replay cache invalidation, BLAKE2b fallback, read-only `os.open`
//! tracking, target-scoped external import closure, C-extension prewarm scoping,
//! and subprocess zygote first-party / coverage-source isolation.

use heki_env::environment::{ModuleInit, NativeExtension};
use ryjin::prefetch::{
    collect_target_scoped_external_imports, compute_prewarm_cexts_scoped,
    matches_single_phase_import,
};
use ryjin::replay_cache::{
    DataReadEntry, blake2b_256_hex, data_reads_fresh, fingerprint_module_source,
};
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
        let path = std::env::temp_dir().join(format!(
            "ryjin_v040_s3_{prefix}_{}_{id}",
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

    fn run(&self, args: &[&str]) -> std::process::Output {
        self.run_with_env(args, &[])
    }

    fn run_with_env(&self, args: &[&str], envs: &[(&str, &str)]) -> std::process::Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ryjin"));
        cmd.arg("--root")
            .arg(&self.path)
            .args(args)
            .current_dir(&self.path)
            .stdin(Stdio::null());
        for (k, v) in envs {
            cmd.env(k, v);
        }
        cmd.output().expect("failed to execute ryjin")
    }

    fn has_module(&self, mod_name: &str) -> bool {
        Command::new(&self.python)
            .args([
                "-c",
                &format!("import importlib.util, sys; sys.exit(0 if importlib.util.find_spec({mod_name:?}) else 1)"),
            ])
            .status()
            .is_ok_and(|s| s.success())
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn parse_llm_summary(stdout: &str) -> Value {
    stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|v| v.get("t").and_then(Value::as_str) == Some("summary"))
        .unwrap_or_else(|| panic!("missing --llm summary line in stdout:\n{stdout}"))
}

#[test]
fn conftest_comment_only_edit_preserves_replay_hits_and_logic_edit_invalidates() {
    let repo = TempRepo::new("conftest_sem");
    repo.write(
        "pyproject.toml",
        "[tool.pytest.ini_options]\ntestpaths = [\"tests\"]\n",
    );
    repo.write(
        "tests/conftest.py",
        r#"import pytest

def helper_base():
    return 40

@pytest.fixture
def answer():
    return helper_base() + 2
"#,
    );
    repo.write(
        "tests/test_fixture_consumer.py",
        "def test_answer(answer):\n    assert answer == 42\n",
    );

    let r1 = repo.run(&[
        "--cold",
        "--python",
        &repo.python,
        "--replay-cache",
        "--llm",
    ]);
    assert!(
        r1.status.success(),
        "r1 stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&r1.stdout),
        String::from_utf8_lossy(&r1.stderr)
    );
    let s1 = parse_llm_summary(&String::from_utf8_lossy(&r1.stdout));
    assert_eq!(s1["replay_misses"], 1, "r1 summary: {s1}");

    // Comment-only and whitespace edit in conftest.py must preserve replay hits.
    repo.write(
        "tests/conftest.py",
        r#"# Top-level explanatory comment in conftest.py
import pytest


def helper_base():
    # Comment inside undecorated helper
    return 40


@pytest.fixture
def answer():
    # Comment inside fixture body
    return helper_base() + 2
"#,
    );
    let r2 = repo.run(&[
        "--cold",
        "--python",
        &repo.python,
        "--replay-cache",
        "--llm",
    ]);
    assert!(
        r2.status.success(),
        "r2 stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&r2.stdout),
        String::from_utf8_lossy(&r2.stderr)
    );
    let s2 = parse_llm_summary(&String::from_utf8_lossy(&r2.stdout));
    assert!(
        s2["replay_hits"].as_u64().unwrap_or(0) > 0,
        "expected conftest.py comment-only edit to keep replay hits > 0: {s2}"
    );
    assert_eq!(s2["replay_misses"], 0, "r2 summary: {s2}");
    assert_eq!(s2["backend"], "replay-cache", "r2 summary: {s2}");

    // Semantic edit in conftest.py fixture helper must invalidate replay and fail the test.
    repo.write(
        "tests/conftest.py",
        r#"import pytest

def helper_base():
    return 97

@pytest.fixture
def answer():
    return helper_base() + 2
"#,
    );
    let r3 = repo.run(&[
        "--cold",
        "--python",
        &repo.python,
        "--replay-cache",
        "--llm",
    ]);
    assert!(
        !r3.status.success(),
        "expected semantic conftest.py edit to invalidate replay cache: {}",
        String::from_utf8_lossy(&r3.stdout)
    );
}

#[test]
fn unmocked_nondeterministic_tests_denied_replay_while_deterministic_replays() {
    // Unit-level verification of hazard flags on mocked vs unmocked modules.
    let fp_rng = fingerprint_module_source(
        "import random\ndef test_r():\n    assert 0.0 <= random.random() <= 1.0\n",
    );
    assert!(fp_rng.uses_unmocked_nondeterminism);
    let fp_time =
        fingerprint_module_source("import time\ndef test_t():\n    assert time.time() > 0\n");
    assert!(fp_time.uses_unmocked_nondeterminism);
    let fp_mocked = fingerprint_module_source(
        "import time\ndef test_t(monkeypatch):\n    monkeypatch.setattr(time, 'time', lambda: 1.0)\n    assert time.time() == 1.0\n",
    );
    assert!(!fp_mocked.uses_unmocked_nondeterminism);
    let fp_unrelated_mp = fingerprint_module_source(
        "import random\ndef test_r(monkeypatch):\n    monkeypatch.setattr('os.sep', '/')\n    assert 0.0 <= random.random() <= 1.0\n",
    );
    assert!(
        fp_unrelated_mp.uses_unmocked_nondeterminism,
        "unrelated monkeypatch must not allow replay of random.random()"
    );
    let fp_det = fingerprint_module_source("def test_det():\n    assert 1 + 1 == 2\n");
    assert!(!fp_det.uses_unmocked_nondeterminism);

    let repo = TempRepo::new("nondet_deny");
    repo.write(
        "pyproject.toml",
        "[tool.pytest.ini_options]\ntestpaths = [\"tests\"]\n",
    );
    repo.write(
        "tests/test_det.py",
        "def test_det():\n    assert 2 + 2 == 4\n",
    );
    repo.write(
        "tests/test_rng.py",
        "import random\ndef test_rng():\n    assert 0.0 <= random.random() <= 1.0\n",
    );
    repo.write(
        "tests/test_time.py",
        "import time\ndef test_time():\n    assert time.time() > 0\n",
    );

    let r1 = repo.run(&[
        "--cold",
        "--python",
        &repo.python,
        "--replay-cache",
        "--llm",
    ]);
    assert!(
        r1.status.success(),
        "r1 stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&r1.stdout),
        String::from_utf8_lossy(&r1.stderr)
    );
    let s1 = parse_llm_summary(&String::from_utf8_lossy(&r1.stdout));
    assert_eq!(s1["passed"], 3, "r1 summary: {s1}");

    // Second run with zero edits: only deterministic test_det.py replays; rng & time re-run.
    let r2 = repo.run(&[
        "--cold",
        "--python",
        &repo.python,
        "--replay-cache",
        "--llm",
    ]);
    assert!(
        r2.status.success(),
        "r2 stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&r2.stdout),
        String::from_utf8_lossy(&r2.stderr)
    );
    let s2 = parse_llm_summary(&String::from_utf8_lossy(&r2.stdout));
    assert_eq!(s2["passed"], 3, "r2 summary: {s2}");
    assert_eq!(
        s2["replay_hits"], 1,
        "expected only test_det.py to replay: {s2}"
    );
    assert_eq!(
        s2["replay_misses"], 2,
        "expected unmocked rng and time modules to be denied replay: {s2}"
    );

    // Targeted run on non-deterministic module alone must have replay_hits == 0.
    let r3 = repo.run(&[
        "--cold",
        "--python",
        &repo.python,
        "--replay-cache",
        "--llm",
        "tests/test_rng.py",
    ]);
    assert!(r3.status.success());
    let r4 = repo.run(&[
        "--cold",
        "--python",
        &repo.python,
        "--replay-cache",
        "--llm",
        "tests/test_rng.py",
    ]);
    assert!(r4.status.success());
    let s4 = parse_llm_summary(&String::from_utf8_lossy(&r4.stdout));
    assert_eq!(
        s4["replay_hits"], 0,
        "unmocked random test must never replay: {s4}"
    );
}

#[test]
fn blake2b_fallback_matches_stdlib_and_invalidates_on_data_mutation() {
    let repo = TempRepo::new("blake2b_fallback");

    // Verify pure-Rust blake2b_256_hex matches Python hashlib.blake2b(digest_size=32) across block boundaries.
    let vectors: Vec<Vec<u8>> = vec![
        b"".to_vec(),
        b"abc".to_vec(),
        vec![b'x'; 128],
        vec![b'y'; 129],
        (0u8..=255u8).cycle().take(300).collect(),
    ];
    let py_check = Command::new(&repo.python)
        .args([
            "-c",
            "import hashlib, json; vecs = [b'', b'abc', b'x'*128, b'y'*129, bytes([i % 256 for i in range(300)])]; print(json.dumps([hashlib.blake2b(v, digest_size=32).hexdigest() for v in vecs]))",
        ])
        .output()
        .expect("run python blake2b check");
    assert!(py_check.status.success());
    let expected: Vec<String> = serde_json::from_slice(&py_check.stdout).unwrap();
    for (vec, exp) in vectors.iter().zip(expected.iter()) {
        assert_eq!(&blake2b_256_hex(vec), exp, "mismatch for len={}", vec.len());
    }

    // Unit-test data_reads_fresh with blake3:, legacy unprefixed blake3, and blake2b:.
    let payload = b"sample-data-payload-123";
    repo.write("data/sample.bin", std::str::from_utf8(payload).unwrap());
    let b3_hex = blake3::hash(payload).to_hex().to_string();
    let b2_hex = blake2b_256_hex(payload);

    for digest in [
        format!("blake3:{b3_hex}"),
        b3_hex.clone(),
        format!("blake2b:{b2_hex}"),
    ] {
        // Force digest path by giving size=0, mtime_ns=0.
        let entry = DataReadEntry {
            rel_path: "data/sample.bin".to_string(),
            size: 0,
            mtime_ns: 0,
            blake3: digest.clone(),
            mode: None,
        };
        assert!(
            data_reads_fresh(&repo.path, std::slice::from_ref(&entry)),
            "expected matching digest {digest} to be fresh"
        );
    }
    repo.write("data/sample.bin", "mutated-data-payload-456");
    for digest in [
        format!("blake3:{b3_hex}"),
        b3_hex,
        format!("blake2b:{b2_hex}"),
    ] {
        let entry = DataReadEntry {
            rel_path: "data/sample.bin".to_string(),
            size: 0,
            mtime_ns: 0,
            blake3: digest.clone(),
            mode: None,
        };
        assert!(
            !data_reads_fresh(&repo.path, std::slice::from_ref(&entry)),
            "expected mutated file to invalidate digest {digest}"
        );
    }

    // End-to-end replay test simulating missing optional `blake3` via sys.modules["blake3"] = None.
    repo.write(
        "pyproject.toml",
        "[tool.pytest.ini_options]\ntestpaths = [\"tests\"]\n",
    );
    repo.write("data/cfg.txt", "version=1\n");
    repo.write(
        "tests/conftest.py",
        "import sys\nsys.modules['blake3'] = None\n",
    );
    repo.write(
        "tests/test_data_blake2b.py",
        r#"from pathlib import Path

def test_reads_cfg():
    assert Path("data/cfg.txt").read_text(encoding="utf-8").strip() == "version=1"
"#,
    );

    let r1 = repo.run(&[
        "--cold",
        "--python",
        &repo.python,
        "--replay-cache",
        "--llm",
    ]);
    assert!(
        r1.status.success(),
        "r1 stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&r1.stdout),
        String::from_utf8_lossy(&r1.stderr)
    );
    let cache_txt = fs::read_to_string(repo.path.join(".ryjin_cache/replay_v1.json")).unwrap();
    assert!(
        cache_txt.contains("blake2b:"),
        "expected blake2b: prefixed digest in replay cache when blake3 is unavailable:\n{cache_txt}"
    );

    // Bump mtime with identical contents so Rust verifies the blake2b: digest directly.
    let cfg_path = repo.path.join("data/cfg.txt");
    let new_mtime = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
    fs::File::options()
        .write(true)
        .open(&cfg_path)
        .unwrap()
        .set_modified(new_mtime)
        .unwrap();
    let r2 = repo.run(&[
        "--cold",
        "--python",
        &repo.python,
        "--replay-cache",
        "--llm",
    ]);
    assert!(
        r2.status.success(),
        "r2 stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&r2.stdout),
        String::from_utf8_lossy(&r2.stderr)
    );
    let s2 = parse_llm_summary(&String::from_utf8_lossy(&r2.stdout));
    assert_eq!(
        s2["replay_hits"], 1,
        "expected blake2b digest match on mtime bump to replay: {s2}"
    );

    // Mutate data file -> must invalidate replay and fail the assertion.
    repo.write("data/cfg.txt", "version=2\n");
    let r3 = repo.run(&[
        "--cold",
        "--python",
        &repo.python,
        "--replay-cache",
        "--llm",
    ]);
    assert!(
        !r3.status.success(),
        "expected mutated data file to invalidate blake2b replay cache: {}",
        String::from_utf8_lossy(&r3.stdout)
    );
}

#[test]
fn readonly_os_open_recorded_in_data_reads_and_invalidates_on_edit() {
    let repo = TempRepo::new("os_open_ro");
    repo.write(
        "pyproject.toml",
        "[tool.pytest.ini_options]\ntestpaths = [\"tests\"]\n",
    );
    repo.write("data/raw.txt", "expected-token");
    repo.write(
        "tests/test_os_open.py",
        r#"import os

def test_low_level_os_open_readonly():
    fd = os.open("data/raw.txt", os.O_RDONLY)
    try:
        content = os.read(fd, 64)
    finally:
        os.close(fd)
    assert content == b"expected-token"
"#,
    );

    let r1 = repo.run(&[
        "--cold",
        "--python",
        &repo.python,
        "--replay-cache",
        "--llm",
    ]);
    assert!(
        r1.status.success(),
        "r1 stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&r1.stdout),
        String::from_utf8_lossy(&r1.stderr)
    );
    let cache_txt = fs::read_to_string(repo.path.join(".ryjin_cache/replay_v1.json")).unwrap();
    assert!(
        cache_txt.contains("data/raw.txt"),
        "expected data/raw.txt in replay data_reads:\n{cache_txt}"
    );

    let r2 = repo.run(&[
        "--cold",
        "--python",
        &repo.python,
        "--replay-cache",
        "--llm",
    ]);
    assert!(r2.status.success());
    let s2 = parse_llm_summary(&String::from_utf8_lossy(&r2.stdout));
    assert_eq!(
        s2["replay_hits"], 1,
        "expected unchanged os.open read-only test to replay: {s2}"
    );

    // Edit data/raw.txt -> replay must invalidate and test must fail.
    repo.write("data/raw.txt", "mutated-token");
    let r3 = repo.run(&[
        "--cold",
        "--python",
        &repo.python,
        "--replay-cache",
        "--llm",
    ]);
    assert!(
        !r3.status.success(),
        "expected edit to os.open read-only data file to invalidate replay: {}",
        String::from_utf8_lossy(&r3.stdout)
    );
}

#[test]
fn target_scoped_external_imports_isolate_unrelated_cext_and_rank_fan_in() {
    let repo = TempRepo::new("target_scope");
    repo.write(
        "pyproject.toml",
        "[project]\nname = \"scoped_app\"\nversion = \"0.1.0\"\n",
    );
    repo.write("conftest.py", "import conftest_ext\n");
    repo.write("src/scoped_app/__init__.py", "");
    repo.write(
        "src/scoped_app/shared.py",
        "import popular_ext\nimport mid_ext\n",
    );
    repo.write("src/scoped_app/extra.py", "import popular_ext\n");
    repo.write(
        "tests/pure/test_p.py",
        r#"import popular_ext
from scoped_app import shared, extra

def test_pure():
    assert shared is not None and extra is not None
"#,
    );
    repo.write(
        "tests/unrelated_cext/test_u.py",
        r#"import legacy_single_phase_ext

def test_unrelated():
    assert legacy_single_phase_ext is not None
"#,
    );

    let pure_imports = collect_target_scoped_external_imports(
        &repo.path,
        None,
        &["tests/pure/test_p.py".to_string()],
        &["active_plugin_ext.plugin".to_string()],
    );
    assert_eq!(
        pure_imports.get("popular_ext"),
        Some(&3),
        "{pure_imports:?}"
    );
    assert_eq!(pure_imports.get("mid_ext"), Some(&1), "{pure_imports:?}");
    assert_eq!(
        pure_imports.get("conftest_ext"),
        Some(&1),
        "root enclosing conftest.py should be in closure: {pure_imports:?}"
    );
    assert_eq!(
        pure_imports.get("active_plugin_ext"),
        Some(&1),
        "active plugin mod should be included: {pure_imports:?}"
    );
    assert!(
        !pure_imports.contains_key("legacy_single_phase_ext"),
        "unrelated test dir must NOT leak into pure target closure: {pure_imports:?}"
    );
    assert!(
        !pure_imports.contains_key("scoped_app"),
        "first-party package must NOT appear in external imports: {pure_imports:?}"
    );

    let synthetic_sp = vec![NativeExtension {
        module: "legacy_single_phase_ext".to_string(),
        path: PathBuf::from("legacy_single_phase_ext.so"),
        init: ModuleInit::SinglePhase,
    }];
    let pure_keys: Vec<String> = pure_imports.into_keys().collect();
    assert!(
        matches_single_phase_import(&pure_keys, &synthetic_sp).is_empty(),
        "pure target must not be downgraded by unrelated single-phase C-ext"
    );

    let unrelated_imports = collect_target_scoped_external_imports(
        &repo.path,
        None,
        &["tests/unrelated_cext/test_u.py".to_string()],
        &[],
    );
    assert!(unrelated_imports.contains_key("legacy_single_phase_ext"));
    let unrelated_keys: Vec<String> = unrelated_imports.into_keys().collect();
    assert_eq!(
        matches_single_phase_import(&unrelated_keys, &synthetic_sp),
        vec!["legacy_single_phase_ext".to_string()]
    );

    // Verify typed dep_graph_v3.json snapshot reading works without re-parsing.
    let v3_repo = TempRepo::new("dep_graph_v3_read");
    v3_repo.write(
        ".ryjin_cache/dep_graph_v3.json",
        r#"{
  "source_roots": [],
  "nodes": [
    {
      "module_name": "tests.test_cached",
      "rel_path": "tests/test_cached.py",
      "is_package": false,
      "is_conftest": false,
      "runtime_imports": [
        { "module": "cached_ext", "imported_name": "cached_ext", "level": 0, "is_from": false }
      ]
    },
    {
      "module_name": "tests.test_other",
      "rel_path": "tests/test_other.py",
      "is_package": false,
      "is_conftest": false,
      "runtime_imports": [
        { "module": "other_ext", "imported_name": "other_ext", "level": 0, "is_from": false }
      ]
    }
  ]
}"#,
    );
    let v3_imports = collect_target_scoped_external_imports(
        &v3_repo.path,
        None,
        &["tests/test_cached.py".to_string()],
        &[],
    );
    assert_eq!(v3_imports.get("cached_ext"), Some(&1), "{v3_imports:?}");
    assert!(
        !v3_imports.contains_key("other_ext"),
        "dep_graph_v3.json scoping should isolate unrelated node: {v3_imports:?}"
    );

    // Verify cov_sources excludes covered third-party C-extension from prewarm list.
    if repo.has_module("pydantic") && repo.has_module("pydantic_core") {
        let cov_repo = TempRepo::new("cov_prewarm_excl");
        cov_repo.write(
            "pyproject.toml",
            "[project]\nname = \"demo_cov\"\nversion = \"0.1.0\"\n",
        );
        cov_repo.write("tests/test_p.py", "import pydantic\n");
        let all = compute_prewarm_cexts_scoped(
            &cov_repo.path,
            Some(Path::new(&cov_repo.python)),
            &["tests/test_p.py".to_string()],
            &[],
            &[],
        );
        assert!(
            all.iter().any(|m| m == "pydantic_core"),
            "expected pydantic_core in unscoped cov prewarm: {all:?}"
        );
        let excluded = compute_prewarm_cexts_scoped(
            &cov_repo.path,
            Some(Path::new(&cov_repo.python)),
            &["tests/test_p.py".to_string()],
            &["pydantic_core".to_string()],
            &[],
        );
        assert!(
            !excluded.iter().any(|m| m == "pydantic_core"),
            "cov_sources package must be excluded from prewarm_cexts: {excluded:?}"
        );
    }
}

#[test]
fn zygote_never_preimports_first_party_or_cov_sources_and_preserves_deprecation_warnings() {
    let repo = TempRepo::new("zygote_isolation");
    let py_pkg_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("python");

    repo.write(
        "pyproject.toml",
        r#"[project]
name = "warn-demo"
version = "0.1.0"
dependencies = [
    "warn-demo>=0.1",
    "covpkg>=0.1",
    "flat_first_party>=0.1",
    "env_fp_pkg>=0.1",
    "json>=0.0",
]

[tool.pytest.ini_options]
pythonpath = ["src"]
testpaths = ["tests"]
"#,
    );
    repo.write("flat_first_party.py", "X = 1\n");
    repo.write("src/warn_demo/__init__.py", "INIT_FLAG = True\n");
    repo.write(
        "src/warn_demo/deprecated_lazy.py",
        r#"import warnings
warnings.warn("warn_demo_deprecated_import_marker", DeprecationWarning, stacklevel=2)
VALUE = 123
"#,
    );

    // Direct Python unit check of `_discover_third_party_deps`, `_discover_project_preimports`,
    // and live `deps` / `deps_hs0` fork-server loaded-module sets.
    let probe = format!(
        r#"
import json, os, sys
from pathlib import Path

sys.path.insert(0, {py_pkg_dir:?})
os.environ["RYJIN_COV_SOURCES"] = "covpkg,src/warn_demo"
os.environ["RYJIN_SUBPROC_FIRST_PARTY"] = "env_fp_pkg"

from ryjin import _subproc_zygote as sz

root = Path({root:?})
deps = sz._discover_third_party_deps(root, cov_sources=["covpkg"])
for forbidden in ("warn_demo", "covpkg", "flat_first_party", "env_fp_pkg"):
    assert forbidden not in deps, f"{{forbidden}} leaked into _discover_third_party_deps: {{deps}}"

pre = sz._discover_project_preimports(
    root,
    prewarm_cexts=["warn_demo", "covpkg", "flat_first_party", "env_fp_pkg"],
    allow_project_scripts=False,
    cov_sources=["covpkg"],
)
for forbidden in ("warn_demo", "covpkg", "flat_first_party", "env_fp_pkg"):
    assert forbidden not in pre, f"{{forbidden}} leaked into _discover_project_preimports: {{pre}}"

if sz.is_supported():
    mgr = sz.SubprocZygoteManager(
        root,
        enabled=True,
        prewarm_cexts=["warn_demo", "covpkg"],
        cov_sources=["covpkg", "src/warn_demo"],
    )
    try:
        for layer in ("deps", "deps_hs0"):
            sock_p = mgr._ensure_layer_locked(layer, allow_project_scripts=False)
            assert sock_p, f"failed to start {{layer}} fork-server"
            mods = json.loads(Path(f"{{sock_p}}.mods").read_text(encoding="utf-8"))
            for forbidden in ("warn_demo", "covpkg", "flat_first_party", "env_fp_pkg"):
                assert forbidden not in mods, f"{{forbidden}} pre-imported in {{layer}} layer: {{mods}}"
    finally:
        mgr.close()
print("PROBE_OK")
"#,
        py_pkg_dir = py_pkg_dir.to_string_lossy(),
        root = repo.path.to_string_lossy(),
    );
    let out = Command::new(&repo.python)
        .args(["-c", &probe])
        .output()
        .expect("run zygote discovery probe");
    assert!(
        out.status.success(),
        "probe stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("PROBE_OK"));

    // End-to-end ryjin test: import-time DeprecationWarning fires in both `deps` and `deps_hs0` layers.
    repo.write(
        "tests/test_import_warning.py",
        r#"import os
import subprocess
import sys

def _run_import_check(extra_env=None):
    env = dict(os.environ)
    src_dir = os.path.abspath("src")
    prev_pp = env.get("PYTHONPATH", "")
    env["PYTHONPATH"] = f"{src_dir}{os.pathsep}{prev_pp}" if prev_pp else src_dir
    if extra_env:
        env.update(extra_env)
    code = "import warn_demo.deprecated_lazy as m; print(m.VALUE)"
    return subprocess.run(
        [sys.executable, "-W", "default", "-c", code],
        capture_output=True,
        text=True,
        env=env,
        check=True,
    )

def test_deprecation_warning_in_deps_layer():
    res = _run_import_check()
    assert res.stdout.strip() == "123", res.stdout
    assert "warn_demo_deprecated_import_marker" in res.stderr, res.stderr

def test_deprecation_warning_in_deps_hs0_layer():
    res = _run_import_check({"PYTHONHASHSEED": "0"})
    assert res.stdout.strip() == "123", res.stdout
    assert "warn_demo_deprecated_import_marker" in res.stderr, res.stderr
"#,
    );

    let run = repo.run(&["--cold", "--python", &repo.python, "--llm"]);
    assert!(
        run.status.success(),
        "run stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    let summary = parse_llm_summary(&String::from_utf8_lossy(&run.stdout));
    assert_eq!(summary["passed"], 2, "summary: {summary}");
    assert_eq!(summary["failed"], 0, "summary: {summary}");
}
