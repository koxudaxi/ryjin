//! Write `coverage.py` v7 `.coverage` SQLite data files for interoperability with
//! `coverage combine`, `coverage report`, `coverage html`, and `coverage xml`.

use crate::coverage::BranchCoverageSummary;
use anyhow::{Context, Result, bail};
use rustc_hash::FxHashMap;
use serde::Serialize;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Serialize)]
struct FileEntry {
    path: String,
    hit_lines: Vec<u32>,
    raw_lines: Vec<u32>,
    raw_arcs: Vec<(u32, i32)>,
}

#[derive(Serialize)]
struct DatafilePayload {
    db_path: String,
    branch: bool,
    append: bool,
    files: Vec<FileEntry>,
}

/// Resolve the `.coverage` output path matching `coverage.py` precedence:
/// `COVERAGE_FILE` env var -> config `data_file` -> `<root>/.coverage`.
pub fn resolve_data_file_path(root: &Path, config_data_file: Option<&str>) -> PathBuf {
    let raw = std::env::var("COVERAGE_FILE")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            config_data_file
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        });
    match raw {
        Some(p) => {
            let pb = PathBuf::from(&p);
            if pb.is_absolute() { pb } else { root.join(pb) }
        }
        None => root.join(".coverage"),
    }
}

const SQLITE_WRITER_PY: &str = r#"
import json
import os
import sqlite3
import sys
import uuid

try:
    import coverage
    from coverage.parser import PythonParser
    _COV_VERSION = getattr(coverage, "__version__", "7.0.0")
except Exception:
    PythonParser = None
    _COV_VERSION = "7.0.0"

SCHEMA = """
CREATE TABLE IF NOT EXISTS coverage_schema (version integer);
CREATE TABLE IF NOT EXISTS meta (key text, value text, unique (key));
CREATE TABLE IF NOT EXISTS file (id integer primary key, path text, unique (path));
CREATE TABLE IF NOT EXISTS context (id integer primary key, context text, unique (context));
CREATE TABLE IF NOT EXISTS line_bits (
    file_id integer, context_id integer, numbits blob,
    foreign key (file_id) references file (id),
    foreign key (context_id) references context (id),
    unique (file_id, context_id)
);
CREATE TABLE IF NOT EXISTS arc (
    file_id integer, context_id integer, fromno integer, tono integer,
    foreign key (file_id) references file (id),
    foreign key (context_id) references context (id),
    unique (file_id, context_id, fromno, tono)
);
CREATE TABLE IF NOT EXISTS tracer (
    file_id integer primary key, tracer text,
    foreign key (file_id) references file (id)
);
"""


def lines_to_numbits(lines):
    pos = [ln for ln in lines if ln > 0]
    if not pos:
        return b""
    buf = bytearray((max(pos) >> 3) + 1)
    for ln in pos:
        buf[ln >> 3] |= 1 << (ln & 7)
    return bytes(buf)


def union_numbits(a, b):
    n = max(len(a), len(b))
    out = bytearray(n)
    for i in range(len(a)):
        out[i] |= a[i]
    for i in range(len(b)):
        out[i] |= b[i]
    return bytes(out)


