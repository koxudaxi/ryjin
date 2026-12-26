//! Integration tests covering the `heki v0.40.0` shared front-end APIs wired into `ryjin`.

use rustc_hash::{FxHashMap, FxHashSet};
use ryjin::{affected, cov_config, coverage, doctor, early_cutoff, prefetch, pytest_config};
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempRepo {
    path: PathBuf,
}

impl TempRepo {
    fn new(tag: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("ryjin_h40_{tag}_{}_{id}", std::process::id()));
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

#[test]
fn coverage_uses_clause_header_lines_and_dead_type_checking_clauses() {
    let repo = TempRepo::new("clause_hdr");
    repo.write("pkg/__init__.py", "");
    repo.write(
        "pkg/mod.py",
        r#"from typing import TYPE_CHECKING as TC

if not TC:
    VALUE = 1
else:
    DEAD_ONLY = 2

@lambda fn: fn
async def calc(
    x: int = (lambda: 0)(),
) -> dict[str, int]:
    if (
        x > 0
    ):
        return {"v": x}
    elif (
        x < 0
    ):
        return {"v": -x}
    else:
        return {"v": 0}
"#,
    );
    let mut hits: FxHashMap<String, Vec<u32>> = FxHashMap::default();
    hits.insert(
        "pkg/mod.py".to_string(),
        vec![1, 3, 4, 11, 13, 15, 17, 19, 21],
    );
    let cfg = cov_config::ResolvedCovConfig {
        sources: vec!["pkg".to_string()],
        omit: Vec::new(),
        run_include: Vec::new(),
        report_include: Vec::new(),
        exclude_patterns: ryjin::cov_exclude::default_exclude_patterns(),
        fail_under: None,
        branch_enabled: true,
    };
    let summary = coverage::analyze_coverage_with_branches(
        &repo.path,
        &hits,
        &FxHashMap::default(),
        &cfg,
        &FxHashSet::default(),
    );
    let file = summary
        .summary
        .files
        .iter()
        .find(|f| f.rel_path == "pkg/mod.py")
        .expect("pkg/mod.py in coverage summary");
    // Bare `else:` (line 20) and `if not TC: ... else: DEAD_ONLY = 2` (lines 5-6) must not be counted.
    assert!(
        !file.missing_lines.contains(&6),
        "dead else line must be excluded: {file:?}"
    );
    assert!(
        !file.hit_lines.contains(&20) && !file.missing_lines.contains(&20),
        "bare else: must not be a statement: {file:?}"
    );
    assert!(
        file.missing_lines.is_empty(),
        "expected 100% covered lines: {file:?}"
    );
}

#[test]
fn resolve_pytest_settings_preserves_linelist_and_testpaths_fallback() {
    let repo = TempRepo::new("pytest_settings");
    repo.write(
        "pytest.ini",
        "[pytest]\nfilterwarnings =\n    ignore:some msg with spaces:UserWarning\n    error::DeprecationWarning\ntestpaths = does_not_exist\n",
    );
    repo.write("tests/test_found.py", "def test_ok():\n    assert True\n");

    let s = heki_env::pytest_settings::resolve_pytest_settings(&repo.path, None);
    assert_eq!(
        s.filterwarnings(),
        vec![
            "ignore:some msg with spaces:UserWarning",
            "error::DeprecationWarning",
        ]
    );
    let active = pytest_config::resolve_active_settings(&repo.path, None, &[], None, &[]);
    assert_eq!(
        active.testpaths, None,
        "non-existent testpaths falls back to root"
    );

    let custom_cfg = repo.path.join("custom.ini");
    fs::write(&custom_cfg, "[pytest]\npython_files = check_*.py\n").unwrap();
    let s_ov = heki_env::pytest_settings::resolve_pytest_settings(
        &repo.path,
        Some(Path::new("custom.ini")),
    )
    .with_overrides(["python_files=verify_*.py"])
    .unwrap();
    assert_eq!(s_ov.python_files(), Some(vec!["verify_*.py".to_string()]));
}

#[test]
fn affected_uses_load_hints_and_keeps_unreferenced_json_fallback() {
    let repo = TempRepo::new("load_hints");
    repo.write("pkg/__init__.py", "");
    repo.write("pkg/dyn_target.py", "VAL = 1\n");
    repo.write("resources/rules.json", "{\"a\": 1}\n");
    repo.write("resources/unknown.json", "{\"b\": 2}\n");
    repo.write(
        "pkg/loader.py",
        r#"import importlib
from pathlib import Path

def load_dyn(name: str):
    return importlib.import_module(f"pkg.dyn_{name}")

def load_rules():
    return (Path("resources") / "rules.json").read_text()
"#,
    );
    repo.write(
        "tests/test_loader.py",
        "from pkg.loader import load_dyn, load_rules\ndef test_l(): assert load_dyn and load_rules\n",
    );
    repo.write("tests/test_other.py", "def test_o(): assert True\n");

    let dyn_aff =
        affected::compute_affected_tests(&repo.path, &[PathBuf::from("pkg/dyn_target.py")])
            .unwrap();
    assert!(!dyn_aff.fallback_full_suite);
    assert_eq!(dyn_aff.affected_test_files, vec!["tests/test_loader.py"]);

    let rules_aff =
        affected::compute_affected_tests(&repo.path, &[PathBuf::from("resources/rules.json")])
            .unwrap();
    assert!(!rules_aff.fallback_full_suite);
    assert_eq!(rules_aff.affected_test_files, vec!["tests/test_loader.py"]);

    let unknown_aff =
        affected::compute_affected_tests(&repo.path, &[PathBuf::from("resources/unknown.json")])
            .unwrap();
    assert!(
        unknown_aff.fallback_full_suite,
        "unreferenced JSON must fall back to full suite"
    );
}

#[test]
fn semantic_fingerprint_handles_comments_and_type_checking_guards() {
    let a = "from typing import TYPE_CHECKING\nif TYPE_CHECKING:\n    import mod_a\n\ndef f(x: int) -> int:\n    \"\"\"doc a\"\"\"\n    # comment a\n    return x + 1\n";
    let b = "from typing import TYPE_CHECKING\nif TYPE_CHECKING:\n    import mod_b\n\ndef f(x: int) -> int:\n    \"\"\"doc b\"\"\"\n    # comment b\n    return x + 1\n";
    assert_eq!(
        early_cutoff::semantic_hash_source(a).unwrap(),
        early_cutoff::semantic_hash_source(b).unwrap()
    );
    let c = b.replace("x + 1", "x + 2");
    assert_ne!(
        early_cutoff::semantic_hash_source(a).unwrap(),
        early_cutoff::semantic_hash_source(&c).unwrap()
    );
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
    buf[4] = 2; // ELFCLASS64
    buf[5] = 1; // ELFDATA2LSB
    buf[6] = 1; // EV_CURRENT
    buf[16..18].copy_from_slice(&3u16.to_le_bytes()); // ET_DYN
    buf[18..20].copy_from_slice(&62u16.to_le_bytes()); // EM_X86_64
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
    put_shdr(&mut buf, 1, 3, strtab_off, strtab.len() as u64, 0, 0); // SHT_STRTAB
    put_shdr(&mut buf, 2, 11, dynsym_off, sym_bytes as u64, 1, 24); // SHT_DYNSYM

    buf[strtab_off as usize..dynsym_off as usize].copy_from_slice(&strtab);

    let put_sym = |b: &mut [u8], idx: usize, name_off: u32, st_info: u8, st_shndx: u16| {
        let base = dynsym_off as usize + idx * 24;
        b[base..base + 4].copy_from_slice(&name_off.to_le_bytes());
        b[base + 4] = st_info;
        b[base + 6..base + 8].copy_from_slice(&st_shndx.to_le_bytes());
    };
    put_sym(&mut buf, 1, imp_off, 0x10, 0); // undefined imported init symbol
    put_sym(&mut buf, 2, exp_off, 0x12, 1); // defined PyInit_<mod_name>

    if let Some(par) = path.parent() {
        fs::create_dir_all(par).unwrap();
    }
    fs::write(path, buf).unwrap();
}

#[test]
fn doctor_no_longer_flags_stdlib_resource_as_single_phase_cext() {
    let repo = TempRepo::new("doctor_cext");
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
    write_minimal_elf_ext(&sp.join("legacy_ext.so"), "legacy_ext", "PyModule_Create2");
    write_minimal_elf_ext(&sp.join("multi_ext.so"), "multi_ext", "PyModuleDef_Init");

    repo.write(
        "app.py",
        "import resource\nimport legacy_ext\nimport multi_ext\nLIMIT = 1\n",
    );
    repo.write(
        "test_app.py",
        "from app import LIMIT\ndef test_l(): assert LIMIT == 1\n",
    );
    let rep = doctor::run_doctor_with_python(&repo.path, Some(&py)).unwrap();
    assert_eq!(
        rep.single_phase_c_extensions,
        vec!["app.py (legacy_ext)".to_string()],
        "only confirmed SinglePhase binaries must be flagged: {:?}",
        rep.single_phase_c_extensions
    );
    assert!(prefetch::compute_dist_info_fingerprint(&repo.path, Some(&py)).is_some());
}

#[test]
fn dist_info_fingerprint_restarts_warm_daemon_when_changed() {
    let py = std::env::var("RYJIN_TEST_PYTHON")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            if cfg!(windows) {
                "python".to_string()
            } else {
                "python3".to_string()
            }
        });
    let repo = TempRepo::new("dist_fp_daemon");
    repo.write("test_ok.py", "def test_ok():\n    assert True\n");

    let (ep, _, _) = ryjin::daemon::ensure_daemon(&repo.path, Some(Path::new(&py))).unwrap();
    let st1 = ryjin::daemon::send_rpc_endpoint(&ep, &json!({"cmd": "status"}), None).unwrap();
    let pid1 = st1["pid"].as_u64().unwrap();

    let run1 = ryjin::daemon::send_rpc_with_restart(
        &repo.path,
        Some(Path::new(&py)),
        &json!({
            "cmd": "run",
            "targets": ["test_ok.py"],
            "workers": 1,
            "dist_info_fingerprint": "fp-one",
        }),
        None,
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(run1["ok"].as_bool(), Some(true));

    let run2 = ryjin::daemon::send_rpc_with_restart(
        &repo.path,
        Some(Path::new(&py)),
        &json!({
            "cmd": "run",
            "targets": ["test_ok.py"],
            "workers": 1,
            "dist_info_fingerprint": "fp-two",
        }),
        None,
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(run2["ok"].as_bool(), Some(true));

    let st2 = ryjin::daemon::send_rpc_endpoint(&ep, &json!({"cmd": "status"}), None).unwrap();
    let pid2 = st2["pid"].as_u64().unwrap();
    assert_ne!(
        pid1, pid2,
        "changed dist_info_fingerprint must restart warm daemon"
    );

    let _ = ryjin::daemon::stop_daemon(&repo.path, Some(Path::new(&py)));
}

#[test]
fn collector_ignores_inactive_or_configured_testpaths_for_explicit_targets() {
    let repo = TempRepo::new("tp_clear");
    repo.write(
        "pyproject.toml",
        "[tool.pytest.ini_options]\ntestpaths = [\"tests\"]\n",
    );
    repo.write("tests/test_inside.py", "def test_in():\n    assert True\n");
    repo.write(
        "extra/test_outside.py",
        "def test_out():\n    assert True\n",
    );

    let explicit = ryjin::collector::discover_candidate_files_with_config(
        &repo.path,
        &[PathBuf::from("extra")],
        Some(&["test_*.py".to_string(), "*_test.py".to_string()]),
        Some(&["tests".to_string()]),
    );
    assert!(
        explicit
            .iter()
            .any(|p| p.ends_with("extra/test_outside.py")),
        "explicit directory target must not be filtered by configured testpaths: {explicit:?}"
    );

    let cleared = ryjin::collector::discover_candidate_files_with_config(
        &repo.path,
        &[],
        Some(&["test_*.py".to_string(), "*_test.py".to_string()]),
        None,
    );
    assert!(
        cleared.iter().any(|p| p.ends_with("extra/test_outside.py"))
            && cleared.iter().any(|p| p.ends_with("tests/test_inside.py")),
        "testpaths=None must disable config testpaths restriction: {cleared:?}"
    );
}

#[test]
fn affected_unions_dynamic_consumers_of_changed_data_files() {
    let repo = TempRepo::new("dyn_data");
    repo.write("pyproject.toml", "[tool.pytest.ini_options]\n");
    repo.write("app.py", "VALUE = 1\n");
    repo.write(
        "test_app.py",
        "from app import VALUE\ndef test_a(): assert VALUE == 1\n",
    );
    repo.write("test_data.py", "def test_d(): assert True\n");
    repo.write("data/schema.json", "{\"v\": 1}\n");

    let mut edges = FxHashMap::default();
    edges.insert(
        "data/schema.json".to_string(),
        vec!["test_data.py".to_string()],
    );
    coverage::merge_and_save_dyn_reach(&repo.path, &edges);

    let plan = affected::compute_affected_tests(
        &repo.path,
        &[PathBuf::from("app.py"), PathBuf::from("data/schema.json")],
    )
    .unwrap();
    assert!(
        !plan.fallback_full_suite,
        "expected targeted selection when both Python and dyn-reached data match"
    );
    assert!(
        plan.affected_test_files
            .contains(&"test_app.py".to_string()),
        "missing app consumer: {:?}",
        plan.affected_test_files
    );
    assert!(
        plan.affected_test_files
            .contains(&"test_data.py".to_string()),
        "missing dynamic consumer of changed data file: {:?}",
        plan.affected_test_files
    );
}
