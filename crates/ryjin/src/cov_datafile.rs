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
import pickle
import re
import selectors
import sqlite3
import sys
import threading
import uuid

_PARALLEL_SHARD_SUFFIX_RE = re.compile(
    r"^(?:[^.]+\.pid\d+\.X[A-Za-z0-9]+x(?:\.H[A-Za-z0-9]+h)?|[^./\\]+\.\d+\.\d+)$"
)
_SQLITE_MAGIC = b"SQLite format 3\x00"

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
    if not hit_lines and not raw_lines and not raw_arcs:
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
            mapped_raw = {
                (ml.get(f_ln, f_ln), ml.get(t_ln, t_ln) if t_ln > 0 else t_ln)
                for f_ln, t_ln in raw_arcs
                if f_ln > 0
            }
            # Run translate_arcs twice so jumps targeting non-first lines of multi-line `with`
            # headers normalize to the header line and then resolve via `_with_jump_fixers`.
            obs_arcs = parser.translate_arcs(mapped_raw)
            obs_arcs = parser.translate_arcs(obs_arcs)
            obs_by_from = {}
            obs_neg_exits = set()
            for f_ln, t_ln in obs_arcs:
                obs_by_from.setdefault(f_ln, set()).add(t_ln)
                if t_ln < 0:
                    obs_neg_exits.add(t_ln)
            fixers = getattr(parser, "_with_jump_fixers", None) or {}
            nested_with_starts = set()
            nested_with_exits = {}
            if fixers:
                fixers_by_first = {}
                fixers_by_second = {}
                for k in fixers:
                    k0, k1 = k
                    fixers_by_first.setdefault(k0, set()).add(k)
                    fixers_by_second.setdefault(k1, []).append(k0)
                nested_with_starts = fixers_by_first.keys() & fixers_by_second.keys()
                for w_ln in nested_with_starts:
                    if any(end_ln in hit_stmts for end_ln in fixers_by_second[w_ln]):
                        resolved = parser.translate_arcs(fixers_by_first[w_ln])
                        for rf, rt in resolved:
                            if rf == w_ln and (
                                (rt > 0 and rt in hit_stmts)
                                or (rt < 0 and rt in obs_neg_exits)
                            ):
                                nested_with_exits.setdefault(w_ln, set()).add(rt)
            for f_ln, exits in by_from.items():
                if f_ln not in hit_stmts:
                    continue
                obs_from = obs_by_from.get(f_ln)
                if len(exits) == 1:
                    t_ln = exits[0]
                    if t_ln < 0 or t_ln in hit_stmts or (obs_from is not None and t_ln in obs_from):
                        arcs_out.add((f_ln, t_ln))
                else:
                    is_nested = f_ln in nested_with_starts
                    nested_exits = nested_with_exits.get(f_ln) if is_nested else None
                    for t_ln in exits:
                        if obs_from is not None and t_ln in obs_from:
                            arcs_out.add((f_ln, t_ln))
                        elif is_nested:
                            if (t_ln > 0 and t_ln in hit_stmts) or (
                                nested_exits is not None and t_ln in nested_exits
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


def compute_all_records(files, branch):
    resolved_paths = [os.path.realpath(e["path"]) for e in files]
    active_indices = [
        i
        for i, e in enumerate(files)
        if e["hit_lines"] or e["raw_lines"] or e["raw_arcs"]
    ]
    results = {}
    if (
        os.name == "posix"
        and hasattr(os, "fork")
        and threading.active_count() == 1
        and len(active_indices) >= 32
    ):
        n_workers = min(os.cpu_count() or 4, 8, (len(active_indices) + 15) // 16)
        if n_workers > 1:
            sys.stdout.flush()
            sys.stderr.flush()
            workers = []
            open_r_fds = []
            for w in range(n_workers):
                chunk = active_indices[w::n_workers]
                if not chunk:
                    continue
                r_fd, w_fd = os.pipe()
                try:
                    pid = os.fork()
                except OSError:
                    os.close(r_fd)
                    os.close(w_fd)
                    break
                if pid == 0:
                    try:
                        os.close(r_fd)
                        for fd in open_r_fds:
                            try:
                                os.close(fd)
                            except OSError:
                                pass
                        chunk_results = {}
                        for idx in chunk:
                            e = files[idx]
                            chunk_results[idx] = compute_file_records(
                                resolved_paths[idx],
                                e["hit_lines"],
                                e["raw_lines"],
                                e["raw_arcs"],
                                branch,
                            )
                        data = pickle.dumps(chunk_results, protocol=5)
                        with os.fdopen(w_fd, "wb") as wf:
                            wf.write(data)
                            wf.flush()
                        os._exit(0)
                    except BaseException:
                        os._exit(1)
                else:
                    os.close(w_fd)
                    open_r_fds.append(r_fd)
                    workers.append((pid, r_fd, chunk))

            chunks_by_fd = {r_fd: bytearray() for _, r_fd, _ in workers}
            sel = selectors.DefaultSelector()
            try:
                for _, r_fd, _ in workers:
                    sel.register(r_fd, selectors.EVENT_READ)
                while sel.get_map():
                    for key, _ in sel.select():
                        fd = key.fileobj
                        data = os.read(fd, 65536)
                        if data:
                            chunks_by_fd[fd].extend(data)
                        else:
                            sel.unregister(fd)
            finally:
                sel.close()
                for _, r_fd, _ in workers:
                    try:
                        os.close(r_fd)
                    except OSError:
                        pass

            for pid, r_fd, expected_chunk in workers:
                try:
                    _, status = os.waitpid(pid, 0)
                except ChildProcessError:
                    continue
                if os.WIFEXITED(status) and os.WEXITSTATUS(status) == 0:
                    try:
                        part = pickle.loads(bytes(chunks_by_fd[r_fd]))
                        if isinstance(part, dict) and all(idx in part for idx in expected_chunk):
                            results.update(part)
                    except Exception:
                        pass

    for idx in active_indices:
        if idx not in results:
            e = files[idx]
            results[idx] = compute_file_records(
                resolved_paths[idx],
                e["hit_lines"],
                e["raw_lines"],
                e["raw_arcs"],
                branch,
            )
    return resolved_paths, results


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


def populate(conn, files, branch, resolved_paths, precomputed):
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

    path_to_fid = {}
    unique_paths = list(dict.fromkeys(resolved_paths))
    if unique_paths:
        conn.executemany(
            "INSERT OR IGNORE INTO file (path) VALUES (?)",
            [(p,) for p in unique_paths],
        )
        for fid, path in conn.execute("SELECT id, path FROM file").fetchall():
            path_to_fid[path] = fid

    arc_batch = []
    for idx in range(len(files)):
        path = resolved_paths[idx]
        file_id = path_to_fid[path]
        rec = precomputed.get(idx)
        if rec is None:
            continue
        hit_stmts, arcs_out = rec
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
            arc_batch.extend((file_id, ctx_id, f_ln, t_ln) for f_ln, t_ln in sorted(arcs_out))
    if branch and arc_batch:
        conn.executemany(
            "INSERT OR IGNORE INTO arc (file_id, context_id, fromno, tono) VALUES (?, ?, ?, ?)",
            arc_batch,
        )


def find_parallel_shards(db_path, exclude_paths):
    abs_db = os.path.abspath(db_path)
    parent = os.path.dirname(abs_db)
    db_name = os.path.basename(abs_db)
    if not parent or not os.path.isdir(parent):
        return []
    prefix = db_name + "."
    excluded_real = {os.path.realpath(p) for p in exclude_paths if p}
    shards = []
    try:
        entries = sorted(os.listdir(parent))
    except OSError:
        return []
    for name in entries:
        if not name.startswith(prefix):
            continue
        suffix = name[len(prefix):]
        if (
            not suffix
            or suffix.startswith("tmp.")
            or suffix.startswith("ryjin.")
            or suffix.endswith((".json", ".tmp", ".ryjin", "-journal", "-wal", "-shm"))
        ):
            continue
        if not _PARALLEL_SHARD_SUFFIX_RE.match(suffix):
            continue
        cand = os.path.join(parent, name)
        if not os.path.isfile(cand) or os.path.islink(cand):
            continue
        if os.path.realpath(cand) in excluded_real:
            continue
        try:
            with open(cand, "rb") as fh:
                if fh.read(16) != _SQLITE_MAGIC:
                    continue
        except OSError:
            continue
        shards.append(cand)
    return shards


def merge_parallel_shard(conn, shard_path, branch):
    try:
        src = sqlite3.connect(shard_path)
    except Exception:
        return False
    sp_active = False
    try:
        tables = {
            row[0]
            for row in src.execute(
                "SELECT name FROM sqlite_master WHERE type = 'table'"
            ).fetchall()
        }
        required = {"coverage_schema", "meta", "file", "context", "line_bits", "arc"}
        if not required.issubset(tables):
            return False
        ver = src.execute("SELECT version FROM coverage_schema LIMIT 1").fetchone()
        if not ver or ver[0] != 7:
            return False
        shard_has_arcs = bool(src.execute("SELECT 1 FROM arc LIMIT 1").fetchone())
        shard_has_lines = bool(src.execute("SELECT 1 FROM line_bits LIMIT 1").fetchone())
        if branch and shard_has_lines and not shard_has_arcs:
            return False
        if not branch and shard_has_arcs and not shard_has_lines:
            return False

        src_files = src.execute("SELECT id, path FROM file").fetchall()
        src_ctxs = src.execute("SELECT id, context FROM context").fetchall()
        src_data = (
            src.execute("SELECT file_id, context_id, fromno, tono FROM arc").fetchall()
            if branch
            else src.execute("SELECT file_id, context_id, numbits FROM line_bits").fetchall()
        )
        src_tracers = (
            src.execute("SELECT file_id, tracer FROM tracer").fetchall()
            if "tracer" in tables
            else []
        )

        conn.execute("SAVEPOINT merge_shard")
        sp_active = True

        file_map = {}
        for s_fid, raw_path in src_files:
            if not raw_path:
                continue
            norm_path = os.path.realpath(raw_path)
            conn.execute("INSERT OR IGNORE INTO file (path) VALUES (?)", (norm_path,))
            main_fid = conn.execute(
                "SELECT id FROM file WHERE path = ?", (norm_path,)
            ).fetchone()[0]
            file_map[s_fid] = main_fid

        ctx_map = {}
        for s_cid, ctx_val in src_ctxs:
            ctx_str = "" if ctx_val is None else str(ctx_val)
            conn.execute("INSERT OR IGNORE INTO context (context) VALUES (?)", (ctx_str,))
            main_cid = conn.execute(
                "SELECT id FROM context WHERE context = ?", (ctx_str,)
            ).fetchone()[0]
            ctx_map[s_cid] = main_cid

        if branch:
            arc_rows = []
            for s_fid, s_cid, f_ln, t_ln in src_data:
                m_fid = file_map.get(s_fid)
                m_cid = ctx_map.get(s_cid)
                if m_fid is not None and m_cid is not None:
                    arc_rows.append((m_fid, m_cid, int(f_ln), int(t_ln)))
            if arc_rows:
                conn.executemany(
                    "INSERT OR IGNORE INTO arc (file_id, context_id, fromno, tono) VALUES (?, ?, ?, ?)",
                    arc_rows,
                )
        else:
            for s_fid, s_cid, nb in src_data:
                m_fid = file_map.get(s_fid)
                m_cid = ctx_map.get(s_cid)
                if m_fid is None or m_cid is None or not nb:
                    continue
                prev = conn.execute(
                    "SELECT numbits FROM line_bits WHERE file_id = ? AND context_id = ?",
                    (m_fid, m_cid),
                ).fetchone()
                merged = union_numbits(prev[0], nb) if (prev and prev[0]) else nb
                conn.execute(
                    "INSERT OR REPLACE INTO line_bits (file_id, context_id, numbits) VALUES (?, ?, ?)",
                    (m_fid, m_cid, merged),
                )

        if src_tracers:
            tracer_rows = []
            for s_fid, tr in src_tracers:
                m_fid = file_map.get(s_fid)
                if m_fid is not None and tr is not None:
                    tracer_rows.append((m_fid, str(tr)))
            if tracer_rows:
                conn.executemany(
                    "INSERT OR IGNORE INTO tracer (file_id, tracer) VALUES (?, ?)",
                    tracer_rows,
                )
        conn.execute("RELEASE SAVEPOINT merge_shard")
        sp_active = False
        return True
    except Exception:
        if sp_active:
            try:
                conn.execute("ROLLBACK TO SAVEPOINT merge_shard")
                conn.execute("RELEASE SAVEPOINT merge_shard")
            except Exception:
                pass
        return False
    finally:
        src.close()


def merge_parallel_shards(conn, db_path, branch, exclude_paths):
    merged = []
    for shard_path in find_parallel_shards(db_path, exclude_paths):
        if merge_parallel_shard(conn, shard_path, branch):
            merged.append(shard_path)
    return merged


def unlink_merged_shards(shard_paths):
    for shard_path in shard_paths:
        try:
            os.unlink(shard_path)
        except OSError:
            pass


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
        resolved_paths, precomputed = compute_all_records(files, branch)
        conn = sqlite3.connect(db_path)
        merged_shards = []
        try:
            populate(conn, files, branch, resolved_paths, precomputed)
            merged_shards = merge_parallel_shards(conn, db_path, branch, [db_path])
            conn.commit()
        finally:
            conn.close()
        unlink_merged_shards(merged_shards)
        return

    resolved_paths, precomputed = compute_all_records(files, branch)
    tmp_path = f"{db_path}.tmp.{os.getpid()}.{uuid.uuid4().hex}"
    merged_shards = []
    try:
        conn = sqlite3.connect(tmp_path)
        try:
            conn.execute("PRAGMA journal_mode = MEMORY")
            conn.execute("PRAGMA synchronous = OFF")
            conn.execute("PRAGMA temp_store = MEMORY")
            populate(conn, files, branch, resolved_paths, precomputed)
            merged_shards = merge_parallel_shards(conn, db_path, branch, [db_path, tmp_path])
            conn.commit()
        finally:
            conn.close()
        os.replace(tmp_path, db_path)
        unlink_merged_shards(merged_shards)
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

fn run_sqlite_writer(
    root: &Path,
    python: Option<&Path>,
    db_path: &Path,
    branch: bool,
    append: bool,
    files: Vec<FileEntry>,
) -> Result<PathBuf> {
    let payload = DatafilePayload {
        db_path: db_path.to_string_lossy().into_owned(),
        branch,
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
    Ok(db_path.to_path_buf())
}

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
    run_sqlite_writer(
        root,
        python,
        &db_path,
        branch_rep.branch_enabled,
        append,
        files,
    )
}

/// Write a `coverage.py` v7 `.coverage` SQLite data file directly from raw runtime hits
/// and discovered in-scope paths with normalized statement hit lines (and without running
/// full Rust branch evaluation or report rendering).
#[allow(clippy::too_many_arguments)]
pub fn write_coverage_datafile_direct(
    root: &Path,
    python: Option<&Path>,
    config_data_file: Option<&str>,
    append: bool,
    branch_enabled: bool,
    in_scope_rel_paths: &[String],
    raw_cov: &FxHashMap<String, Vec<u32>>,
    raw_branches: &FxHashMap<String, Vec<(u32, i32)>>,
) -> Result<PathBuf> {
    let entries: Vec<(String, Vec<u32>)> = in_scope_rel_paths
        .iter()
        .map(|rel| {
            let hits = raw_cov.get(rel).cloned().unwrap_or_default();
            (rel.clone(), hits)
        })
        .collect();
    write_coverage_datafile_entries(
        root,
        python,
        config_data_file,
        append,
        branch_enabled,
        &entries,
        raw_cov,
        raw_branches,
    )
}

/// Write a `coverage.py` v7 `.coverage` SQLite data file from pre-normalized `(rel_path, hit_lines)`
/// entries (omitting unparseable files and preserving statement normalization when `coverage.py` is absent).
#[allow(clippy::too_many_arguments)]
pub fn write_coverage_datafile_entries(
    root: &Path,
    python: Option<&Path>,
    config_data_file: Option<&str>,
    append: bool,
    branch_enabled: bool,
    normalized_entries: &[(String, Vec<u32>)],
    raw_cov: &FxHashMap<String, Vec<u32>>,
    raw_branches: &FxHashMap<String, Vec<(u32, i32)>>,
) -> Result<PathBuf> {
    let db_path = resolve_data_file_path(root, config_data_file);
    let files: Vec<FileEntry> = normalized_entries
        .iter()
        .map(|(rel, hit_lines)| {
            let abs_path = root.join(rel);
            let raw_lines = raw_cov.get(rel).cloned().unwrap_or_default();
            let raw_arcs = if branch_enabled {
                raw_branches.get(rel).cloned().unwrap_or_default()
            } else {
                Vec::new()
            };
            FileEntry {
                path: abs_path.to_string_lossy().into_owned(),
                hit_lines: hit_lines.clone(),
                raw_lines,
                raw_arcs,
            }
        })
        .collect();
    run_sqlite_writer(root, python, &db_path, branch_enabled, append, files)
}

#[cfg(test)]
#[path = "cov_datafile_tests.rs"]
mod tests;