def compute_file_records(path, hit_lines, raw_lines, raw_arcs, branch):
    if not hit_lines and not raw_lines:
        return set(), set()
    all_lines = set(hit_lines) | set(raw_lines)
    if PythonParser is not None and os.path.isfile(path):
        try:
            parser = PythonParser(filename=path)
            parser.parse_source()
            ml = parser.multiline_map
            stmts = parser.statements
            hit_stmts = {ml.get(ln, ln) for ln in all_lines} & stmts
            if not branch:
                return hit_stmts, set()
            arcs_out = {(ln, ln) for ln in hit_stmts}
            possible = parser.arcs()
            by_from = {}
            for f_ln, t_ln in possible:
                by_from.setdefault(f_ln, []).append(t_ln)
            obs_mapped = {
                (ml.get(f_ln, f_ln), ml.get(t_ln, t_ln) if t_ln > 0 else t_ln)
                for f_ln, t_ln in raw_arcs
            }
            for f_ln, exits in by_from.items():
                if f_ln not in hit_stmts:
                    continue
                if len(exits) == 1:
                    t_ln = exits[0]
                    if t_ln < 0 or t_ln in hit_stmts:
                        arcs_out.add((f_ln, t_ln))
                else:
                    pos_exits = {t_ln for t_ln in exits if t_ln > 0}
                    for t_ln in exits:
                        if t_ln > 0 and (f_ln, t_ln) in obs_mapped:
                            arcs_out.add((f_ln, t_ln))
                        elif t_ln < 0:
                            if any(
                                (ml.get(rf, rf) == f_ln)
                                and (
                                    rt < 0
                                    or (rf == rt and f_ln not in pos_exits)
                                    or (
                                        ml.get(rt, rt) != f_ln
                                        and ml.get(rt, rt) not in pos_exits
                                    )
                                )
                                for rf, rt in raw_arcs
                            ):
                                arcs_out.add((f_ln, t_ln))
            return hit_stmts, arcs_out
        except Exception:
            pass

    hit_stmts = {ln for ln in hit_lines if ln > 0} or {ln for ln in raw_lines if ln > 0}
    if not branch:
        return hit_stmts, set()
    arcs_out = {(ln, ln) for ln in hit_stmts}
    for f_ln, t_ln in raw_arcs:
        arcs_out.add((int(f_ln), int(t_ln)))
    return hit_stmts, arcs_out


def validate_append_existing(db_path, branch):
    if not os.path.isfile(db_path):
        sys.stderr.write(f"Cannot append to non-file coverage path: {db_path}\n")
        sys.exit(1)
    want_arcs = "1" if branch else "0"
    try:
        conn = sqlite3.connect(db_path)
    except Exception:
        sys.stderr.write(f"Cannot append to incompatible or unreadable coverage data file: {db_path}\n")
        sys.exit(1)
    try:
        try:
            ver = conn.execute("SELECT version FROM coverage_schema LIMIT 1").fetchone()
            has_arcs = conn.execute("SELECT value FROM meta WHERE key = 'has_arcs'").fetchone()
        except Exception:
            sys.stderr.write(f"Cannot append to incompatible or unreadable coverage data file: {db_path}\n")
            sys.exit(1)
        if not ver or ver[0] != 7 or not has_arcs:
            sys.stderr.write(f"Cannot append to incompatible or unreadable coverage data file: {db_path}\n")
            sys.exit(1)
        if str(has_arcs[0]) != want_arcs:
            msg = (
                "Can't combine arc data with line data\n"
                if branch
                else "Can't combine line data with arc data\n"
            )
            sys.stderr.write(msg)
            sys.exit(1)
    finally:
        conn.close()


def populate(conn, files, branch):
    conn.executescript(SCHEMA)
    if not conn.execute("SELECT 1 FROM coverage_schema LIMIT 1").fetchone():
        conn.execute("INSERT INTO coverage_schema (version) VALUES (7)")
    conn.execute("INSERT OR IGNORE INTO meta (key, value) VALUES ('version', ?)", (_COV_VERSION,))
    conn.execute(
        "INSERT OR REPLACE INTO meta (key, value) VALUES ('has_arcs', ?)",
        ("1" if branch else "0",),
    )
    conn.execute("INSERT OR IGNORE INTO context (context) VALUES ('')")
    ctx_id = conn.execute("SELECT id FROM context WHERE context = ''").fetchone()[0]

    for entry in files:
        path = os.path.realpath(entry["path"])
        conn.execute("INSERT OR IGNORE INTO file (path) VALUES (?)", (path,))
        file_id = conn.execute("SELECT id FROM file WHERE path = ?", (path,)).fetchone()[0]
        hit_stmts, arcs_out = compute_file_records(
            path,
            entry["hit_lines"],
            entry["raw_lines"],
            entry["raw_arcs"],
            branch,
        )
        if not branch:
            nb = lines_to_numbits(hit_stmts)
            if nb:
                prev = conn.execute(
                    "SELECT numbits FROM line_bits WHERE file_id = ? AND context_id = ?",
                    (file_id, ctx_id),
                ).fetchone()
                merged = union_numbits(prev[0], nb) if (prev and prev[0]) else nb
                conn.execute(
                    "INSERT OR REPLACE INTO line_bits (file_id, context_id, numbits) VALUES (?, ?, ?)",
                    (file_id, ctx_id, merged),
                )
        elif arcs_out:
            conn.executemany(
                "INSERT OR IGNORE INTO arc (file_id, context_id, fromno, tono) VALUES (?, ?, ?, ?)",
                [(file_id, ctx_id, f_ln, t_ln) for f_ln, t_ln in sorted(arcs_out)],
            )


