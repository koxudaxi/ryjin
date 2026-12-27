use serde_json::Value;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn ryjin_bin() -> &'static str {
    env!("CARGO_BIN_EXE_ryjin")
}

fn test_python() -> String {
    std::env::var("RYJIN_TEST_PYTHON").unwrap_or_else(|_| {
        if cfg!(windows) {
            "python".to_string()
        } else {
            "python3".to_string()
        }
    })
}

fn has_module(py: &str, module: &str) -> bool {
    Command::new(py)
        .args([
            "-c",
            &format!("import importlib.util, sys; sys.exit(0 if importlib.util.find_spec({module:?}) else 1)"),
        ])
        .status()
        .is_ok_and(|s| s.success())
}

struct TempRepo {
    path: PathBuf,
    python: String,
}

impl TempRepo {
    fn new(name: &str) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ryjin_covdefaults_db_{name}_{}_{}",
            std::process::id(),
            id
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let canonical = fs::canonicalize(&dir).unwrap_or(dir);
        Self {
            path: canonical,
            python: test_python(),
        }
    }

    fn write(&self, rel: &str, content: &str) {
        let p = self.path.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(p, content).unwrap();
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_with_env(args, &[])
    }

    fn run_with_env(&self, args: &[&str], envs: &[(&str, &str)]) -> Output {
        let mut cmd = Command::new(ryjin_bin());
        cmd.current_dir(&self.path)
            .env("RYJIN_NO_UPDATE_CHECK", "1")
            .env_remove("COVERAGE_FILE")
            .args(args);
        for (k, v) in envs {
            cmd.env(k, v);
        }
        cmd.output().unwrap()
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = Command::new(ryjin_bin())
            .args(["daemon", "stop"])
            .current_dir(&self.path)
            .output();
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn user_tool_id_4_coexists_with_ryjin_coverage() {
    let repo = TempRepo::new("tool_id_4");
    repo.write("pkg/__init__.py", "");
    repo.write(
        "pkg/work.py",
        "\
def step_before():
    return 10

def step_during():
    return 20

def step_after():
    return 30
",
    );
    repo.write(
        "tests/test_tool_id_4.py",
        "\
import sys
from pkg.work import step_before, step_during, step_after

def test_user_can_claim_tool_id_4():
    assert step_before() == 10
    mon = getattr(sys, 'monitoring', None)
    if mon is not None:
        assert mon.get_tool(4) is None
        mon.use_tool_id(4, 'mine')
        try:
            assert mon.get_tool(4) == 'mine'
            assert step_during() == 20
        finally:
            mon.free_tool_id(4)
    else:
        assert step_during() == 20
    assert step_after() == 30
",
    );

    let out = repo.run(&[
        "--cold",
        "-n",
        "1",
        "--cov=pkg",
        "--cov-report=json:cov.json",
        "--python",
        &repo.python,
    ]);
    assert!(
        out.status.success(),
        "ryjin --cov must not collide with user tool id 4: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let doc: Value =
        serde_json::from_str(&fs::read_to_string(repo.path.join("cov.json")).unwrap()).unwrap();
    let work = &doc["files"]["pkg/work.py"];
    assert_eq!(work["summary"]["missing_lines"].as_u64(), Some(0));
    let executed: Vec<u64> = work["executed_lines"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_u64)
        .collect();
    for ln in [1, 2, 4, 5, 7, 8] {
        assert!(
            executed.contains(&ln),
            "expected line {ln} hit before/during/after tool_id=4 use, got {executed:?}"
        );
    }
}

#[test]
fn covdefaults_branch_fail_under_subtract_omit_pragmas_unknown_plugin_and_explicit_tests_scope() {
    let repo = TempRepo::new("covdefaults_full");
    let inactive_plat = if cfg!(windows) { "linux" } else { "win32" };
    repo.write(
        "pyproject.toml",
        "\
[tool.coverage.run]
source = [\"pkg\"]
plugins = [\"covdefaults\", \"fake_custom_cov_plugin\"]

[tool.coverage.covdefaults]
subtract_omit = [\"*/__main__.py\"]
",
    );
    repo.write("pkg/__init__.py", "");
    repo.write(
        "pkg/__main__.py",
        "\
def cli_entry():
    return 'ok'
",
    );
    repo.write(
        "pkg/gen_pb2.py",
        "\
def generated_unused():
    return 999
",
    );
    repo.write(
        "pkg/logic.py",
        &format!(
            "\
def compute(flag):
    res = 0
    if flag:  # pragma: no branch
        res = 1
    if flag == 999:  # pragma: {inactive_plat} cover
        return -1
    if flag == 998:  # pragma: >=3.99 cover
        return -2
    if flag == 997:  # pragma: <3.1 cover
        return -3
    if flag == 996:  # pragma: no cover (>=3.1)
        return -4
    if flag == 995:  # pragma: no cover (<3.99)
        return -5
    return res
"
        ),
    );
    repo.write(
        "tests/support.py",
        "\
def helper():
    return 1
",
    );
    repo.write(
        "tests/test_a.py",
        "\
from pkg.__main__ import cli_entry
from pkg.logic import compute
from tests.support import helper

def test_a():
    assert cli_entry() == 'ok'
    assert compute(True) == helper()
",
    );

    // 1. Run with `covdefaults`: branch coverage + fail_under=100 + subtract_omit + pragmas + unknown plugin warning.
    let out = repo.run(&[
        "--cold",
        "-n",
        "1",
        "--cov",
        "--cov-report=json:cov.json",
        "--python",
        &repo.python,
    ]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "covdefaults native run should pass at 100%: stdout={} stderr={stderr}",
        String::from_utf8_lossy(&out.stdout),
    );
    assert!(
        stderr.contains(
            "ryjin: warning: unsupported coverage.py plugin 'fake_custom_cov_plugin' ignored in native mode"
        ),
        "expected unknown plugin warning in stderr: {stderr}"
    );
    let doc: Value =
        serde_json::from_str(&fs::read_to_string(repo.path.join("cov.json")).unwrap()).unwrap();
    assert_eq!(doc["meta"]["branch_coverage"], Value::Bool(true));
    let files = doc["files"].as_object().unwrap();
    assert!(
        files.contains_key("pkg/__main__.py"),
        "subtract_omit must keep pkg/__main__.py in report: {files:?}"
    );
    assert!(
        !files.contains_key("pkg/gen_pb2.py"),
        "covdefaults default omit must exclude *_pb2.py: {files:?}"
    );
    assert!(
        !files.contains_key("tests/support.py") && !files.contains_key("tests/test_a.py"),
        "source=['pkg'] must not include tests/: {files:?}"
    );
    assert_eq!(doc["totals"]["percent_covered"].as_f64(), Some(100.0));

    // 2. Verify covdefaults fail_under=100 actually fails when an uncovered branch exists.
    repo.write(
        "pkg/logic.py",
        "\
def compute(flag):
    if flag:
        return 1
    return 2
",
    );
    let fail_out = repo.run(&[
        "--cold",
        "-n",
        "1",
        "--cov",
        "--cov-report=json:cov_fail.json",
        "--python",
        &repo.python,
    ]);
    assert!(
        !fail_out.status.success(),
        "covdefaults implicit fail_under=100 must fail on partial branch: stdout={} stderr={}",
        String::from_utf8_lossy(&fail_out.stdout),
        String::from_utf8_lossy(&fail_out.stderr),
    );

    // 3. Explicit `--cov=pkg --cov=tests` tracks BOTH `tests/support.py` AND `tests/test_a.py` AND `pkg/a.py`,
    //    whereas bare `--cov` excludes `tests/`.
    let scope_repo = TempRepo::new("explicit_tests_scope");
    scope_repo.write("pkg/__init__.py", "");
    scope_repo.write("pkg/a.py", "def f():\n    return 1\n");
    scope_repo.write("tests/support.py", "def helper():\n    return 1\n");
    scope_repo.write(
        "tests/test_a.py",
        "from pkg.a import f\nfrom tests.support import helper\n\ndef test_a():\n    assert f() == helper()\n",
    );

    let bare = scope_repo.run(&[
        "--cold",
        "-n",
        "1",
        "--cov",
        "--cov-report=json:bare.json",
        "--python",
        &scope_repo.python,
    ]);
    assert!(bare.status.success());
    let bare_doc: Value =
        serde_json::from_str(&fs::read_to_string(scope_repo.path.join("bare.json")).unwrap())
            .unwrap();
    let bare_files = bare_doc["files"].as_object().unwrap();
    assert!(bare_files.contains_key("pkg/a.py"));
    assert!(!bare_files.contains_key("tests/support.py"));
    assert!(!bare_files.contains_key("tests/test_a.py"));

    let explicit = scope_repo.run(&[
        "--cold",
        "-n",
        "1",
        "--cov=pkg",
        "--cov=tests",
        "--cov-report=json:explicit.json",
        "--python",
        &scope_repo.python,
    ]);
    assert!(
        explicit.status.success(),
        "explicit --cov=pkg --cov=tests failed: stdout={} stderr={}",
        String::from_utf8_lossy(&explicit.stdout),
        String::from_utf8_lossy(&explicit.stderr),
    );
    let exp_doc: Value =
        serde_json::from_str(&fs::read_to_string(scope_repo.path.join("explicit.json")).unwrap())
            .unwrap();
    let exp_files = exp_doc["files"].as_object().unwrap();
    for expected_rel in ["pkg/a.py", "tests/support.py", "tests/test_a.py"] {
        assert!(
            exp_files.contains_key(expected_rel),
            "expected {expected_rel} in --cov=pkg --cov=tests report, got {:?}",
            exp_files.keys().collect::<Vec<_>>()
        );
        assert_eq!(
            exp_files[expected_rel]["summary"]["percent_covered"].as_f64(),
            Some(100.0),
            "expected 100% coverage for {expected_rel}, got {}",
            exp_files[expected_rel]
        );
    }
}

#[test]
fn multi_decorator_and_match_case_statement_counts_match_coverage_py() {
    let repo = TempRepo::new("stmt_parity");
    repo.write("pkg/__init__.py", "");
    let mod_src = "\
def dec1(fn):
    return fn

def dec2(fn):
    return fn

@dec1
@dec2
def decorated():
    return 1

def matcher(x):
    match x:
        case 1:
            return 10
        case (
            2
            | 3
        ):
            return 20
        case _:
            return 30
";
    repo.write("pkg/mod.py", mod_src);
    repo.write(
        "tests/test_mod.py",
        "\
from pkg.mod import decorated, matcher

def test_all():
    assert decorated() == 1
    assert matcher(1) == 10
    assert matcher(2) == 20
    assert matcher(9) == 30
",
    );

    let out = repo.run(&[
        "--cold",
        "-n",
        "1",
        "--cov=pkg",
        "--cov-report=json:cov.json",
        "--python",
        &repo.python,
    ]);
    assert!(
        out.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let doc: Value =
        serde_json::from_str(&fs::read_to_string(repo.path.join("cov.json")).unwrap()).unwrap();
    let mod_meta = &doc["files"]["pkg/mod.py"];
    let ryjin_stmts = mod_meta["summary"]["num_statements"].as_u64().unwrap();
    assert_eq!(ryjin_stmts, 16);
    assert_eq!(mod_meta["summary"]["missing_lines"].as_u64(), Some(0));

    if has_module(&repo.python, "coverage") {
        let py_out = Command::new(&repo.python)
            .args([
                "-c",
                "from coverage.parser import PythonParser; p = PythonParser(filename='pkg/mod.py'); p.parse_source(); print(len(p.statements))",
            ])
            .current_dir(&repo.path)
            .output()
            .unwrap();
        assert!(py_out.status.success());
        let covpy_stmts: u64 = String::from_utf8_lossy(&py_out.stdout)
            .trim()
            .parse()
            .unwrap();
        assert_eq!(
            ryjin_stmts, covpy_stmts,
            "ryjin statement count must match coverage.py"
        );
    }
}

#[test]
fn sharded_coverage_datafiles_have_v7_schema_and_combine_with_coverage_py() {
    let repo = TempRepo::new("sharded_db");
    repo.write("pkg/__init__.py", "");
    repo.write(
        "pkg/calc.py",
        "\
def branch_fn(x):
    if x:
        return 1
    return 2
",
    );
    repo.write(
        "tests/test_true.py",
        "\
from pkg.calc import branch_fn

def test_true():
    assert branch_fn(True) == 1
",
    );
    repo.write(
        "tests/test_false.py",
        "\
from pkg.calc import branch_fn

def test_false():
    assert branch_fn(False) == 2
",
    );

    for (mode, extra_args, expect_arcs) in [
        ("lines", vec!["--cov=pkg"], "0"),
        ("branches", vec!["--cov=pkg", "--cov-branch"], "1"),
    ] {
        let s1_name = format!(".coverage.{mode}.s1");
        let s2_name = format!(".coverage.{mode}.s2");

        let mut args1 = vec!["--cold", "-n", "1", "--python", &repo.python];
        args1.extend_from_slice(&extra_args);
        args1.push("tests/test_true.py");
        let r1 = repo.run_with_env(&args1, &[("COVERAGE_FILE", &s1_name)]);
        assert!(
            r1.status.success(),
            "shard 1 ({mode}) failed: stdout={} stderr={}",
            String::from_utf8_lossy(&r1.stdout),
            String::from_utf8_lossy(&r1.stderr),
        );

        let mut args2 = vec!["--cold", "-n", "1", "--python", &repo.python];
        args2.extend_from_slice(&extra_args);
        args2.push("tests/test_false.py");
        let r2 = repo.run_with_env(&args2, &[("COVERAGE_FILE", &s2_name)]);
        assert!(
            r2.status.success(),
            "shard 2 ({mode}) failed: stdout={} stderr={}",
            String::from_utf8_lossy(&r2.stdout),
            String::from_utf8_lossy(&r2.stderr),
        );

        let s1_path = repo.path.join(&s1_name);
        let s2_path = repo.path.join(&s2_name);
        assert!(s1_path.is_file(), "expected {s1_name} to exist");
        assert!(s2_path.is_file(), "expected {s2_name} to exist");

        // Unconditional sqlite3 schema validation.
        let check_sql = format!(
            "\
import sqlite3
conn = sqlite3.connect({:?})
tables = {{r[0] for r in conn.execute(\"SELECT name FROM sqlite_master WHERE type='table'\")}}
for req in ('coverage_schema', 'meta', 'file', 'context', 'line_bits', 'arc', 'tracer'):
    assert req in tables, f'missing table {{req}}'
assert conn.execute('SELECT version FROM coverage_schema').fetchone()[0] == 7
meta = dict(conn.execute('SELECT key, value FROM meta').fetchall())
assert meta.get('has_arcs') == {:?}, meta
assert 'version' in meta, meta
assert conn.execute('SELECT count(*) FROM file').fetchone()[0] >= 1
if {:?} == '1':
    assert conn.execute('SELECT count(*) FROM arc').fetchone()[0] >= 1
else:
    assert conn.execute('SELECT count(*) FROM line_bits').fetchone()[0] >= 1
conn.close()
",
            s1_path.to_string_lossy(),
            expect_arcs,
            expect_arcs
        );
        let chk = Command::new(&repo.python)
            .args(["-c", &check_sql])
            .output()
            .unwrap();
        assert!(
            chk.status.success(),
            "sqlite3 schema validation ({mode}) failed: {}",
            String::from_utf8_lossy(&chk.stderr)
        );

        if has_module(&repo.python, "coverage") {
            let combined_name = format!(".coverage.{mode}.merged");
            let combine = Command::new(&repo.python)
                .current_dir(&repo.path)
                .env("COVERAGE_FILE", &combined_name)
                .args(["-m", "coverage", "combine", "--keep", &s1_name, &s2_name])
                .output()
                .unwrap();
            assert!(
                combine.status.success(),
                "coverage combine ({mode}) failed: stdout={} stderr={}",
                String::from_utf8_lossy(&combine.stdout),
                String::from_utf8_lossy(&combine.stderr),
            );
            let rep = Command::new(&repo.python)
                .current_dir(&repo.path)
                .env("COVERAGE_FILE", &combined_name)
                .args(["-m", "coverage", "report", "--fail-under=100"])
                .output()
                .unwrap();
            assert!(
                rep.status.success(),
                "coverage report --fail-under=100 ({mode}) failed: stdout={} stderr={}",
                String::from_utf8_lossy(&rep.stdout),
                String::from_utf8_lossy(&rep.stderr),
            );
        }
    }

    // Verify `--cov-append` merges directly into the same `.coverage` DB.
    let append_db = ".coverage.appended";
    let a1 = repo.run_with_env(
        &[
            "--cold",
            "-n",
            "1",
            "--cov=pkg",
            "--cov-branch",
            "--python",
            &repo.python,
            "tests/test_true.py",
        ],
        &[("COVERAGE_FILE", append_db)],
    );
    assert!(a1.status.success());
    let a2 = repo.run_with_env(
        &[
            "--cold",
            "-n",
            "1",
            "--cov=pkg",
            "--cov-branch",
            "--cov-append",
            "--python",
            &repo.python,
            "tests/test_false.py",
        ],
        &[("COVERAGE_FILE", append_db)],
    );
    assert!(a2.status.success());
    if has_module(&repo.python, "coverage") {
        let rep = Command::new(&repo.python)
            .current_dir(&repo.path)
            .env("COVERAGE_FILE", append_db)
            .args(["-m", "coverage", "report", "--fail-under=100"])
            .output()
            .unwrap();
        assert!(
            rep.status.success(),
            "coverage report after --cov-append failed: stdout={} stderr={}",
            String::from_utf8_lossy(&rep.stdout),
            String::from_utf8_lossy(&rep.stderr),
        );
    }
}

#[test]
fn coverage_paths_aliases_remap_tmp_path_lines_and_branches_to_canonical_src() {
    let repo = TempRepo::new("cov_paths_remap");
    repo.write(
        "pyproject.toml",
        "\
[tool.coverage.run]
source = [\"src/pkg\"]

[tool.coverage.paths]
runtime = [
    \"src/pkg/_runtime\",
    \"*/_runtime\",
]
",
    );
    repo.write("src/pkg/__init__.py", "");
    repo.write("src/pkg/_runtime/__init__.py", "");
    repo.write(
        "src/pkg/_runtime/client.py",
        "\
def classify(flag):
    if flag:
        return 'yes'
    return 'no'
",
    );
    repo.write(
        "tests/test_copied_runtime.py",
        "\
import importlib.util
import shutil
import subprocess
import sys
from pathlib import Path

def test_executes_copied_runtime_in_tmp_path(tmp_path):
    src_dir = Path('src/pkg/_runtime').resolve()
    dst_dir = tmp_path / '_runtime'
    shutil.copytree(src_dir, dst_dir)
    client_py = dst_dir / 'client.py'

    # Execute True branch in-process from tmp_path copy.
    spec = importlib.util.spec_from_file_location('tmp_client', client_py)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    assert mod.classify(True) == 'yes'

    # Execute False branch in a subprocess from tmp_path copy.
    proc = subprocess.run(
        [
            sys.executable,
            '-c',
            f'import importlib.util; s=importlib.util.spec_from_file_location(\"c\", {str(client_py)!r}); m=importlib.util.module_from_spec(s); s.loader.exec_module(m); assert m.classify(False) == \"no\"',
        ],
        check=True,
    )
    assert proc.returncode == 0
",
    );

    let out = repo.run(&[
        "--cold",
        "-n",
        "1",
        "--cov",
        "--cov-branch",
        "--cov-report=json:cov.json",
        "--python",
        &repo.python,
    ]);
    assert!(
        out.status.success(),
        "paths remap run failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let doc: Value =
        serde_json::from_str(&fs::read_to_string(repo.path.join("cov.json")).unwrap()).unwrap();
    let client = &doc["files"]["src/pkg/_runtime/client.py"];
    assert_eq!(
        client["summary"]["missing_lines"].as_u64(),
        Some(0),
        "expected 0 missing lines after [tool.coverage.paths] remap: {client}"
    );
    assert_eq!(
        client["summary"]["num_branches"].as_u64(),
        Some(2),
        "expected 2 branches on canonical src/pkg/_runtime/client.py: {client}"
    );
    assert_eq!(
        client["summary"]["covered_branches"].as_u64(),
        Some(2),
        "expected both in-process and subprocess branches mapped onto canonical src/pkg/_runtime/client.py: {client}"
    );
    assert_eq!(client["summary"]["percent_covered"].as_f64(), Some(100.0));
}

#[test]
fn cov_append_preserves_incompatible_or_corrupt_db_and_settrace_records_implicit_return_arcs() {
    let repo = TempRepo::new("cov_append_guard_settrace");
    repo.write("pkg/__init__.py", "");
    repo.write(
        "pkg/mod.py",
        "\
def maybe_one(flag):
    if flag:
        return 1
",
    );
    repo.write(
        "tests/test_mod.py",
        "\
from pkg.mod import maybe_one

def test_both_exits():
    assert maybe_one(True) == 1
    assert maybe_one(False) is None
",
    );

    // 1. Incompatible mode (`--cov-branch --cov-append` onto line-only `.coverage`) fails and preserves original DB bytes.
    let mode_db = ".coverage.mode_guard";
    let line_run = repo.run_with_env(
        &["--cold", "-n", "1", "--cov=pkg", "--python", &repo.python],
        &[("COVERAGE_FILE", mode_db)],
    );
    assert!(
        line_run.status.success(),
        "initial line-only run failed: stdout={} stderr={}",
        String::from_utf8_lossy(&line_run.stdout),
        String::from_utf8_lossy(&line_run.stderr),
    );
    let orig_bytes = fs::read(repo.path.join(mode_db)).unwrap();
    let bad_append = repo.run_with_env(
        &[
            "--cold",
            "-n",
            "1",
            "--cov=pkg",
            "--cov-branch",
            "--cov-append",
            "--python",
            &repo.python,
        ],
        &[("COVERAGE_FILE", mode_db)],
    );
    assert!(
        !bad_append.status.success(),
        "expected mode-mismatched --cov-append to fail"
    );
    let bad_stderr = String::from_utf8_lossy(&bad_append.stderr);
    assert!(
        bad_stderr.contains("Can't combine arc data with line data"),
        "unexpected stderr for mode mismatch: {bad_stderr}"
    );
    assert_eq!(
        fs::read(repo.path.join(mode_db)).unwrap(),
        orig_bytes,
        "incompatible --cov-append must leave existing .coverage untouched"
    );

    // 2. Corrupt/unreadable `.coverage` file is preserved untouched on `--cov-append`.
    let corrupt_db = ".coverage.corrupt";
    fs::write(repo.path.join(corrupt_db), b"not-a-sqlite-db").unwrap();
    let corrupt_append = repo.run_with_env(
        &[
            "--cold",
            "-n",
            "1",
            "--cov=pkg",
            "--cov-append",
            "--python",
            &repo.python,
        ],
        &[("COVERAGE_FILE", corrupt_db)],
    );
    assert!(
        !corrupt_append.status.success(),
        "expected corrupt --cov-append to fail"
    );
    assert_eq!(
        fs::read(repo.path.join(corrupt_db)).unwrap(),
        b"not-a-sqlite-db",
        "corrupt --cov-append must leave existing file untouched"
    );

    // 3. Under `RYJIN_FORCE_SETTRACE=1`, implicit-return false branch arc `(2, -1)` is captured.
    let st_db = ".coverage.settrace_arc";
    let st_out = repo.run_with_env(
        &[
            "--cold",
            "-n",
            "1",
            "--cov=pkg",
            "--cov-branch",
            "--cov-report=json:st.json",
            "--python",
            &repo.python,
        ],
        &[("COVERAGE_FILE", st_db), ("RYJIN_FORCE_SETTRACE", "1")],
    );
    assert!(
        st_out.status.success(),
        "settrace branch run failed: stdout={} stderr={}",
        String::from_utf8_lossy(&st_out.stdout),
        String::from_utf8_lossy(&st_out.stderr),
    );
    let st_doc: Value =
        serde_json::from_str(&fs::read_to_string(repo.path.join("st.json")).unwrap()).unwrap();
    let mod_summary = &st_doc["files"]["pkg/mod.py"]["summary"];
    assert_eq!(
        mod_summary["covered_branches"].as_u64(),
        Some(2),
        "expected both true and implicit-return false branches covered: {mod_summary}"
    );
    assert_eq!(
        mod_summary["missing_branches"].as_u64(),
        Some(0),
        "expected 0 missing branches under settrace: {mod_summary}"
    );
    if has_module(&repo.python, "coverage") {
        let rep = Command::new(&repo.python)
            .current_dir(&repo.path)
            .env("COVERAGE_FILE", st_db)
            .args(["-m", "coverage", "report", "--fail-under=100"])
            .output()
            .unwrap();
        assert!(
            rep.status.success(),
            "coverage report --fail-under=100 on settrace DB failed: stdout={} stderr={}",
            String::from_utf8_lossy(&rep.stdout),
            String::from_utf8_lossy(&rep.stderr),
        );
    }
}

#[test]
fn coverage_conditional_plugin_source_pkgs_and_local_annassign_parity() {
    let repo = TempRepo::new("cov_conditional_uvicorn");
    repo.write(
        "pyproject.toml",
        r#"
[tool.coverage.run]
source_pkgs = ["pkg"]
plugins = ["coverage_conditional_plugin"]

[tool.coverage.report]
fail_under = 100

[tool.coverage.coverage_conditional_plugin.omit]
"sys_platform != 'nonexistent_os'" = ["pkg/omitted_mod.py"]

[tool.coverage.coverage_conditional_plugin.rules]
py-active = "sys_version_info >= (3, 0)"
py-inactive = "sys_version_info < (2, 0)"
"#,
    );
    repo.write("pkg/__init__.py", "");
    repo.write(
        "pkg/omitted_mod.py",
        "def never_called():\n    return 999\n",
    );
    repo.write(
        "pkg/mod.py",
        r#"
import sys

def compute(flag: bool) -> list[str]:
    result: list[str]
    if sys.platform == "nonexistent_os":  # pragma: py-active
        return ["dead"]
    if flag:
        result = ["yes"]
    else:
        result = ["no"]
    return result
"#,
    );
    repo.write(
        "tests/test_mod.py",
        r#"
from pkg.mod import compute

def test_compute():
    assert compute(True) == ["yes"]
    assert compute(False) == ["no"]
"#,
    );

    let out = repo.run(&[
        "--cold",
        "-n",
        "2",
        "--cov",
        "--cov-report=json:cov.json",
        "--python",
        &repo.python,
    ]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "coverage_conditional_plugin + source_pkgs + bare local AnnAssign should hit 100%: stdout={} stderr={stderr}",
        String::from_utf8_lossy(&out.stdout),
    );
    assert!(
        !stderr.contains("unsupported coverage.py plugin"),
        "coverage_conditional_plugin must not emit unsupported warning: {stderr}"
    );
    let doc: Value =
        serde_json::from_str(&fs::read_to_string(repo.path.join("cov.json")).unwrap()).unwrap();
    let files = doc["files"].as_object().unwrap();
    assert!(
        files.contains_key("pkg/mod.py"),
        "source_pkgs=['pkg'] must include pkg/mod.py: {files:?}"
    );
    assert!(
        !files.contains_key("pkg/omitted_mod.py"),
        "conditional omit must exclude pkg/omitted_mod.py: {files:?}"
    );
    assert_eq!(
        files["pkg/mod.py"]["summary"]["missing_lines"].as_u64(),
        Some(0),
        "bare local annotation and active conditional pragma must not leave missing lines: {}",
        files["pkg/mod.py"]
    );
    assert_eq!(doc["totals"]["percent_covered"].as_f64(), Some(100.0));

    let doc_rep =
        ryjin::doctor::run_doctor_compat(&repo.path, Some(std::path::Path::new(&repo.python)))
            .unwrap();
    assert!(
        doc_rep.unsupported_cov_plugins.is_empty(),
        "doctor should treat coverage_conditional_plugin as supported: {:?}",
        doc_rep.unsupported_cov_plugins
    );

    // Inactive conditional rule (`py-inactive`) must NOT exclude uncovered code.
    repo.write(
        "pkg/mod.py",
        r#"
def compute(flag: bool) -> int:
    if not flag:  # pragma: py-inactive
        return 0
    return 1
"#,
    );
    repo.write(
        "tests/test_mod.py",
        "from pkg.mod import compute\n\ndef test_compute():\n    assert compute(True) == 1\n",
    );
    let fail_out = repo.run(&["--cold", "-n", "1", "--cov", "--python", &repo.python]);
    assert!(
        !fail_out.status.success(),
        "inactive conditional rule must not hide uncovered lines under fail_under=100: stdout={} stderr={}",
        String::from_utf8_lossy(&fail_out.stdout),
        String::from_utf8_lossy(&fail_out.stderr),
    );
}
