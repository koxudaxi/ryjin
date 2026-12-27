//! Integration tests verifying `heki` static analysis engine upgrades in `ryjin`:
//! single-pass module/function fingerprinting, token-exact coverage & branch analysis,
//! static `unittest`/`pytest` discovery, Kleene `-m`/`-k` pruning, closure-local vs
//! imported-state hazard resolution, project layout discovery, and `PythonBuild`-filtered
//! native extension scanning.

use rustc_hash::{FxHashMap, FxHashSet};
use ryjin::replay_cache::{build_line_remap, fingerprint_module_source};
use ryjin::{affected, cli_custom_opts, collector, cov_config, coverage, doctor, pure_opt};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(0);

struct TempRepo {
    path: PathBuf,
}

impl TempRepo {
    fn new(tag: &str) -> Self {
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("ryjin_heki_upg_{tag}_{}_{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn write(&self, rel: &str, content: &str) {
        let p = self.path.join(rel);
        if let Some(par) = p.parent() {
            fs::create_dir_all(par).unwrap();
        }
        fs::write(p, content).unwrap();
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn write_minimal_elf_ext(path: &Path, mod_name: &str, init_sym: &str) {
    let mut strtab = Vec::new();
    strtab.push(0);
    let imp_off = strtab.len() as u32;
    strtab.extend_from_slice(init_sym.as_bytes());
    strtab.push(0);
    let exp_off = strtab.len() as u32;
    let exp_name = format!("PyInit_{mod_name}");
    strtab.extend_from_slice(exp_name.as_bytes());
    strtab.push(0);

    let sym_bytes = 3 * 24usize;
    let shdr_off = 64u64;
    let strtab_off = shdr_off + 3 * 64;
    let dynsym_off = strtab_off + strtab.len() as u64;
    let total = dynsym_off as usize + sym_bytes;
    let mut buf = vec![0u8; total];

    buf[0..4].copy_from_slice(&[0x7f, b'E', b'L', b'F']);
    buf[4] = 2;
    buf[5] = 1;
    buf[6] = 1;
    buf[16..18].copy_from_slice(&3u16.to_le_bytes());
    buf[18..20].copy_from_slice(&62u16.to_le_bytes());
    buf[20..24].copy_from_slice(&1u32.to_le_bytes());
    buf[40..48].copy_from_slice(&shdr_off.to_le_bytes());
    buf[52..54].copy_from_slice(&64u16.to_le_bytes());
    buf[58..60].copy_from_slice(&64u16.to_le_bytes());
    buf[60..62].copy_from_slice(&3u16.to_le_bytes());
    buf[62..64].copy_from_slice(&0u16.to_le_bytes());

    let put_shdr =
        |b: &mut [u8], idx: usize, sh_type: u32, off: u64, size: u64, link: u32, entsize: u64| {
            let base = shdr_off as usize + idx * 64;
            b[base + 4..base + 8].copy_from_slice(&sh_type.to_le_bytes());
            b[base + 24..base + 32].copy_from_slice(&off.to_le_bytes());
            b[base + 32..base + 40].copy_from_slice(&size.to_le_bytes());
            b[base + 40..base + 44].copy_from_slice(&link.to_le_bytes());
            b[base + 56..base + 64].copy_from_slice(&entsize.to_le_bytes());
        };
    put_shdr(&mut buf, 1, 3, strtab_off, strtab.len() as u64, 0, 0);
    put_shdr(&mut buf, 2, 11, dynsym_off, sym_bytes as u64, 1, 24);

    buf[strtab_off as usize..dynsym_off as usize].copy_from_slice(&strtab);

    let put_sym = |b: &mut [u8], idx: usize, name_off: u32, st_info: u8, st_shndx: u16| {
        let base = dynsym_off as usize + idx * 24;
        b[base..base + 4].copy_from_slice(&name_off.to_le_bytes());
        b[base + 4] = st_info;
        b[base + 6..base + 8].copy_from_slice(&st_shndx.to_le_bytes());
    };
    put_sym(&mut buf, 1, imp_off, 0x10, 0);
    put_sym(&mut buf, 2, exp_off, 0x12, 1);

    if let Some(par) = path.parent() {
        fs::create_dir_all(par).unwrap();
    }
    fs::write(path, buf).unwrap();
}

#[test]
fn replay_fingerprint_remaps_decorated_exit_arcs_overloads_and_column_zero_strings() {
    let old_src = "\
from typing import TYPE_CHECKING, overload

@overload
def coerce(x: int) -> int: ...

@overload
def coerce(x: str) -> str: ...

@lambda fn: fn
def coerce(x: int | str) -> int | str:
    if isinstance(x, int):
        return x + 1
    return x
";
    let new_src = "\
from typing import TYPE_CHECKING, overload

# Leading comment shift
if TYPE_CHECKING:
    from collections.abc import Mapping

@overload
def coerce(x: int) -> int: ...

@overload
def coerce(x: str) -> str: ...

@lambda fn: fn
def coerce(x: int | str) -> int | str:
    \"\"\"Added docstring without runtime change.\"\"\"
    if isinstance(x, int):
        return x + 1
    return x
";
    let old_fp = fingerprint_module_source(old_src);
    let new_fp = fingerprint_module_source(new_src);
    assert!(
        !old_fp.unsafe_ast_shift && !new_fp.unsafe_ast_shift,
        "@typing.overload definitions must not force unsafe_ast_shift"
    );
    assert_eq!(old_fp.top_level_fp, new_fp.top_level_fp);
    assert_eq!(
        old_fp.symbols["coerce"].body_fp,
        new_fp.symbols["coerce"].body_fp
    );
    // Decorator on line 9 in old_src -> line 13 in new_src (`co_firstlineno`).
    assert_eq!(old_fp.symbols["coerce"].first_lineno, 9);
    assert_eq!(new_fp.symbols["coerce"].first_lineno, 13);

    let remap = build_line_remap(&old_fp, &new_fp).expect("expected valid line bijection");
    assert_eq!(remap.map_arc_endpoint(-9), Some(-13));
    assert_eq!(remap.map_line(11), Some(16));
    assert_eq!(remap.map_line(12), Some(17));

    // Column-0 multiline string inside an indented method preserves leading whitespace changes.
    let cls_a = "\
class Formatter:
    def render(self) -> str:
        return \"\"\"header
  indented
\"\"\"
";
    let cls_b = "\
class Formatter:
    def render(self) -> str:
        return \"\"\"header
    indented
\"\"\"
";
    let fp_a = fingerprint_module_source(cls_a);
    let fp_b = fingerprint_module_source(cls_b);
    assert_ne!(
        fp_a.symbols["Formatter.render"].body_fp, fp_b.symbols["Formatter.render"].body_fp,
        "whitespace inside column-0 multiline string literal must alter method fingerprint"
    );
}

#[test]
fn coverage_and_branch_ast_handle_non_bytecode_stmts_body_comments_and_maturin_layout() {
    let repo = TempRepo::new("cov_maturin");
    repo.write(
        "pyproject.toml",
        "[build-system]\nbuild-backend = \"maturin\"\n\n[project]\nname = \"demo-pkg\"\nversion = \"0.1.0\"\n\n[tool.maturin]\npython-source = \"python\"\n",
    );
    repo.write("python/demo_pkg/__init__.py", "");
    repo.write(
        "python/demo_pkg/core.py",
        r#"from typing import overload as ov

STATE = 0

@ov
def parse(v: int) -> int:
    ...

@ov
def parse(v: str) -> str:
    pass

@register(
    "tag#not_a_comment"
)
def parse(v):
    global STATE
    (local_hint): int
    if False:
        dead_call()
    if v:
        # pragma: no cover - comment inside body must not exclude header
        STATE = 1
    return v
"#,
    );

    let mut raw_lines = FxHashMap::default();
    raw_lines.insert(
        "python/demo_pkg/core.py".to_string(),
        vec![1, 3, 5, 6, 9, 10, 13, 16, 21, 23, 24],
    );
    let mut raw_arcs = FxHashMap::default();
    raw_arcs.insert("python/demo_pkg/core.py".to_string(), vec![(21, 23)]);

    let cfg = cov_config::ResolvedCovConfig {
        sources: vec!["demo_pkg".to_string()],
        branch_enabled: true,
        exclude_patterns: vec![r"(?i)pragma: no\s*cover".to_string()],
        partial_branch_patterns: vec![r"(?i)pragma: no\s*branch".to_string()],
        ..Default::default()
    };
    let rep = coverage::analyze_coverage_with_branches(
        &repo.path,
        &raw_lines,
        &raw_arcs,
        &cfg,
        &FxHashSet::default(),
    );
    let fc = rep
        .summary
        .files
        .iter()
        .find(|f| f.rel_path == "python/demo_pkg/core.py")
        .expect("discovered python/demo_pkg/core.py via maturin python-source");

    // Excluded from executable_lines:
    // - line 7 (`...` in `@ov` stub) and line 11 (`pass` in `@ov` stub)
    // - line 17 (`global STATE`)
    // - line 18 (`(local_hint): int`)
    // - line 20 (`dead_call()` under `if False:`)
    for non_exec in [7u32, 11, 17, 18, 20] {
        assert!(
            !fc.executable_lines.contains(&non_exec),
            "line {non_exec} emits no runtime bytecode and must not be executable: {fc:?}"
        );
    }
    // Line 16 (`def parse(v):`) and line 21 (`if v:`) must be executable statements.
    assert!(
        fc.executable_lines.contains(&16),
        "missing def keyword line: {fc:?}"
    );
    assert!(
        fc.executable_lines.contains(&21),
        "comment inside body must not exclude `if v:` header: {fc:?}"
    );

    let bc = rep
        .file_branches
        .get("python/demo_pkg/core.py")
        .expect("branch coverage for core.py");
    assert_eq!(
        bc.total_branches, 2,
        "`if v:` on line 21 must retain its 2 branch arcs despite body comment: {bc:?}"
    );
    assert_eq!(bc.covered_branches, 1);
    assert_eq!(bc.missing_branches, vec![(21, 24)]);
}

#[test]
fn collector_pure_opt_io_lanes_and_doctor_use_semantic_pytest_and_hazard_models() {
    let repo = TempRepo::new("sem_pytest");
    #[cfg(windows)]
    let (py, sp) = (
        repo.path.join(".venv/Scripts/python.exe"),
        repo.path.join(".venv/Lib/site-packages"),
    );
    #[cfg(not(windows))]
    let (py, sp) = (
        repo.path.join(".venv/bin/python"),
        repo.path.join(".venv/lib/python3.14/site-packages"),
    );
    fs::create_dir_all(py.parent().unwrap()).unwrap();
    fs::write(&py, "").unwrap();
    fs::write(repo.path.join(".venv/pyvenv.cfg"), "version = 3.14.0\n").unwrap();

    // Stale Python 3.12 single-phase binary in site-packages must be ignored for Python 3.14.
    write_minimal_elf_ext(
        &sp.join("stale_c312.cpython-312-x86_64-linux-gnu.so"),
        "stale_c312",
        "PyModule_Create2",
    );

    repo.write("app_cfg.py", "import stale_c312\nDEBUG = False\n");
    repo.write(
        "tests/conftest.py",
        r#"import socket
import pytest

@pytest.fixture(scope="session")
def fixed_port_srv():
    s = socket.socket()
    s.bind(("127.0.0.1", 9123))
    return s
"#,
    );
    repo.write(
        "tests/test_unittest_cases.py",
        r#"import unittest

class WidgetChecks(unittest.TestCase):
    def test_addition(self):
        # Mentions billing_keyword only in comment and local variable
        billing_keyword = 2
        self.assertEqual(1 + 1, billing_keyword)
"#,
    );
    repo.write(
        "tests/test_integration_api.py",
        r#"import httpx
import pytest

@pytest.mark.integration
async def test_billing_keyword_fetch():
    items = []
    def record(val):
        nonlocal items
        items.append(val)
    record("ok")
    with pytest.raises(ValueError):
        raise ValueError(items[0])
"#,
    );
    repo.write(
        "tests/test_mutates_imported.py",
        r#"import app_cfg

def test_flip_debug():
    app_cfg.DEBUG = True
    assert app_cfg.DEBUG
"#,
    );

    // 1. Static collector discovers `WidgetChecks(unittest.TestCase)` without `Test` prefix
    //    and `@pytest.fixture(scope="session")`.
    let col = collector::collect_suite(&repo.path, &[], None).unwrap();
    let ut_file = col
        .files
        .iter()
        .find(|f| f.rel_path == "tests/test_unittest_cases.py")
        .expect("unittest file collected");
    assert_eq!(ut_file.tests.len(), 1);
    assert_eq!(
        ut_file.tests[0].node_id,
        "tests/test_unittest_cases.py::WidgetChecks::test_addition"
    );
    let cf_file = col
        .files
        .iter()
        .find(|f| f.rel_path == "tests/conftest.py")
        .expect("conftest collected");
    assert_eq!(cf_file.fixtures.len(), 1);
    assert_eq!(cf_file.fixtures[0].scope, "session");

    // 2. Full audit: zero false-positive zero-assert files (`self.assertEqual` & `pytest.raises`),
    //    imported module attribute write locks order, and nested closure `nonlocal` stays hermetic.
    let full_audit = pure_opt::audit_and_prune_test_files(&repo.path, &[], None, None);
    assert!(
        !full_audit
            .zero_assert_files
            .contains(&"tests/test_unittest_cases.py".to_string())
            && !full_audit
                .zero_assert_files
                .contains(&"tests/test_integration_api.py".to_string()),
        "unittest self.assertEqual and pytest.raises must count as assertions: {:?}",
        full_audit.zero_assert_files
    );
    assert!(
        full_audit
            .stateful_order_locked_files
            .contains(&"tests/test_mutates_imported.py".to_string()),
        "mutating imported module attribute must lock execution order: {:?}",
        full_audit.stateful_order_locked_files
    );
    assert_eq!(
        full_audit.hermetic_async_files,
        vec!["tests/test_integration_api.py".to_string()],
        "closure-internal nonlocal mutation must remain hermetic: {full_audit:?}"
    );
    assert_eq!(full_audit.non_hermetic_async_io_test_count, 0);

    // 3. Positive `-m integration` prunes files without `integration` in `all_marks`.
    let mark_audit =
        pure_opt::audit_and_prune_test_files(&repo.path, &[], None, Some("integration"));
    assert_eq!(
        mark_audit.surviving_test_files,
        vec!["tests/test_integration_api.py".to_string()]
    );

    // 4. `-k billing_keyword` prunes `test_unittest_cases.py` despite comment & local variable.
    let kw_audit =
        pure_opt::audit_and_prune_test_files(&repo.path, &[], Some("billing_keyword"), None);
    assert_eq!(
        kw_audit.surviving_test_files,
        vec!["tests/test_integration_api.py".to_string()]
    );

    // 5. `doctor` detects `@pytest.fixture(scope="session")` fixed port and ignores stale
    //    `.cpython-312` binary under Python 3.14.
    let doc = doctor::run_doctor_with_python(&repo.path, Some(&py)).unwrap();
    assert_eq!(
        doc.fixed_port_session_fixtures,
        vec!["tests/conftest.py".to_string()]
    );
    assert!(
        doc.single_phase_c_extensions.is_empty(),
        "mismatched cpython-312 binary must be ignored on Python 3.14: {:?}",
        doc.single_phase_c_extensions
    );
}

#[test]
fn affected_and_custom_opts_resolve_maturin_and_pytest_pythonpath_layouts() {
    let repo = TempRepo::new("layout_aff_opts");
    repo.write(
        "pyproject.toml",
        concat!(
            "[build-system]\nbuild-backend = \"maturin\"\n\n",
            "[project]\nname = \"ry-app\"\nversion = \"0.1.0\"\n\n",
            "[tool.maturin]\npython-source = \"python\"\n\n",
            "[tool.pytest.ini_options]\npythonpath = [\"test_support\"]\n",
        ),
    );
    repo.write("python/ry_app/__init__.py", "");
    repo.write(
        "python/ry_app/engine.py",
        "def compute() -> int:\n    return 42\n",
    );
    repo.write("python/ry_app/unrelated.py", "OTHER = 1\n");
    repo.write(
        "test_support/custom_flags.py",
        "def pytest_addoption(parser):\n    parser.addoption(\"--lane-mode\", default=\"fast\")\n",
    );
    repo.write("conftest.py", "pytest_plugins = [\"custom_flags\"]\n");
    repo.write(
        "tests/test_engine.py",
        "from ry_app.engine import compute\ndef test_c():\n    assert compute() == 42\n",
    );
    repo.write(
        "tests/test_unrelated.py",
        "from ry_app.unrelated import OTHER\ndef test_u():\n    assert OTHER == 1\n",
    );

    let aff =
        affected::compute_affected_tests(&repo.path, &[PathBuf::from("python/ry_app/engine.py")])
            .unwrap();
    assert!(!aff.fallback_full_suite);
    assert_eq!(aff.affected_test_files, vec!["tests/test_engine.py"]);

    let opts = cli_custom_opts::discover_custom_pytest_options(&repo.path, None);
    assert_eq!(
        opts.get("--lane-mode"),
        Some(cli_custom_opts::CustomOptArity::OneValue)
    );
}

#[test]
fn parenthesized_annotations_respect_python_version_and_future_annotations() {
    let repo = TempRepo::new("paren_ann");
    repo.write(
        "mod_eager.py",
        "\
flag = False
(m): int
class Box:
    (c): int
if flag:
    (b): int
def f():
    (loc): int
    return 1
",
    );
    repo.write(
        "mod_future.py",
        "\
from __future__ import annotations
flag = False
(m): int
class Box:
    (c): int
if flag:
    (b): int
def f():
    (loc): int
    return 1
",
    );

    let cfg_py313 = cov_config::ResolvedCovConfig {
        sources: vec!["mod_eager.py".to_string(), "mod_future.py".to_string()],
        branch_enabled: true,
        python_version: Some((3, 13)),
        ..Default::default()
    };
    let rep_313 = coverage::analyze_coverage_with_branches(
        &repo.path,
        &FxHashMap::default(),
        &FxHashMap::default(),
        &cfg_py313,
        &FxHashSet::default(),
    );
    let eager_313 = rep_313
        .summary
        .files
        .iter()
        .find(|f| f.rel_path == "mod_eager.py")
        .unwrap();
    for line in [2u32, 4, 6] {
        assert!(
            eager_313.executable_lines.contains(&line),
            "Python 3.13 eager `(x): T` line {line} must be executable: {eager_313:?}"
        );
    }
    assert!(
        !eager_313.executable_lines.contains(&8),
        "function-local `(loc): int` must stay non-executable: {eager_313:?}"
    );
    let eager_313_br = rep_313.file_branches.get("mod_eager.py").unwrap();
    assert_eq!(eager_313_br.total_branches, 2);
    assert_eq!(eager_313_br.missing_branches, vec![(5, 6), (5, 7)]);

    let future_313 = rep_313
        .summary
        .files
        .iter()
        .find(|f| f.rel_path == "mod_future.py")
        .unwrap();
    for line in [3u32, 5, 7, 9] {
        assert!(
            !future_313.executable_lines.contains(&line),
            "future-annotated `(x): T` line {line} must be elided: {future_313:?}"
        );
    }
    assert_eq!(
        rep_313
            .file_branches
            .get("mod_future.py")
            .unwrap()
            .total_branches,
        0
    );

    let cfg_py314 = cov_config::ResolvedCovConfig {
        sources: vec!["mod_eager.py".to_string()],
        branch_enabled: true,
        python_version: Some((3, 14)),
        ..Default::default()
    };
    let rep_314 = coverage::analyze_coverage_with_branches(
        &repo.path,
        &FxHashMap::default(),
        &FxHashMap::default(),
        &cfg_py314,
        &FxHashSet::default(),
    );
    let eager_314 = rep_314
        .summary
        .files
        .iter()
        .find(|f| f.rel_path == "mod_eager.py")
        .unwrap();
    for line in [2u32, 4, 6, 8] {
        assert!(
            !eager_314.executable_lines.contains(&line),
            "Python 3.14+ `(x): T` line {line} must be elided: {eager_314:?}"
        );
    }
    assert_eq!(
        rep_314
            .file_branches
            .get("mod_eager.py")
            .unwrap()
            .total_branches,
        0
    );
}

#[test]
fn review_regressions_external_bases_overlapping_roots_branches_shadowing_and_ext_filter() {
    // 1. External class base inheritance is retained under `-m integration`, and local import
    //    mutation inside an async test is excluded from `hermetic_async_files`.
    let repo = TempRepo::new("rev_mark_io");
    repo.write(
        "ext_bases.py",
        "import pytest\nclass Base:\n    pytestmark = pytest.mark.integration\n",
    );
    repo.write(
        "tests/test_inherited.py",
        "from ext_bases import Base\nclass TestSub(Base):\n    def test_x(self):\n        assert True\n",
    );
    repo.write("app_cfg.py", "DEBUG = False\n");
    repo.write(
        "tests/test_local_import_mut.py",
        "import asyncio\nasync def test_mut():\n    import app_cfg\n    app_cfg.DEBUG = True\n    await asyncio.sleep(0)\n    assert app_cfg.DEBUG\n",
    );
    let audit = pure_opt::audit_and_prune_test_files(&repo.path, &[], None, Some("integration"));
    assert!(
        audit
            .surviving_test_files
            .contains(&"tests/test_inherited.py".to_string()),
        "subclass of external base must not be pruned under -m integration: {audit:?}"
    );
    assert!(
        !audit
            .hermetic_async_files
            .contains(&"tests/test_local_import_mut.py".to_string()),
        "async test mutating function-local import must not be hermetic: {audit:?}"
    );

    // 2. Overlapping source roots preserve outer-root import identity and reject stale snapshots.
    let ov = TempRepo::new("rev_overlap");
    ov.write(
        "pyproject.toml",
        "[project]\nname = \"ov\"\nversion = \"0.1.0\"\n\n[tool.pytest.ini_options]\npythonpath = [\"src\", \"src/pkg\"]\n",
    );
    ov.write("src/pkg/__init__.py", "");
    ov.write("src/pkg/engine.py", "def compute() -> int:\n    return 7\n");
    ov.write(
        "tests/test_outer.py",
        "from pkg.engine import compute\ndef test_outer():\n    assert compute() == 7\n",
    );
    let aff =
        affected::compute_affected_tests(&ov.path, &[PathBuf::from("src/pkg/engine.py")]).unwrap();
    assert!(!aff.fallback_full_suite);
    assert_eq!(aff.affected_test_files, vec!["tests/test_outer.py"]);

    // Stale dep_graph_v3.json missing `source_roots` must be rejected by prefetch scoping.
    let sc = TempRepo::new("rev_stale_snap");
    sc.write(
        "pyproject.toml",
        "[build-system]\nbuild-backend = \"maturin\"\n\n[project]\nname = \"sc\"\nversion = \"0.1.0\"\n\n[tool.maturin]\npython-source = \"python\"\n",
    );
    sc.write("python/pkg/__init__.py", "");
    sc.write("python/pkg/dep.py", "import json\nX = json.dumps({})\n");
    sc.write(
        "python/pkg/test_mod.py",
        "from .dep import X\ndef test_x():\n    assert X\n",
    );
    let mod_meta = fs::metadata(sc.path.join("python/pkg/test_mod.py")).unwrap();
    let mtime_ns = mod_meta
        .modified()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    sc.write(
        ".ryjin_cache/dep_graph_v3.json",
        &format!(
            r#"{{"nodes":[{{"module_name":"python.pkg.test_mod","rel_path":"python/pkg/test_mod.py","mtime_ns":{mtime_ns},"size":{},"is_package":false,"is_conftest":false,"runtime_imports":[{{"module":"dep","imported_name":"X","level":1,"is_from":true,"prunable_tc":false}}]}}]}}"#,
            mod_meta.len()
        ),
    );
    let scoped = ryjin::prefetch::collect_target_scoped_external_imports(
        &sc.path,
        None,
        &["python/pkg/test_mod.py".to_string()],
        &[],
    );
    assert!(
        scoped.contains_key("json"),
        "stale snapshot without source_roots must not hide relative dep imports: {scoped:?}"
    );

    // 3. Unknown interpreter version with `requires-python = ">=3.11"` must not filter out py314 `.so`.
    let ext_repo = TempRepo::new("rev_ext_guess");
    #[cfg(windows)]
    let (py, sp) = (
        ext_repo.path.join(".venv/Scripts/python.exe"),
        ext_repo.path.join(".venv/Lib/site-packages"),
    );
    #[cfg(not(windows))]
    let (py, sp) = (
        ext_repo.path.join(".venv/bin/python"),
        ext_repo.path.join(".venv/lib/python3/site-packages"),
    );
    ext_repo.write(
        "pyproject.toml",
        "[project]\nname = \"extdemo\"\nversion = \"0.1.0\"\nrequires-python = \">=3.11\"\n",
    );
    fs::create_dir_all(py.parent().unwrap()).unwrap();
    fs::write(&py, "").unwrap();
    write_minimal_elf_ext(
        &sp.join("single_c314.cpython-314-x86_64-linux-gnu.so"),
        "single_c314",
        "PyModule_Create2",
    );
    let exts = ryjin::prefetch::find_single_phase_extensions(&ext_repo.path, Some(&py));
    assert!(
        exts.iter().any(|e| e.module == "single_c314"),
        "unknown interpreter version must not guess requires-python lower bound: {exts:?}"
    );

    // 4. Shadowed `@overload` alias retains stub body; annotation-only `if`/`else`/`match` arms
    //    keep distinct branch decisions while converging `if flag: hint: int / return 1` omits them.
    let cov_repo = TempRepo::new("rev_cov_shadow_br");
    cov_repo.write(
        "sample.py",
        "\
from typing import overload as ov

def make(ov):
    @ov
    def inner():
        pass
    return inner

def ann_if_else(flag):
    if flag:
        hint: int
    else:
        return 2
    return 1

def ann_else(flag):
    if flag:
        return 2
    else:
        hint: int
    return 1

def ann_only_if(flag):
    if flag:
        hint: int
    return 1

def ann_match(x):
    match x:
        case 1:
            hint: int
        case _:
            return 2
    return 1
",
    );
    let cfg = cov_config::ResolvedCovConfig {
        sources: vec!["sample.py".to_string()],
        branch_enabled: true,
        python_version: Some((3, 13)),
        ..Default::default()
    };
    let rep = coverage::analyze_coverage_with_branches(
        &cov_repo.path,
        &FxHashMap::default(),
        &FxHashMap::default(),
        &cfg,
        &FxHashSet::default(),
    );
    let fc = rep
        .summary
        .files
        .iter()
        .find(|f| f.rel_path == "sample.py")
        .unwrap();
    assert!(
        fc.executable_lines.contains(&6),
        "shadowed `@ov` must retain `pass` on line 6: {fc:?}"
    );
    let br = rep.file_branches.get("sample.py").unwrap();
    assert_eq!(
        br.total_branches, 6,
        "expected 2 branches each for lines 10, 17, 30 and 0 for line 24: {br:?}"
    );
    for expected_from in [10u32, 17, 30] {
        assert!(
            br.missing_branches
                .iter()
                .any(|&(from, _)| from == expected_from),
            "missing decision point on line {expected_from}: {br:?}"
        );
    }
    assert!(
        !br.missing_branches.iter().any(|&(from, _)| from == 24),
        "converging annotation-only `if` on line 24 must have no branch: {br:?}"
    );
}
