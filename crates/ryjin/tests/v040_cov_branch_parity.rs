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
            &format!(
                "import importlib.util, sys; sys.exit(0 if importlib.util.find_spec({module:?}) else 1)"
            ),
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
            "ryjin_cov_branch_parity_{name}_{}_{}",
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

fn json_arc_vec(val: &Value) -> Vec<(i64, i64)> {
    let mut out: Vec<(i64, i64)> = val
        .as_array()
        .unwrap()
        .iter()
        .map(|pair| {
            let arr = pair.as_array().unwrap();
            (arr[0].as_i64().unwrap(), arr[1].as_i64().unwrap())
        })
        .collect();
    out.sort_unstable();
    out
}

#[test]
fn with_exits_multiline_patterns_and_negative_exits_match_coverage_py() {
    let repo = TempRepo::new("patterns");
    repo.write(
        "pyproject.toml",
        "[tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
    );
    repo.write("src/pkg/__init__.py", "");
    repo.write(
        "src/pkg/mod.py",
        r#"import contextlib


def if_exits_with(flag):
    with contextlib.nullcontext():
        if flag:
            return 1
    return 2


def elif_multiline_exits_with(a, b):
    out = 0
    with contextlib.nullcontext():
        if a:
            out = 1
        elif (
            b > 0
            and b < 10
        ):
            out = 2
    return out


def for_and_while_exit_with(items):
    total = 0
    with contextlib.nullcontext():
        for x in items:
            total += x
    with contextlib.nullcontext():
        while total > 10:
            total -= 10
    return total


def nested_for_in_with(groups):
    out = []
    for g in groups:
        with contextlib.nullcontext():
            for item in g:
                out.append(item)
    return out


def multi_item_with_exit(flag):
    with (
        contextlib.nullcontext(),
        contextlib.nullcontext(),
    ):
        if flag:
            return 1
    return 2


def multiline_for_ternary(mode, xs, ys):
    total = 0
    for tag, val in (
        (("a", x) for x in xs)
        if mode == 1
        else (("b", y) for y in ys)
        if mode == 2
        else (("c", 0),)
    ):
        total += val
    return total


def multiline_match_cases(pairs):
    matched = []
    for left, right in pairs:
        match left, right:
            case (
                ("k", key),
                ("v", val)
                | ("w", val),
            ):
                matched.append((key, val))
    return matched


def multiline_match_with_guard(items):
    kept = []
    for pair in items:
        match pair:
            case (
                (tag, num),
                limit,
            ) if (
                tag == "ok"
                and num > 0
                and num < limit
            ):
                kept.append(num)
                continue
        kept.append(-1)
    return kept


def genexpr_at_func_end(checks, sink):
    if all(fn() for fn in checks):
        sink.append(1)


def short_circuit_or_at_func_end(a, b, sink):
    if a or b:
        sink.append(1)


def short_circuit_falls_off_end(a, b, sink):
    if a or b:
        sink.append(1)


def triple_nested_with_at_end(sink):
    with contextlib.nullcontext():
        sink.append(1)
        with contextlib.nullcontext():
            sink.append(2)
            with contextlib.nullcontext():
                sink.append(3)
"#,
    );
    repo.write(
        "tests/test_mod.py",
        r#"from pkg import mod


def test_all():
    assert mod.if_exits_with(True) == 1
    assert mod.if_exits_with(False) == 2

    assert mod.elif_multiline_exits_with(True, 0) == 1
    assert mod.elif_multiline_exits_with(False, 5) == 2
    assert mod.elif_multiline_exits_with(False, 20) == 0

    assert mod.for_and_while_exit_with([1, 2]) == 3
    assert mod.for_and_while_exit_with([12]) == 2

    assert mod.nested_for_in_with([[1, 2], []]) == [1, 2]

    assert mod.multi_item_with_exit(True) == 1
    assert mod.multi_item_with_exit(False) == 2

    assert mod.multiline_for_ternary(1, [2, 3], []) == 5
    assert mod.multiline_for_ternary(2, [], [4]) == 4
    assert mod.multiline_for_ternary(0, [], []) == 0

    assert mod.multiline_match_cases([
        (("k", "a"), ("v", 1)),
        (("k", "b"), ("w", 2)),
        (("x", "c"), ("v", 3)),
    ]) == [("a", 1), ("b", 2)]

    assert mod.multiline_match_with_guard([
        (("ok", 3), 10),
        (("ok", 20), 10),
        (("bad", 3), 10),
    ]) == [3, -1, -1]

    sink = []
    mod.genexpr_at_func_end([lambda: True, lambda: True], sink)
    assert sink == [1]

    mod.short_circuit_or_at_func_end(True, False, sink)
    mod.short_circuit_or_at_func_end(False, True, sink)
    assert sink == [1, 1, 1]

    mod.short_circuit_falls_off_end(True, False, sink)
    mod.short_circuit_falls_off_end(False, False, sink)
    assert sink == [1, 1, 1, 1]

    mod.triple_nested_with_at_end(sink)
    assert sink[-3:] == [1, 2, 3]
"#,
    );

    let out = repo.run_with_env(
        &[
            "run",
            "--cold",
            "--no-progress",
            "--python",
            &repo.python,
            "-n",
            "1",
            "--cov=pkg",
            "--cov-branch",
            "--cov-report=json:ryjin_cov.json",
            "tests",
        ],
        &[],
    );
    assert!(
        out.status.success(),
        "ryjin failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let r_doc: Value =
        serde_json::from_str(&fs::read_to_string(repo.path.join("ryjin_cov.json")).unwrap())
            .unwrap();
    let (_, r_mod) = r_doc["files"]
        .as_object()
        .unwrap()
        .iter()
        .find(|(k, _)| k.ends_with("pkg/mod.py"))
        .expect("pkg/mod.py missing from ryjin JSON");
    let r_exec = json_arc_vec(&r_mod["executed_branches"]);
    let r_miss = json_arc_vec(&r_mod["missing_branches"]);

    // Generator expression and short-circuit `or` that were always true must NOT cover function exit.
    assert!(
        r_miss.contains(&(99, -98)),
        "genexpr_at_func_end false exit (99, -98) must stay missing; exec={r_exec:?} miss={r_miss:?}"
    );
    assert!(
        r_miss.contains(&(104, -103)),
        "short_circuit_or_at_func_end false exit (104, -103) must stay missing; exec={r_exec:?} miss={r_miss:?}"
    );
    // Function that actually fell off the end MUST cover its negative exit.
    assert!(
        r_exec.contains(&(109, -108)),
        "short_circuit_falls_off_end false exit (109, -108) must be covered; exec={r_exec:?} miss={r_miss:?}"
    );

    if has_module(&repo.python, "coverage") {
        let cov_out = Command::new(&repo.python)
            .current_dir(&repo.path)
            .args([
                "-m",
                "coverage",
                "json",
                "--fail-under=0",
                "-o",
                "db_ryjin.json",
            ])
            .output()
            .unwrap();
        assert!(
            cov_out.status.success(),
            "coverage json failed: {}",
            String::from_utf8_lossy(&cov_out.stderr)
        );
        let db_doc: Value =
            serde_json::from_str(&fs::read_to_string(repo.path.join("db_ryjin.json")).unwrap())
                .unwrap();
        let (_, db_mod) = db_doc["files"]
            .as_object()
            .unwrap()
            .iter()
            .find(|(k, _)| k.ends_with("pkg/mod.py"))
            .expect("pkg/mod.py missing from .coverage JSON");
        let db_exec = json_arc_vec(&db_mod["executed_branches"]);
        let db_miss = json_arc_vec(&db_mod["missing_branches"]);

        // Exact expected missing branches: only the two intentionally-always-true functions.
        assert_eq!(
            db_miss,
            vec![(99, -98), (104, -103)],
            "unexpected missing branches in .coverage SQLite: exec={db_exec:?} miss={db_miss:?}"
        );
        // Verify all key fixed arcs are present in .coverage SQLite.
        for expected in [
            (6, 8),      // if exits with
            (16, 21),    // multiline elif exits with
            (27, 29),    // for exits with
            (30, 32),    // while exits with
            (39, 37),    // inner for exits with back to outer for
            (49, 51),    // if exits multi-item multiline with
            (56, 63),    // multiline for ternary enters body
            (56, 64),    // multiline for ternary exits loop
            (71, 69),    // multiline match/case falls through to for
            (71, 76),    // multiline match/case enters body
            (84, 92),    // multiline match/case with guard enters body
            (84, 94),    // multiline match/case with guard falls through
            (109, -108), // short-circuit or falling off function end
            (118, -113), // 3-level nested with exit
            (118, 119),  // 3-level nested with entry
        ] {
            assert!(
                db_exec.contains(&expected),
                "missing expected arc {expected:?} in .coverage SQLite: exec={db_exec:?} miss={db_miss:?}"
            );
        }

        if has_module(&repo.python, "pytest_cov") {
            let p_out = Command::new(&repo.python)
                .current_dir(&repo.path)
                .env("COVERAGE_FILE", repo.path.join(".coverage.pytest"))
                .args([
                    "-m",
                    "pytest",
                    "-q",
                    "-p",
                    "no:cacheprovider",
                    "--cov=pkg",
                    "--cov-branch",
                    "--cov-report=json:pytest_cov.json",
                    "tests",
                ])
                .output()
                .unwrap();
            assert!(
                p_out.status.success(),
                "pytest-cov failed:\nstdout={}\nstderr={}",
                String::from_utf8_lossy(&p_out.stdout),
                String::from_utf8_lossy(&p_out.stderr)
            );
            let p_doc: Value = serde_json::from_str(
                &fs::read_to_string(repo.path.join("pytest_cov.json")).unwrap(),
            )
            .unwrap();
            let (_, p_mod) = p_doc["files"]
                .as_object()
                .unwrap()
                .iter()
                .find(|(k, _)| k.ends_with("pkg/mod.py"))
                .unwrap();
            // Compare all non-nested-with branches directly against pytest-cov's active core.
            let p_miss_filtered: Vec<(i64, i64)> = json_arc_vec(&p_mod["missing_branches"])
                .into_iter()
                .filter(|&(a, _)| a != 118)
                .collect();
            let db_miss_filtered: Vec<(i64, i64)> =
                db_miss.into_iter().filter(|&(a, _)| a != 118).collect();
            assert_eq!(
                db_miss_filtered, p_miss_filtered,
                "branch parity mismatch vs pytest-cov"
            );
        }
    }
}

#[test]
fn subprocess_branch_coverage_tracks_with_exits_and_multiline_cases() {
    let repo = TempRepo::new("subproc_branch");
    repo.write(
        "pyproject.toml",
        "[tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
    );
    repo.write("src/pkg/__init__.py", "");
    repo.write(
        "src/pkg/worker.py",
        r#"import contextlib


def run_cases(items):
    out = []
    with contextlib.nullcontext():
        for item in items:
            match item:
                case (
                    "a",
                    val,
                ) if (
                    val > 0
                ):
                    out.append(val)
    return out


def guard_end(a, b, sink):
    if a or b:
        sink.append(1)
"#,
    );
    repo.write(
        "tests/test_subproc.py",
        r#"import os
import subprocess
import sys


def test_via_subprocess():
    env = {**os.environ, "PYTHONPATH": os.path.abspath("src")}
    code = (
        "from pkg.worker import run_cases, guard_end; "
        "assert run_cases([('a', 2), ('a', 0), ('b', 3)]) == [2]; "
        "s = []; guard_end(False, True, s); assert s == [1]"
    )
    res = subprocess.run([sys.executable, "-c", code], env=env, check=True)
    assert res.returncode == 0
"#,
    );

    let out = repo.run_with_env(
        &[
            "run",
            "--cold",
            "--no-progress",
            "--python",
            &repo.python,
            "-n",
            "1",
            "--cov=pkg",
            "--cov-branch",
            "--cov-report=json:ryjin_sub.json",
            "tests",
        ],
        &[],
    );
    assert!(
        out.status.success(),
        "ryjin subproc cov failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if has_module(&repo.python, "coverage") {
        let cov_out = Command::new(&repo.python)
            .current_dir(&repo.path)
            .args([
                "-m",
                "coverage",
                "json",
                "--fail-under=0",
                "-o",
                "db_sub.json",
            ])
            .output()
            .unwrap();
        assert!(cov_out.status.success());
        let db_doc: Value =
            serde_json::from_str(&fs::read_to_string(repo.path.join("db_sub.json")).unwrap())
                .unwrap();
        let (_, w_mod) = db_doc["files"]
            .as_object()
            .unwrap()
            .iter()
            .find(|(k, _)| k.ends_with("pkg/worker.py"))
            .expect("pkg/worker.py missing from .coverage JSON");
        let db_exec = json_arc_vec(&w_mod["executed_branches"]);
        let db_miss = json_arc_vec(&w_mod["missing_branches"]);
        for expected in [(7, 8), (7, 16), (9, 7), (9, 15), (20, 21)] {
            assert!(
                db_exec.contains(&expected),
                "subprocess missing expected arc {expected:?}: exec={db_exec:?} miss={db_miss:?}"
            );
        }
        assert_eq!(
            db_miss,
            vec![(20, -19)],
            "subprocess short-circuit or must not falsely cover exit: exec={db_exec:?} miss={db_miss:?}"
        );
    }
}

#[test]
fn subproc_zygote_skips_preimporting_instrumentation_deps() {
    let py = test_python();
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("python");
    let script = r#"
import importlib.metadata as ilm
import sys
from unittest.mock import patch
from pathlib import Path
import tempfile

from ryjin import _subproc_zygote as sz

fake_reqs = {
    "inflect": ["more_itertools>=8.5.0", "typeguard>=4.0.1", 'pytest>=6; extra == "test"'],
    "argcomplete": ['coverage; extra == "test"', 'pytest; extra == "test"'],
    "pydantic": ["pydantic-core==2.0.0"],
    "my-beartype-user": ["beartype>=0.18"],
}

with (
    patch.object(ilm, "requires", side_effect=lambda name: fake_reqs.get(name, [])),
    patch.object(sz, "_spec_resolves_inside_root", return_value=False),
):
    assert sz._dist_requires_unsafe_instrumentation("inflect") is True
    assert sz._dist_requires_unsafe_instrumentation("my-beartype-user") is True
    assert sz._dist_requires_unsafe_instrumentation("argcomplete") is False
    assert sz._dist_requires_unsafe_instrumentation("pydantic") is False

    with tempfile.TemporaryDirectory() as td:
        root = Path(td)
        (root / "pyproject.toml").write_text(
            '[project]\nname = "demo"\ndependencies = [\n'
            '  "inflect>=4.1",\n'
            '  "argcomplete>=2.0",\n'
            '  "pydantic>=2.0",\n'
            '  "my-beartype-user>=1.0",\n'
            '  "typeguard>=4.0",\n'
            ']\n',
            encoding="utf-8",
        )
        deps = sz._discover_third_party_deps(root)
        assert deps == ["argcomplete", "pydantic"], f"unexpected deps: {deps}"
"#;
    let out = Command::new(&py)
        .env("PYTHONPATH", &repo_root)
        .args(["-c", script])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "subproc_zygote preimport filter test failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
