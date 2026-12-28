use super::*;
use crate::coverage::{CoverageSummary, FileCoverage};
use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};

static TEST_COUNTER: AtomicU64 = AtomicU64::new(1);

fn temp_dir(name: &str) -> PathBuf {
    let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "ryjin_cov_datafile_{name}_{}_{}",
        std::process::id(),
        id
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    fs::canonicalize(&dir).unwrap_or(dir)
}

fn python_bin() -> PathBuf {
    PathBuf::from(std::env::var("RYJIN_TEST_PYTHON").unwrap_or_else(|_| {
        if cfg!(windows) {
            "python".to_string()
        } else {
            "python3".to_string()
        }
    }))
}

struct ShardSpec<'a> {
    branch: bool,
    file_path: &'a Path,
    lines: &'a [u32],
    arcs: &'a [(u32, i32)],
    ctx: &'a str,
    tracer: Option<&'a str>,
}

fn create_shard_db(py: &Path, shard_path: &Path, spec: &ShardSpec<'_>) {
    let script = r#"
import json, sqlite3, sys
p = json.loads(sys.argv[1])
conn = sqlite3.connect(p["db"])
conn.executescript("""
CREATE TABLE coverage_schema (version integer);
CREATE TABLE meta (key text, value text, unique (key));
CREATE TABLE file (id integer primary key, path text, unique (path));
CREATE TABLE context (id integer primary key, context text, unique (context));
CREATE TABLE line_bits (file_id integer, context_id integer, numbits blob, unique (file_id, context_id));
CREATE TABLE arc (file_id integer, context_id integer, fromno integer, tono integer, unique (file_id, context_id, fromno, tono));
CREATE TABLE tracer (file_id integer primary key, tracer text);
""")
conn.execute("INSERT INTO coverage_schema (version) VALUES (7)")
conn.execute("INSERT INTO meta (key, value) VALUES ('version', '7.0.0')")
conn.execute("INSERT INTO meta (key, value) VALUES ('has_arcs', ?)", ("1" if p["branch"] else "0",))
conn.execute("INSERT INTO file (path) VALUES (?)", (p["file"],))
fid = conn.execute("SELECT id FROM file WHERE path = ?", (p["file"],)).fetchone()[0]
conn.execute("INSERT INTO context (context) VALUES (?)", (p["ctx"],))
cid = conn.execute("SELECT id FROM context WHERE context = ?", (p["ctx"],)).fetchone()[0]
if p["branch"]:
    for f_ln, t_ln in p["arcs"]:
        conn.execute("INSERT INTO arc (file_id, context_id, fromno, tono) VALUES (?, ?, ?, ?)", (fid, cid, f_ln, t_ln))
elif p["lines"]:
    buf = bytearray((max(p["lines"]) >> 3) + 1)
    for ln in p["lines"]:
        buf[ln >> 3] |= 1 << (ln & 7)
    conn.execute("INSERT INTO line_bits (file_id, context_id, numbits) VALUES (?, ?, ?)", (fid, cid, bytes(buf)))
if p["tracer"] is not None:
    conn.execute("INSERT INTO tracer (file_id, tracer) VALUES (?, ?)", (fid, p["tracer"]))
conn.commit()
conn.close()
"#;
    let payload = serde_json::json!({
        "db": shard_path.to_string_lossy(),
        "branch": spec.branch,
        "file": spec.file_path.to_string_lossy(),
        "lines": spec.lines,
        "arcs": spec.arcs,
        "ctx": spec.ctx,
        "tracer": spec.tracer,
    });
    let st = Command::new(py)
        .args(["-c", script, &payload.to_string()])
        .status()
        .unwrap();
    assert!(st.success(), "failed to seed shard db");
}

