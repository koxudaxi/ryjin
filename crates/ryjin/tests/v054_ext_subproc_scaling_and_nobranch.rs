//! Tests for external CLI subprocess I/O-lane scaling, AST subprocess file export,
//! `coverage.py`-exact `# pragma: no branch` counting, and constant `while` branch elision.

use heki_ast::{LineIndex, parse_module};
use ryjin::cli::RunConfig;
use ryjin::cov_exclude::{ExcludeMatcher, evaluate_file_branches};
use ryjin::pure_opt::audit_and_prune_test_files;
use ryjin::runner::compute_io_worker_scaling;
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
            std::env::temp_dir().join(format!("ryjin_v054_{prefix}_{}_{id}", std::process::id()));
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

    fn run_ryjin(&self, args: &[&str]) -> std::process::Output {
        Command::new(env!("CARGO_BIN_EXE_ryjin"))
            .arg("--root")
            .arg(&self.path)
            .args(args)
            .current_dir(&self.path)
            .stdin(Stdio::null())
            .output()
            .expect("failed to execute ryjin")
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn external_cli_subprocess_scales_auto_workers_while_python_cli_stays_base() {
    let repo = TempRepo::new("ext_subproc_scaling");
    repo.write(
        "tests/test_ext_cli.py",
        r#"
import subprocess
import subprocess as sp
from subprocess import Popen, check_output

def test_git():
    subprocess.run(["git", "status"])

def test_tar():
    Popen(["tar", "-cf", "out.tar", "src"])

def test_shell():
    sp.run("echo hi", shell=True)

def test_args_kw():
    check_output(args=("/usr/bin/uv", "--version"))

def test_win_exe():
    subprocess.call([r"C:\Program Files\Git\bin\git.exe", "status"])

def test_shell_only():
    subprocess.check_call("echo ok", shell=True)

def test_str_cmd():
    subprocess.run("git")

def test_extra_git():
    subprocess.run(["git", "rev-parse", "HEAD"])
"#,
    );
    repo.write(
        "tests/test_async_subproc.py",
        r#"
import asyncio

async def test_async_exec():
    await asyncio.create_subprocess_exec("git", "status")

async def test_async_shell():
    await asyncio.create_subprocess_shell("echo hi")
"#,
    );

    let audit = audit_and_prune_test_files(&repo.path, &[], None, None);
    assert_eq!(audit.sync_io_test_count, 8, "{audit:?}");
    assert_eq!(audit.async_io_test_count, 2, "{audit:?}");

    let cfg = RunConfig {
        workers: 2,
        workers_auto: true,
        ..RunConfig::default()
    };
    let (workers, _) = compute_io_worker_scaling(&cfg, &audit, Some(8192));
    assert!(
        workers > cfg.workers,
        "expected -n auto scaling above base cores ({}), got {workers} for {audit:?}",
        cfg.workers
    );

    let py_repo = TempRepo::new("python_subproc_guard");
    py_repo.write(
        "tests/test_python_cli.py",
        r#"
import subprocess
import sys

def test_sys_exec():
    subprocess.run([sys.executable, "-c", "pass"])

def test_python_lit():
    subprocess.run(["python3", "-c", "pass"])

def test_python_exe_win():
    subprocess.run([r"C:\Python313\PYTHON.EXE", "-V"])

def test_pypy_lit():
    subprocess.run(["/opt/pypy/bin/pypy3", "-V"])

def test_empty_lit():
    subprocess.run([""])

def test_dynamic_cmd(cmd):
    subprocess.run(cmd)
"#,
    );
    let py_audit = audit_and_prune_test_files(&py_repo.path, &[], None, None);
    assert_eq!(py_audit.sync_io_test_count, 0, "{py_audit:?}");
    assert_eq!(py_audit.async_io_test_count, 0, "{py_audit:?}");
    assert_eq!(
        compute_io_worker_scaling(&cfg, &py_audit, Some(8192)),
        (2, 1),
        "{py_audit:?}"
    );
}

#[test]
fn subproc_files_uses_ast_and_ignores_comments_and_docstrings() {
    let repo = TempRepo::new("subproc_files_ast");
    repo.write(
        "tests/test_import_subproc.py",
        "import subprocess\ndef test_a():\n    assert subprocess is not None\n",
    );
    repo.write(
        "tests/test_from_popen.py",
        "from subprocess import Popen\ndef test_b():\n    assert Popen is not None\n",
    );
    repo.write(
        "tests/test_async_exec.py",
        "import asyncio\nasync def test_c():\n    _ = asyncio.create_subprocess_exec\n",
    );
    repo.write(
        "tests/test_async_shell.py",
        "from asyncio import create_subprocess_shell\nasync def test_d():\n    assert create_subprocess_shell\n",
    );
    repo.write(
        "tests/test_comment_only.py",
        r#"
"""Mentions subprocess, Popen, create_subprocess_exec, create_subprocess_shell in docstring."""

def test_clean():
    # subprocess.run(["git"]) and Popen should be ignored in comments
    msg = "subprocess Popen create_subprocess_exec"
    assert "subprocess" in msg
"#,
    );

    let audit = audit_and_prune_test_files(&repo.path, &[], None, None);
    assert_eq!(
        audit.subproc_files,
        vec![
            "tests/test_async_exec.py".to_string(),
            "tests/test_async_shell.py".to_string(),
            "tests/test_from_popen.py".to_string(),
            "tests/test_import_subproc.py".to_string(),
        ]
    );
}

#[test]
fn pragma_no_branch_matches_coverage_py_and_constant_while_elides_branches() {
    let matcher = ExcludeMatcher::default();

    let src_pragma = "\
def f(x):
    if x:  # pragma: no branch
        return 1
    return 2
";
    let parsed = parse_module(src_pragma).unwrap();
    let li = LineIndex::from_source(src_pragma);

    // Partial hit (only true branch taken): excused decision counts all branches covered.
    let partial = evaluate_file_branches(
        "m.py".into(),
        parsed.suite(),
        &li,
        src_pragma,
        &matcher,
        &[(2, 3)],
    );
    assert_eq!(partial.total_branches, 2);
    assert_eq!(partial.covered_branches, 2);
    assert_eq!(partial.partial_branches, 0);
    assert!(partial.missing_branches.is_empty());
    assert_eq!(partial.executed_branches, vec![(2, 3)]);

    // Uncalled function: still excused with 2/2 covered branches matching coverage.py.
    let uncalled = evaluate_file_branches(
        "m.py".into(),
        parsed.suite(),
        &li,
        src_pragma,
        &matcher,
        &[],
    );
    assert_eq!(uncalled.total_branches, 2);
    assert_eq!(uncalled.covered_branches, 2);
    assert_eq!(uncalled.partial_branches, 0);
    assert!(uncalled.missing_branches.is_empty());
    assert!(uncalled.executed_branches.is_empty());

    // Constant while conditions emit 0 branch decision points.
    let src_while = "\
def loops(x):
    while True:
        break
    while 1:
        break
    while False:
        x += 1
    while 0:
        x += 1
    return x
";
    let parsed_w = parse_module(src_while).unwrap();
    let li_w = LineIndex::from_source(src_while);
    let cov_w = evaluate_file_branches(
        "w.py".into(),
        parsed_w.suite(),
        &li_w,
        src_while,
        &matcher,
        &[],
    );
    assert_eq!(cov_w.total_branches, 0);
    assert_eq!(cov_w.covered_branches, 0);
    assert_eq!(cov_w.partial_branches, 0);
    assert!(cov_w.missing_branches.is_empty());

    // Also verify `# pragma: no branch` on elif, for, while, and match/case.
    let src_other = "\
def multi(x, items):
    if x == 1:
        return 1
    elif x == 2:  # pragma: no branch
        return 2
    for it in items:  # pragma: no branch
        if it:
            break
    while x > 10:  # pragma: no branch
        x -= 1
    match x:
        case 3:  # pragma: no branch
            return 3
        case _:
            return 0
";
    let parsed_o = parse_module(src_other).unwrap();
    let li_o = LineIndex::from_source(src_other);
    let cov_o = evaluate_file_branches(
        "o.py".into(),
        parsed_o.suite(),
        &li_o,
        src_other,
        &matcher,
        &[(2, 3), (2, 4), (4, 5), (6, 7), (7, 8), (7, 6)],
    );
    // 6 decision points (lines 2, 4, 6, 7, 9, 12) => 12 total branches;
    // lines 2 and 7 are fully hit, lines 4, 6, 9, 12 are excused.
    assert_eq!(cov_o.total_branches, 12);
    assert_eq!(cov_o.covered_branches, 12);
    assert_eq!(cov_o.partial_branches, 0);
    assert!(cov_o.missing_branches.is_empty());

    // End-to-end JSON report check with --cov-branch.
    let repo = TempRepo::new("pragma_no_branch_json");
    repo.write("pkg/__init__.py", "");
    repo.write(
        "pkg/mod.py",
        "\
def f(x):
    if x:  # pragma: no branch
        return 1
    return 2
",
    );
    repo.write(
        "tests/test_mod.py",
        "from pkg.mod import f\n\ndef test_f():\n    assert f(True) == 1\n",
    );
    let cov_json = repo.path.join("cov.json");
    let cov_arg = format!("--cov-report=json:{}", cov_json.to_string_lossy());
    let out = repo.run_ryjin(&[
        "--cold",
        "--python",
        &repo.python,
        "-n",
        "1",
        "--cov=pkg",
        "--cov-branch",
        &cov_arg,
    ]);
    assert!(
        out.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: Value = serde_json::from_str(&fs::read_to_string(&cov_json).unwrap()).unwrap();
    let summary = &doc["files"]["pkg/mod.py"]["summary"];
    assert_eq!(summary["num_branches"], 2);
    assert_eq!(summary["covered_branches"], 2);
    assert_eq!(summary["num_partial_branches"], 0);
    assert_eq!(summary["missing_branches"], 0);
    assert_eq!(summary["percent_covered"], 83.33);
    assert_eq!(doc["totals"]["num_branches"], 2);
    assert_eq!(doc["totals"]["covered_branches"], 2);
    assert_eq!(doc["totals"]["num_partial_branches"], 0);
}
