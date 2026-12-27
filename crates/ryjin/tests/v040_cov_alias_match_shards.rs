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
            "ryjin_cov_alias_match_shards_{name}_{}_{}",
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

fn json_u64_vec(val: &Value) -> Vec<u64> {
    val.as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_u64)
        .collect()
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
fn aliased_second_module_import_is_measured_while_run_path_stays_excluded() {
    let repo = TempRepo::new("alias_vs_run_path");
    repo.write(
        "pyproject.toml",
        "[tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
    );
    repo.write("src/pkg/__init__.py", "");
    repo.write(
        "src/pkg/mod.py",
        "\
def f(x):
    if x:
        return 1
    return 2


def g():
    return 3
",
    );
    repo.write("src/spkg/__init__.py", "FLAG = True\n");
    repo.write("src/spkg/by_path.py", "VALUE = 42\n");
    repo.write(
        "tests/test_alias.py",
        "\
import importlib.util
import runpy
import sys
from pathlib import Path

import pkg.mod
import spkg


def test_first_name():
    assert pkg.mod.g() == 3


def test_second_name():
    spec = importlib.util.spec_from_file_location('generated.mod', pkg.mod.__file__)
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    assert module.f(True) == 1
    assert module.f(False) == 2


def test_by_path_unimported():
    assert spkg.FLAG is True
    by_path = Path(__file__).parents[1] / 'src' / 'spkg' / 'by_path.py'
    assert runpy.run_path(str(by_path))['VALUE'] == 42
",
    );

    for (label, extra_env) in [
        ("monitoring", &[][..]),
        ("settrace", &[("RYJIN_FORCE_SETTRACE", "1")][..]),
    ] {
        let r_json = format!("r_{label}.json");
        let db_name = format!(".coverage.{label}");
        let mut envs: Vec<(&str, &str)> = vec![("COVERAGE_FILE", &db_name)];
        envs.extend_from_slice(extra_env);
        let out = repo.run_with_env(
            &[
                "--cold",
                "-n",
                "1",
                "--cov=pkg",
                "--cov=spkg",
                "--cov-branch",
                &format!("--cov-report=json:{r_json}"),
                "--python",
                &repo.python,
            ],
            &envs,
        );
        assert!(
            out.status.success(),
            "[{label}] ryjin run failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );

        let doc: Value =
            serde_json::from_str(&fs::read_to_string(repo.path.join(&r_json)).unwrap()).unwrap();
        assert_eq!(
            json_u64_vec(&doc["files"]["src/pkg/mod.py"]["executed_lines"]),
            vec![1, 2, 3, 4, 7, 8],
            "[{label}] aliased module import must trace all lines of src/pkg/mod.py"
        );
        assert_eq!(
            json_arc_vec(&doc["files"]["src/pkg/mod.py"]["executed_branches"]),
            vec![(2, 3), (2, 4)],
            "[{label}] aliased module import must trace both branches of f()"
        );
        assert!(
            json_u64_vec(&doc["files"]["src/spkg/by_path.py"]["executed_lines"]).is_empty(),
            "[{label}] runpy.run_path file never imported by package name must stay excluded"
        );

        if has_module(&repo.python, "coverage") {
            let db_json = format!("db_{label}.json");
            let cov_out = Command::new(&repo.python)
                .current_dir(&repo.path)
                .env("COVERAGE_FILE", &db_name)
                .args([
                    "-m",
                    "coverage",
                    "json",
                    "-q",
                    "--fail-under=0",
                    "-o",
                    &db_json,
                ])
                .output()
                .unwrap();
            assert!(cov_out.status.success());
            let db_doc: Value =
                serde_json::from_str(&fs::read_to_string(repo.path.join(&db_json)).unwrap())
                    .unwrap();
            let mod_entry = db_doc["files"]
                .as_object()
                .unwrap()
                .iter()
                .find(|(k, _)| k.ends_with("src/pkg/mod.py"))
                .unwrap()
                .1;
            assert_eq!(
                json_u64_vec(&mod_entry["executed_lines"]),
                vec![1, 2, 3, 4, 7, 8],
                "[{label}] .coverage DB must contain aliased module lines"
            );
            assert_eq!(
                json_arc_vec(&mod_entry["executed_branches"]),
                vec![(2, 3), (2, 4)],
                "[{label}] .coverage DB must contain aliased module branches"
            );
        }
    }
}

#[test]
fn match_case_and_loop_branch_arcs_match_coverage_py_in_json_and_datafile() {
    let repo = TempRepo::new("match_case_arcs");
    repo.write(
        "pyproject.toml",
        "[tool.pytest.ini_options]\npythonpath = [\"src\"]\n",
    );
    repo.write("src/pkg/__init__.py", "");
    repo.write(
        "src/pkg/mod.py",
        "\
def back_to_header(rows):
    out = []
    for row in rows:
        for cell in row:
            if cell:
                out.append(cell)
        if out:
            out.append(0)
    return out


def loop_ends_function(rows, seen):
    for row in rows:
        if row:
            seen.append(row)


def kinds(value):
    match value:
        case int() as number:
            return number
        case str():
            return 'text'
        case [first, *_] if first:
            return first
        case _:
            return None


def inline_raise(flag):
    if flag: raise ValueError('boom')
    return 1
",
    );
    repo.write(
        "tests/test_mod.py",
        "\
import pytest
from pkg.mod import back_to_header, inline_raise, kinds, loop_ends_function


def test_all():
    assert back_to_header([[0], [1, 0], []]) == [1, 0, 0]
    loop_ends_function([0, 1, 0], [])
    assert [kinds(v) for v in (1, 'a', [2], [0], None)] == [1, 'text', 2, None, None]
    with pytest.raises(ValueError):
        inline_raise(True)
",
    );

    let expected_executed_arcs = vec![
        (3, 4),
        (3, 9),
        (4, 5),
        (4, 7),
        (5, 4),
        (5, 6),
        (7, 3),
        (7, 8),
        (13, -12),
        (13, 14),
        (14, 13),
        (14, 15),
        (20, 21),
        (20, 22),
        (22, 23),
        (22, 24),
        (24, 25),
        (24, 26),
    ];

    for (label, extra_env) in [
        ("monitoring", &[][..]),
        ("legacy_branch", &[("RYJIN_FORCE_LEGACY_BRANCH", "1")][..]),
        ("settrace", &[("RYJIN_FORCE_SETTRACE", "1")][..]),
    ] {
        let r_json = format!("r_{label}.json");
        let db_name = format!(".coverage.{label}");
        let mut envs: Vec<(&str, &str)> = vec![("COVERAGE_FILE", &db_name)];
        envs.extend_from_slice(extra_env);
        let out = repo.run_with_env(
            &[
                "--cold",
                "-n",
                "1",
                "--cov=pkg",
                "--cov-branch",
                &format!("--cov-report=json:{r_json}"),
                "--python",
                &repo.python,
            ],
            &envs,
        );
        assert!(
            out.status.success(),
            "[{label}] ryjin run failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );

        let doc: Value =
            serde_json::from_str(&fs::read_to_string(repo.path.join(&r_json)).unwrap()).unwrap();
        let r_exec = json_arc_vec(&doc["files"]["src/pkg/mod.py"]["executed_branches"]);
        let r_miss = json_arc_vec(&doc["files"]["src/pkg/mod.py"]["missing_branches"]);
        for arc in &expected_executed_arcs {
            assert!(
                r_exec.contains(arc),
                "[{label}] missing expected arc {arc:?} in ryjin JSON executed_branches={r_exec:?}"
            );
        }
        assert!(
            !r_exec.contains(&(31, 32)),
            "[{label}] inline_raise(True) must not falsely cover false branch (31, 32): {r_exec:?}"
        );
        assert!(
            r_miss.contains(&(31, 32)),
            "[{label}] inline_raise(True) must report missing branch (31, 32): {r_miss:?}"
        );

        if has_module(&repo.python, "coverage") {
            let db_json = format!("db_{label}.json");
            let cov_out = Command::new(&repo.python)
                .current_dir(&repo.path)
                .env("COVERAGE_FILE", &db_name)
                .args([
                    "-m",
                    "coverage",
                    "json",
                    "-q",
                    "--fail-under=0",
                    "-o",
                    &db_json,
                ])
                .output()
                .unwrap();
            assert!(cov_out.status.success());
            let db_doc: Value =
                serde_json::from_str(&fs::read_to_string(repo.path.join(&db_json)).unwrap())
                    .unwrap();
            let mod_entry = db_doc["files"]
                .as_object()
                .unwrap()
                .iter()
                .find(|(k, _)| k.ends_with("src/pkg/mod.py"))
                .unwrap()
                .1;
            let db_exec = json_arc_vec(&mod_entry["executed_branches"]);
            let db_miss = json_arc_vec(&mod_entry["missing_branches"]);
            for arc in &expected_executed_arcs {
                assert!(
                    db_exec.contains(arc),
                    "[{label}] missing expected arc {arc:?} in .coverage DB executed_branches={db_exec:?}"
                );
            }
            assert!(
                !db_exec.contains(&(31, 32)) && db_miss.contains(&(31, 32)),
                "[{label}] .coverage DB must report (31, 32) missing: exec={db_exec:?} miss={db_miss:?}"
            );
        }
    }
}

#[test]
fn parallel_coverage_shards_created_during_run_are_combined_and_unlinked() {
    let repo = TempRepo::new("parallel_shards_e2e");
    repo.write("pkg/__init__.py", "");
    repo.write(
        "pkg/mod.py",
        "\
def from_main():
    return 1


def from_child():
    return 2
",
    );
    repo.write(
        "tests/test_shards.py",
        "\
import os
import sqlite3
from pathlib import Path
from pkg.mod import from_main


def test_writes_parallel_shard():
    assert from_main() == 1
    root = Path(__file__).parents[1]
    mod_path = os.path.realpath(str(root / 'pkg' / 'mod.py'))
    shard = root / f'.coverage.testhost.pid{os.getpid()}.Xabc123x'
    conn = sqlite3.connect(shard)
    conn.executescript('''
        CREATE TABLE coverage_schema (version integer);
        CREATE TABLE meta (key text, value text, unique (key));
        CREATE TABLE file (id integer primary key, path text, unique (path));
        CREATE TABLE context (id integer primary key, context text, unique (context));
        CREATE TABLE line_bits (file_id integer, context_id integer, numbits blob, unique (file_id, context_id));
        CREATE TABLE arc (file_id integer, context_id integer, fromno integer, tono integer, unique (file_id, context_id, fromno, tono));
        CREATE TABLE tracer (file_id integer primary key, tracer text);
    ''')
    conn.execute('INSERT INTO coverage_schema (version) VALUES (7)')
    conn.execute(\"INSERT INTO meta (key, value) VALUES ('version', '7.0.0')\")
    conn.execute(\"INSERT INTO meta (key, value) VALUES ('has_arcs', '0')\")
    conn.execute('INSERT INTO file (path) VALUES (?)', (mod_path,))
    fid = conn.execute('SELECT id FROM file WHERE path = ?', (mod_path,)).fetchone()[0]
    conn.execute(\"INSERT INTO context (context) VALUES ('')\")
    cid = conn.execute(\"SELECT id FROM context WHERE context = ''\").fetchone()[0]
    # Mark lines 5 and 6 (from_child) hit in the parallel shard.
    buf = bytearray(2)
    for ln in (5, 6):
        buf[ln >> 3] |= 1 << (ln & 7)
    conn.execute('INSERT INTO line_bits (file_id, context_id, numbits) VALUES (?, ?, ?)', (fid, cid, bytes(buf)))
    conn.commit()
    conn.close()
",
    );
    // Provenance JSON next to .coverage must remain untouched.
    repo.write(".coverage.ci.json", "{\"source\": \"ci\"}\n");

    let out = repo.run_with_env(
        &["--cold", "-n", "1", "--cov=pkg", "--python", &repo.python],
        &[],
    );
    assert!(
        out.status.success(),
        "ryjin run failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );

    let leftover_shards: Vec<String> = fs::read_dir(&repo.path)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(".coverage.") && !n.ends_with(".json"))
        .collect();
    assert!(
        leftover_shards.is_empty(),
        "expected 0 orphan parallel shard files, found {leftover_shards:?}"
    );
    assert!(
        repo.path.join(".coverage.ci.json").is_file(),
        "provenance .coverage.ci.json must be preserved"
    );

    if has_module(&repo.python, "coverage") {
        let cov_out = Command::new(&repo.python)
            .current_dir(&repo.path)
            .args([
                "-m",
                "coverage",
                "json",
                "-q",
                "--fail-under=0",
                "-o",
                "db.json",
            ])
            .output()
            .unwrap();
        assert!(cov_out.status.success());
        let db_doc: Value =
            serde_json::from_str(&fs::read_to_string(repo.path.join("db.json")).unwrap()).unwrap();
        let mod_entry = db_doc["files"]
            .as_object()
            .unwrap()
            .iter()
            .find(|(k, _)| k.ends_with("pkg/mod.py"))
            .unwrap()
            .1;
        assert_eq!(
            json_u64_vec(&mod_entry["executed_lines"]),
            vec![1, 2, 5, 6],
            "merged .coverage DB must include lines from both ryjin and parallel shard"
        );
    }
}