def main():
    payload = json.loads(sys.stdin.read())
    db_path = payload["db_path"]
    branch = bool(payload["branch"])
    append = bool(payload["append"])
    files = payload["files"]

    parent = os.path.dirname(os.path.abspath(db_path))
    if parent:
        os.makedirs(parent, exist_ok=True)

    if append and os.path.lexists(db_path):
        validate_append_existing(db_path, branch)
        conn = sqlite3.connect(db_path)
        try:
            populate(conn, files, branch)
            conn.commit()
        finally:
            conn.close()
        return

    tmp_path = f"{db_path}.tmp.{os.getpid()}.{uuid.uuid4().hex}"
    try:
        conn = sqlite3.connect(tmp_path)
        try:
            populate(conn, files, branch)
            conn.commit()
        finally:
            conn.close()
        os.replace(tmp_path, db_path)
    except Exception:
        try:
            if os.path.exists(tmp_path):
                os.unlink(tmp_path)
        except OSError:
            pass
        raise


if __name__ == "__main__":
    main()
"#;

/// Write a `coverage.py` v7 `.coverage` SQLite data file for the completed native coverage run.
pub fn write_coverage_datafile(
    root: &Path,
    python: Option<&Path>,
    config_data_file: Option<&str>,
    append: bool,
    branch_rep: &BranchCoverageSummary,
    raw_cov: &FxHashMap<String, Vec<u32>>,
    raw_branches: &FxHashMap<String, Vec<(u32, i32)>>,
) -> Result<PathBuf> {
    let db_path = resolve_data_file_path(root, config_data_file);
    let files: Vec<FileEntry> = branch_rep
        .summary
        .files
        .iter()
        .map(|fc| {
            let abs_path = root.join(&fc.rel_path);
            let raw_lines = raw_cov.get(&fc.rel_path).cloned().unwrap_or_default();
            let raw_arcs = if branch_rep.branch_enabled {
                raw_branches.get(&fc.rel_path).cloned().unwrap_or_default()
            } else {
                Vec::new()
            };
            FileEntry {
                path: abs_path.to_string_lossy().into_owned(),
                hit_lines: fc.hit_lines.clone(),
                raw_lines,
                raw_arcs,
            }
        })
        .collect();

    let payload = DatafilePayload {
        db_path: db_path.to_string_lossy().into_owned(),
        branch: branch_rep.branch_enabled,
        append,
        files,
    };
    let payload_bytes = serde_json::to_vec(&payload)?;

    let py = crate::daemon::resolve_python(root, python);
    let mut cmd = Command::new(&py);
    crate::daemon::configure_python_child_env(&mut cmd, &py);
    let mut child = cmd
        .args(["-c", SQLITE_WRITER_PY])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("failed to spawn `{}` for .coverage output", py.display()))?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(&payload_bytes)?;
    }
    let out = child.wait_with_output()?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!(
            "failed to write coverage data file `{}`: {}",
            db_path.display(),
            stderr.trim()
        );
    }
    Ok(db_path)
}
