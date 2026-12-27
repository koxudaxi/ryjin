use heki_ast::{LineIndex, parse_module};
use rustc_hash::{FxHashMap, FxHashSet};
use ryjin::cov_config::ResolvedCovConfig;
use ryjin::cov_datafile::{write_coverage_datafile, write_coverage_datafile_entries};
use ryjin::cov_exclude::{
    CompiledRegex, ExcludeMatcher, LineExcludeTable, RegexScratch, default_partial_branch_patterns,
    evaluate_file_branches_with_dead_lines_and_partial, evaluate_file_branches_with_tables,
};
use ryjin::coverage::{
    analyze_coverage_with_branches, build_direct_cov_file_entries, discover_in_scope_cov_rel_paths,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static TEST_COUNTER: AtomicU64 = AtomicU64::new(1);

fn temp_dir(name: &str) -> PathBuf {
    let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "ryjin_cov_perf_direct_{name}_{}_{}",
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

fn dump_coverage_db(py: &Path, db_path: &Path) -> serde_json::Value {
    let script = r#"
import json, sqlite3, sys
conn = sqlite3.connect(sys.argv[1])
def nb_to_lines(blob):
    out = []
    for i, b in enumerate(blob or b""):
        for bit in range(8):
            if b & (1 << bit):
                out.append(i * 8 + bit)
    return out

files = sorted(row[0] for row in conn.execute("SELECT path FROM file").fetchall())
line_bits = {}
for path, ctx, nb in conn.execute(
    "SELECT file.path, context.context, line_bits.numbits "
    "FROM line_bits JOIN file ON file.id = line_bits.file_id "
    "JOIN context ON context.id = line_bits.context_id"
).fetchall():
    line_bits.setdefault(path, {})[ctx] = nb_to_lines(nb)

arcs = {}
for path, ctx, f_ln, t_ln in conn.execute(
    "SELECT file.path, context.context, arc.fromno, arc.tono "
    "FROM arc JOIN file ON file.id = arc.file_id "
    "JOIN context ON context.id = arc.context_id"
).fetchall():
    arcs.setdefault(path, {}).setdefault(ctx, []).append([f_ln, t_ln])
for per_ctx in arcs.values():
    for pairs in per_ctx.values():
        pairs.sort()

meta = dict(conn.execute("SELECT key, value FROM meta").fetchall())
conn.close()
print(json.dumps({
    "files": files,
    "line_bits": line_bits,
    "arcs": arcs,
    "has_arcs": meta.get("has_arcs"),
}, sort_keys=True))
"#;
    let out = Command::new(py)
        .args(["-c", script, db_path.to_str().unwrap()])
        .output()
        .expect("failed to inspect coverage sqlite db");
    assert!(
        out.status.success(),
        "inspect script failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("invalid json from inspect script")
}

fn create_shard_db(
    py: &Path,
    shard_path: &Path,
    branch: bool,
    file_path: &Path,
    lines: &[u32],
    arcs: &[(u32, i32)],
) {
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
conn.execute("INSERT INTO context (context) VALUES ('')")
cid = conn.execute("SELECT id FROM context WHERE context = ''").fetchone()[0]
if p["branch"]:
    for f_ln, t_ln in p["arcs"]:
        conn.execute(
            "INSERT INTO arc (file_id, context_id, fromno, tono) VALUES (?, ?, ?, ?)",
            (fid, cid, f_ln, t_ln),
        )
elif p["lines"]:
    buf = bytearray((max(p["lines"]) >> 3) + 1)
    for ln in p["lines"]:
        buf[ln >> 3] |= 1 << (ln & 7)
    conn.execute(
        "INSERT INTO line_bits (file_id, context_id, numbits) VALUES (?, ?, ?)",
        (fid, cid, bytes(buf)),
    )
conn.commit()
conn.close()
"#;
    let payload = serde_json::json!({
        "db": shard_path.to_string_lossy(),
        "branch": branch,
        "file": file_path.to_string_lossy(),
        "lines": lines,
        "arcs": arcs,
    });
    let st = Command::new(py)
        .args(["-c", script, &payload.to_string()])
        .status()
        .unwrap();
    assert!(st.success(), "failed to seed parallel shard db");
}

#[test]
fn regex_prefilter_and_scratch_match_all_pattern_shapes() {
    let cases: &[(&str, &[&str], &[&str])] = &[
        (
            r"(?i)pragma: no\s*cover",
            &[
                "x = 1  # pragma: no cover",
                "x = 1  # PRAGMA: NO COVER",
                "x = 1  # Pragma: NoCover",
                "x = 1  # pragma: no   cover",
            ],
            &["x = 1", "# pragma: cover", "pragma: yes cover", ""],
        ),
        (
            r"(?i)foo(?:(?-i)BAR)",
            &["fooBAR", "FOOBAR", "xx FoOBAR yy"],
            &["foobar", "FOObar", "bar", ""],
        ),
        (
            r"alpha|beta",
            &["alpha", "xx beta yy", "alpha beta"],
            &["gamma", "ALPH", ""],
        ),
        (
            r"(?:opt)?tail",
            &["tail", "opttail", "prefix tail suffix"],
            &["opt", "tai", ""],
        ),
        (
            r"(?:rep)+end",
            &["repend", "reprepend", "x repend y"],
            &["end", "reend", ""],
        ),
        (
            r"ab{2,3}c",
            &["abbc", "abbbc"],
            &["abc", "abbbbc", "ac", ""],
        ),
        (
            r"café\s+ok",
            &["café ok", "x café  ok y"],
            &["cafe ok", "café", ""],
        ),
        (r"^\s*$", &["", "   ", "\t "], &["x", " . "]),
    ];

    let mut shared_scratch = RegexScratch::new();
    for &(pat, positives, negatives) in cases {
        let re = CompiledRegex::compile(pat).unwrap_or_else(|| panic!("compile failed for {pat}"));
        for &line in positives {
            assert!(
                re.is_match(line),
                "expected `{pat}` to match `{line}` via is_match"
            );
            assert!(
                re.is_match_with_scratch(line, &mut shared_scratch),
                "expected `{pat}` to match `{line}` via scratch"
            );
        }
        for &line in negatives {
            assert!(
                !re.is_match(line),
                "expected `{pat}` not to match `{line}` via is_match"
            );
            assert!(
                !re.is_match_with_scratch(line, &mut shared_scratch),
                "expected `{pat}` not to match `{line}` via scratch"
            );
        }
    }
}

#[test]
fn line_exclude_table_matches_naive_scan_across_edge_case_files() {
    let sources = [
        "",
        "x = 1",
        "x = 1\n",
        "x = 1  # pragma: no cover\n",
        "a = 1\r\nb = 2  # PRAGMA: NO COVER\r\nc = 3\r\n",
        "if (\n    x > 0  # pragma: nocover\n):\n    pass\n",
        "if TYPE_CHECKING:\n    import os\nelse:\n    x = 1\n",
        "def f():\n    ...\n\n",
    ];
    let matchers = [
        ExcludeMatcher::new(&[]),
        ExcludeMatcher::default(),
        ExcludeMatcher::new(&[r"^\s*$".to_string()]),
        ExcludeMatcher::new(&[r"alpha|beta".to_string(), r"(?i)no\s*cover".to_string()]),
    ];

    for src in sources {
        let li = LineIndex::from_source(src);
        let max_line = li.line(src.len() as u32);
        for matcher in &matchers {
            let table = LineExcludeTable::build(&li, src, matcher);
            for s in 0..=(max_line + 2) {
                for e in 0..=(max_line + 2) {
                    let expected = !matcher.is_empty()
                        && (s..=e).any(|ln| {
                            li.line_text(src, ln)
                                .is_some_and(|t| matcher.is_excluded(t))
                        });
                    assert_eq!(
                        table.is_range_excluded(s, e),
                        expected,
                        "mismatch for src={src:?} range={s}..={e}"
                    );
                }
            }
        }
    }
}

#[test]
fn branch_evaluation_with_tables_and_binary_search_handles_complex_constructs() {
    let src = "\
def complex_flow(x, items, ctx_a, ctx_b):
    if (
        x > 0
        and x < 10
    ):
        total = 0
        for item in items:
            if item % 2 == 0:
                total += item
        with ctx_a():
            with ctx_b():
                match total:
                    case 0:
                        return 'zero'
                    case n if n > 5:
                        return 'big'
                    case _:
                        return 'small'
    elif (
        x == 0
    ):
        return 'eq'
    else:
        return 'neg'
";
    let parsed = parse_module(src).unwrap();
    let li = LineIndex::from_source(src);
    let exclude_matcher = ExcludeMatcher::default();
    let partial_matcher = ExcludeMatcher::new(&default_partial_branch_patterns());
    let exclude_table = LineExcludeTable::build(&li, src, &exclude_matcher);
    let partial_table = LineExcludeTable::build(&li, src, &partial_matcher);
    let dead_tc = FxHashSet::default();

    // Intentionally unsorted with duplicates to exercise both sorted and unsorted paths.
    let unsorted_arcs: Vec<(u32, i32)> = vec![
        (15, 16),
        (4, 6),
        (8, 9),
        (3, 4),
        (7, 8),
        (7, 10),
        (13, 15),
        (15, 17),
        (8, 7),
        (4, 19),
        (19, 22),
        (13, 14),
        (7, 8),
        (20, 24),
    ];
    let mut sorted_arcs = unsorted_arcs.clone();
    sorted_arcs.sort_unstable();
    sorted_arcs.dedup();

    let via_wrapper = evaluate_file_branches_with_dead_lines_and_partial(
        "m.py".into(),
        parsed.suite(),
        &li,
        src,
        &exclude_matcher,
        &partial_matcher,
        &dead_tc,
        &unsorted_arcs,
    );
    let via_tables_unsorted = evaluate_file_branches_with_tables(
        "m.py".into(),
        parsed.suite(),
        &li,
        &exclude_table,
        &partial_table,
        &dead_tc,
        &unsorted_arcs,
    );
    let via_tables_sorted = evaluate_file_branches_with_tables(
        "m.py".into(),
        parsed.suite(),
        &li,
        &exclude_table,
        &partial_table,
        &dead_tc,
        &sorted_arcs,
    );

    for other in [&via_tables_unsorted, &via_tables_sorted] {
        assert_eq!(via_wrapper.total_branches, other.total_branches);
        assert_eq!(via_wrapper.covered_branches, other.covered_branches);
        assert_eq!(via_wrapper.partial_branches, other.partial_branches);
        assert_eq!(via_wrapper.executed_branches, other.executed_branches);
        assert_eq!(via_wrapper.missing_branches, other.missing_branches);
    }
    // Every decision point (outer if, for, inner if, case 0, case n if, elif) is fully covered.
    assert_eq!(via_tables_sorted.total_branches, 12);
    assert_eq!(via_tables_sorted.covered_branches, 12);
    assert_eq!(via_tables_sorted.partial_branches, 0);
    assert!(via_tables_sorted.missing_branches.is_empty());
}

#[test]
fn direct_sqlite_writer_matches_analyzed_writer_for_lines_branches_nested_with_fork_and_shards() {
    let dir = temp_dir("direct_vs_analyzed");
    let py = python_bin();
    let pkg = dir.join("pkg");
    fs::create_dir_all(&pkg).unwrap();
    fs::write(pkg.join("__init__.py"), "").unwrap();

    // Generate 44 active modules (exceeding the 32-file POSIX fork threshold) plus 4 untouched
    // 0%-covered modules, including nested `with` blocks and multi-line statements.
    let mut raw_cov: FxHashMap<String, Vec<u32>> = FxHashMap::default();
    let mut raw_branches: FxHashMap<String, Vec<(u32, i32)>> = FxHashMap::default();

    // Module 0: nested `with` blocks and multi-line statement to exercise `_with_jump_fixers`.
    let nested_with_src = "\
from contextlib import nullcontext

def run_nested(flag):
    val = (
        1
        + 2
    )
    with nullcontext():
        with nullcontext():
            if flag:
                return val
            res = val + 1
    return res
";
    fs::write(pkg.join("nested_with.py"), nested_with_src).unwrap();
    raw_cov.insert(
        "pkg/nested_with.py".into(),
        vec![1, 3, 4, 5, 8, 9, 10, 12, 13],
    );
    raw_branches.insert(
        "pkg/nested_with.py".into(),
        vec![
            (1, 3),
            (4, 8),
            (8, 9),
            (9, 10),
            (10, 12),
            (12, 9),
            (9, 8),
            (8, 13),
            (13, -3),
        ],
    );

    for i in 0..43 {
        let name = format!("mod_{i:02}.py");
        let src =
            format!("def fn_{i}(x):\n    if x > {i}:\n        return x + 1\n    return x - 1\n");
        fs::write(pkg.join(&name), &src).unwrap();
        let rel = format!("pkg/{name}");
        if i % 2 == 0 {
            raw_cov.insert(rel.clone(), vec![1, 2, 3]);
            raw_branches.insert(rel, vec![(2, 3), (3, -1)]);
        } else {
            raw_cov.insert(rel.clone(), vec![1, 2, 3, 4]);
            raw_branches.insert(rel, vec![(2, 3), (3, -1), (2, 4), (4, -1)]);
        }
    }

    // 4 untouched 0%-covered files must still appear in the SQLite `file` table.
    for i in 0..4 {
        fs::write(
            pkg.join(format!("untouched_{i}.py")),
            format!("def unused_{i}():\n    return {i}\n"),
        )
        .unwrap();
    }

    // Also add an omitted file and a test file to confirm filtering parity.
    fs::write(pkg.join("ignored_gen.py"), "x = 1\n").unwrap();
    let tests_dir = dir.join("tests");
    fs::create_dir_all(&tests_dir).unwrap();
    fs::write(
        tests_dir.join("test_pkg.py"),
        "def test_ok():\n    assert True\n",
    )
    .unwrap();

    let collected_tests: FxHashSet<String> =
        ["tests/test_pkg.py".to_string()].into_iter().collect();

    for branch_enabled in [false, true] {
        let cfg = ResolvedCovConfig {
            sources: vec!["pkg".to_string()],
            omit: vec!["**/ignored_gen.py".to_string()],
            branch_enabled,
            ..ResolvedCovConfig::default()
        };

        let in_scope =
            discover_in_scope_cov_rel_paths(&dir, &cfg, &collected_tests, &raw_cov, &raw_branches);
        let analyzed =
            analyze_coverage_with_branches(&dir, &raw_cov, &raw_branches, &cfg, &collected_tests);
        let analyzed_rels: Vec<String> = analyzed
            .summary
            .files
            .iter()
            .map(|f| f.rel_path.clone())
            .collect();
        assert_eq!(
            in_scope, analyzed_rels,
            "discover_in_scope_cov_rel_paths must match analyze_coverage_with_branches"
        );
        assert!(in_scope.iter().any(|r| r == "pkg/untouched_0.py"));
        assert!(!in_scope.iter().any(|r| r == "pkg/ignored_gen.py"));
        assert!(!in_scope.iter().any(|r| r == "tests/test_pkg.py"));

        let mode = if branch_enabled { "branch" } else { "line" };
        let analyzed_db_name = format!(".coverage.{mode}.analyzed");
        let direct_db_name = format!(".coverage.{mode}.direct");

        // Seed identical parallel shards for both writers to verify shard merge + unlink parity.
        let shard_target = pkg.join("untouched_0.py");
        let shard_a = dir.join(format!("{analyzed_db_name}.host.pid101.Xab12CDx"));
        let shard_d = dir.join(format!("{direct_db_name}.host.pid101.Xab12CDx"));
        create_shard_db(
            &py,
            &shard_a,
            branch_enabled,
            &shard_target,
            &[1, 2],
            &[(1, 2), (2, -1)],
        );
        create_shard_db(
            &py,
            &shard_d,
            branch_enabled,
            &shard_target,
            &[1, 2],
            &[(1, 2), (2, -1)],
        );

        let db_analyzed = write_coverage_datafile(
            &dir,
            Some(&py),
            Some(&analyzed_db_name),
            false,
            &analyzed,
            &raw_cov,
            &raw_branches,
        )
        .unwrap();
        let entries =
            build_direct_cov_file_entries(&dir, &cfg, &collected_tests, &raw_cov, &raw_branches);
        let db_direct = write_coverage_datafile_entries(
            &dir,
            Some(&py),
            Some(&direct_db_name),
            false,
            branch_enabled,
            &entries,
            &raw_cov,
            &raw_branches,
        )
        .unwrap();

        assert!(
            !shard_a.exists(),
            "analyzed writer must unlink merged shard"
        );
        assert!(!shard_d.exists(), "direct writer must unlink merged shard");

        let snap_analyzed = dump_coverage_db(&py, &db_analyzed);
        let snap_direct = dump_coverage_db(&py, &db_direct);
        assert_eq!(
            snap_direct, snap_analyzed,
            "SQLite tables must be 100% identical in {mode} mode"
        );

        // Verify untouched_1.py is present in `file` table with 0 hits/arcs.
        let untouched_1_real = fs::canonicalize(pkg.join("untouched_1.py"))
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let files_arr = snap_direct["files"].as_array().unwrap();
        assert!(
            files_arr
                .iter()
                .any(|v| v.as_str() == Some(&untouched_1_real)),
            "0%-covered untouched file must be recorded in `file` table"
        );

        if branch_enabled {
            let nested_real = fs::canonicalize(pkg.join("nested_with.py"))
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let nested_arcs = snap_direct["arcs"][&nested_real][""].as_array().unwrap();
            let has_coverage = Command::new(&py)
                .args(["-c", "import coverage"])
                .status()
                .is_ok_and(|s| s.success());
            if has_coverage {
                assert!(
                    nested_arcs.contains(&serde_json::json!([4, 8])),
                    "multi-line statement arc (4, 8) missing: {nested_arcs:?}"
                );
                assert!(
                    nested_arcs.contains(&serde_json::json!([12, 13])),
                    "nested with exit arc (12, 13) missing: {nested_arcs:?}"
                );
            }
            assert!(
                nested_arcs.contains(&serde_json::json!([10, 12])),
                "branch arc (10, 12) missing: {nested_arcs:?}"
            );
            assert!(
                nested_arcs.contains(&serde_json::json!([13, -3])),
                "function exit arc (13, -3) missing: {nested_arcs:?}"
            );
        }

        // Exercise append mode on both DBs with a second batch of hits on mod_00.py.
        let mut raw_cov_2: FxHashMap<String, Vec<u32>> = FxHashMap::default();
        let mut raw_branches_2: FxHashMap<String, Vec<(u32, i32)>> = FxHashMap::default();
        raw_cov_2.insert("pkg/mod_00.py".into(), vec![1, 2, 4]);
        raw_branches_2.insert("pkg/mod_00.py".into(), vec![(2, 4), (4, -1)]);

        let analyzed_2 = analyze_coverage_with_branches(
            &dir,
            &raw_cov_2,
            &raw_branches_2,
            &cfg,
            &collected_tests,
        );
        write_coverage_datafile(
            &dir,
            Some(&py),
            Some(&analyzed_db_name),
            true,
            &analyzed_2,
            &raw_cov_2,
            &raw_branches_2,
        )
        .unwrap();
        let entries_2 = build_direct_cov_file_entries(
            &dir,
            &cfg,
            &collected_tests,
            &raw_cov_2,
            &raw_branches_2,
        );
        write_coverage_datafile_entries(
            &dir,
            Some(&py),
            Some(&direct_db_name),
            true,
            branch_enabled,
            &entries_2,
            &raw_cov_2,
            &raw_branches_2,
        )
        .unwrap();

        let snap_analyzed_appended = dump_coverage_db(&py, &db_analyzed);
        let snap_direct_appended = dump_coverage_db(&py, &db_direct);
        assert_eq!(
            snap_direct_appended, snap_analyzed_appended,
            "appended SQLite tables must be 100% identical in {mode} mode"
        );
    }

    let _ = fs::remove_dir_all(&dir);
}