#[test]
fn combines_and_unlinks_parallel_shards_while_preserving_non_shards() {
    let dir = temp_dir("combine_shards");
    let py = python_bin();
    let mod_a = dir.join("a.py");
    let mod_b = dir.join("b.py");
    fs::write(&mod_a, "x = 1\ny = 2\nz = 3\n").unwrap();
    fs::write(&mod_b, "u = 1\nv = 2\n").unwrap();

    let shard_v7 = dir.join(".coverage.py314.myhost.pid4242.Xab12CDx");
    let shard_legacy = dir.join(".coverage.py314.legacyhost.4242.123456");
    let shard_corrupt = dir.join(".coverage.py314.myhost.pid9999.Xbad123x");
    let shard_incompat = dir.join(".coverage.py314.myhost.pid7777.Xarc123x");
    let prov_json = dir.join(".coverage.py314.json");
    let unrelated_db = dir.join(".coverage.other");
    let other_base_shard = dir.join(".coverage.otherhost.pid1111.Xzz9999x");

    create_shard_db(
        &py,
        &shard_v7,
        &ShardSpec {
            branch: false,
            file_path: &mod_a,
            lines: &[2],
            arcs: &[],
            ctx: "",
            tracer: Some("custom_tracer"),
        },
    );
    create_shard_db(
        &py,
        &shard_legacy,
        &ShardSpec {
            branch: false,
            file_path: &mod_b,
            lines: &[1, 2],
            arcs: &[],
            ctx: "child_ctx",
            tracer: None,
        },
    );
    create_shard_db(
        &py,
        &shard_incompat,
        &ShardSpec {
            branch: true,
            file_path: &mod_b,
            lines: &[],
            arcs: &[(1, 2)],
            ctx: "",
            tracer: None,
        },
    );
    fs::write(&shard_corrupt, b"not-a-sqlite-file").unwrap();
    fs::write(&prov_json, b"{\"provenance\": true}").unwrap();
    fs::write(&unrelated_db, b"unrelated").unwrap();
    create_shard_db(
        &py,
        &other_base_shard,
        &ShardSpec {
            branch: false,
            file_path: &mod_b,
            lines: &[1],
            arcs: &[],
            ctx: "",
            tracer: None,
        },
    );

    let branch_rep = BranchCoverageSummary {
        summary: CoverageSummary {
            total_statements: 3,
            covered_statements: 1,
            total_excluded: 0,
            percent: 33.33,
            files: vec![FileCoverage {
                rel_path: "a.py".into(),
                executable_lines: vec![1, 2, 3],
                hit_lines: vec![1],
                missing_lines: vec![2, 3],
                excluded_lines: vec![],
                percent: 33.33,
            }],
        },
        branch_enabled: false,
        total_branches: 0,
        covered_branches: 0,
        total_partial_branches: 0,
        branch_percent: 100.0,
        combined_percent: 33.33,
        file_branches: Default::default(),
    };
    let mut raw_cov = FxHashMap::default();
    raw_cov.insert("a.py".to_string(), vec![1]);
    let raw_branches = FxHashMap::default();

    let db_path = write_coverage_datafile(
        &dir,
        Some(&py),
        Some(".coverage.py314"),
        false,
        &branch_rep,
        &raw_cov,
        &raw_branches,
    )
    .unwrap();
    assert_eq!(db_path, dir.join(".coverage.py314"));
    assert!(!shard_v7.exists(), "v7 parallel shard must be unlinked");
    assert!(
        !shard_legacy.exists(),
        "legacy parallel shard must be unlinked"
    );
    assert!(prov_json.exists(), "provenance .json must be preserved");
    assert!(
        unrelated_db.exists(),
        "unrelated .coverage.other must be preserved"
    );
    assert!(
        shard_corrupt.exists(),
        "corrupt non-sqlite shard must not be deleted"
    );
    assert!(
        shard_incompat.exists(),
        "incompatible arc shard must not be deleted into line db"
    );
    assert!(
        other_base_shard.exists(),
        "shard for .coverage must not be stolen by .coverage.py314"
    );

    let inspect = Command::new(&py)
        .args([
            "-c",
            r#"
import json, os, sqlite3, sys
conn = sqlite3.connect(sys.argv[1])
def nb_to_lines(blob):
    out = []
    for i, b in enumerate(blob or b""):
        for bit in range(8):
            if b & (1 << bit):
                out.append(i * 8 + bit)
    return out
rows = {}
for path, ctx, nb in conn.execute(
    "SELECT file.path, context.context, line_bits.numbits "
    "FROM line_bits JOIN file ON file.id = line_bits.file_id "
    "JOIN context ON context.id = line_bits.context_id"
).fetchall():
    rows.setdefault(os.path.basename(path), {})[ctx] = nb_to_lines(nb)
tracers = {
    os.path.basename(p): t
    for p, t in conn.execute(
        "SELECT file.path, tracer.tracer FROM tracer JOIN file ON file.id = tracer.file_id"
    ).fetchall()
}
print(json.dumps({"rows": rows, "tracers": tracers}))
"#,
            db_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(inspect.status.success());
    let data: serde_json::Value = serde_json::from_slice(&inspect.stdout).unwrap();
    assert_eq!(data["rows"]["a.py"][""], serde_json::json!([1, 2]));
    assert_eq!(data["rows"]["b.py"]["child_ctx"], serde_json::json!([1, 2]));
    assert_eq!(data["tracers"]["a.py"], serde_json::json!("custom_tracer"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn combines_and_unlinks_branch_mode_parallel_shards() {
    let dir = temp_dir("combine_branch_shards");
    let py = python_bin();
    let mod_a = dir.join("a.py");
    fs::write(
        &mod_a,
        "def f(x):\n    if x:\n        return 1\n    return 2\n",
    )
    .unwrap();

    let shard_arc = dir.join(".coverage.myhost.pid5555.Xbr1234x");
    create_shard_db(
        &py,
        &shard_arc,
        &ShardSpec {
            branch: true,
            file_path: &mod_a,
            lines: &[],
            arcs: &[(2, 4), (4, -1)],
            ctx: "",
            tracer: None,
        },
    );

    let branch_rep = BranchCoverageSummary {
        summary: CoverageSummary {
            total_statements: 4,
            covered_statements: 3,
            total_excluded: 0,
            percent: 75.0,
            files: vec![FileCoverage {
                rel_path: "a.py".into(),
                executable_lines: vec![1, 2, 3, 4],
                hit_lines: vec![1, 2, 3],
                missing_lines: vec![4],
                excluded_lines: vec![],
                percent: 75.0,
            }],
        },
        branch_enabled: true,
        total_branches: 2,
        covered_branches: 1,
        total_partial_branches: 1,
        branch_percent: 50.0,
        combined_percent: 66.67,
        file_branches: Default::default(),
    };
    let mut raw_cov = FxHashMap::default();
    raw_cov.insert("a.py".to_string(), vec![1, 2, 3]);
    let mut raw_branches = FxHashMap::default();
    raw_branches.insert("a.py".to_string(), vec![(2, 3)]);

    let db_path = write_coverage_datafile(
        &dir,
        Some(&py),
        None,
        false,
        &branch_rep,
        &raw_cov,
        &raw_branches,
    )
    .unwrap();
    assert!(
        !shard_arc.exists(),
        "branch parallel shard must be unlinked"
    );

    let inspect = Command::new(&py)
        .args([
            "-c",
            r#"
import json, sqlite3, sys
conn = sqlite3.connect(sys.argv[1])
arcs = sorted(conn.execute("SELECT fromno, tono FROM arc").fetchall())
print(json.dumps(arcs))
"#,
            db_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(inspect.status.success());
    let arcs: Vec<(i64, i64)> = serde_json::from_slice(&inspect.stdout).unwrap();
    assert!(
        arcs.contains(&(2, 3)),
        "expected main arc (2, 3) in {arcs:?}"
    );
    assert!(
        arcs.contains(&(2, 4)),
        "expected shard arc (2, 4) in {arcs:?}"
    );

    let _ = fs::remove_dir_all(&dir);
}
