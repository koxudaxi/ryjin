//! Integration tests for AST-sound hazard flags, semantic early cutoff introspection
//! guards, and `ryjin doctor` AST import/port/hazard analysis.

use ryjin::{doctor, early_cutoff, pure_opt};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempRepo {
    path: PathBuf,
}

impl TempRepo {
    fn new(label: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "ryjin_v040_hazards_{label}_{}_{}",
            std::process::id(),
            id
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn write(&self, rel: &str, content: &str) {
        let full = self.path.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(full, content).unwrap();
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
fn aliased_os_chdir_triggers_process_global_hazard_and_fork_doctor() {
    let repo = TempRepo::new("aliased_chdir");
    repo.write(
        "tests/test_chdir_alias.py",
        "from os import chdir as cd\n\ndef test_change_dir():\n    cd(\"/tmp\")\n    assert True\n",
    );

    let audit = pure_opt::audit_and_prune_test_files(&repo.path, &[], None, None);
    assert!(
        audit.requires_process_isolation,
        "aliased `from os import chdir as cd; cd(...)` must force process isolation"
    );
    assert_eq!(
        audit.stateful_order_locked_files,
        vec!["tests/test_chdir_alias.py".to_string()],
        "unrestored aliased chdir must lock file execution order"
    );

    let rep = doctor::run_doctor(&repo.path).unwrap();
    assert_eq!(
        rep.os_process_mutations,
        vec!["tests/test_chdir_alias.py".to_string()]
    );
    assert_eq!(rep.recommended_backend, "fork");
}

#[test]
fn comments_and_docstrings_preserve_early_cutoff_and_do_not_trigger_hazards() {
    // 1. `# doctest` and `"""mentions getsource"""` in comments/docstrings must not disable
    //    semantic early cutoff.
    let clean_a = r#"
# doctest mention in comment
def helper(x: int) -> int:
    """mentions getsource and __doc__ and linecache"""
    # another comment A
    return x + 1
"#;
    let clean_b = clean_a
        .replace("# another comment A", "# another comment B")
        .replace("mentions getsource", "still mentions getsource");
    assert_eq!(
        early_cutoff::semantic_hash_source(clean_a).unwrap(),
        early_cutoff::semantic_hash_source(&clean_b).unwrap(),
        "comments/docstrings mentioning doctest/getsource must stay semantically invariant"
    );

    // 2. Actual AST references to doctest, inspect.getsource, or __doc__ must fall back
    //    to raw source-byte hashing so comment/line shifts invalidate early cutoff.
    let real_doctest_a = "import doctest\ndef run():\n    return doctest.testmod()\n";
    let real_doctest_b = "# shifted\nimport doctest\ndef run():\n    return doctest.testmod()\n";
    assert_ne!(
        early_cutoff::semantic_hash_source(real_doctest_a).unwrap(),
        early_cutoff::semantic_hash_source(real_doctest_b).unwrap()
    );

    let real_getsource_a = "import inspect\ndef target():\n    return inspect.getsource(target)\n";
    let real_getsource_b =
        "import inspect\n# comment\ndef target():\n    return inspect.getsource(target)\n";
    assert_ne!(
        early_cutoff::semantic_hash_source(real_getsource_a).unwrap(),
        early_cutoff::semantic_hash_source(real_getsource_b).unwrap()
    );

    let real_doc_a = "def target():\n    \"\"\"doc\"\"\"\n    return target.__doc__\n";
    let real_doc_b = "def target():\n    \"\"\"doc changed\"\"\"\n    return target.__doc__\n";
    assert_ne!(
        early_cutoff::semantic_hash_source(real_doc_a).unwrap(),
        early_cutoff::semantic_hash_source(real_doc_b).unwrap()
    );

    // 3. `# monkeypatch os.chdir` in comments/docstrings must not trigger process-global hazards.
    let repo = TempRepo::new("comment_hazards");
    repo.write(
        "tests/test_clean_comments.py",
        r#"
# monkeypatch os.chdir os.umask os.putenv pytester testdir
def test_pure():
    """Never calls monkeypatch.setenv or os.chdir or sys.modules['x'] = 1."""
    assert 1 + 1 == 2
"#,
    );
    let audit = pure_opt::audit_and_prune_test_files(&repo.path, &[], None, None);
    assert!(
        !audit.requires_process_isolation,
        "comments/docstrings must not force process isolation"
    );
    assert!(
        audit.stateful_order_locked_files.is_empty(),
        "comments/docstrings must not lock file execution order"
    );

    let rep = doctor::run_doctor(&repo.path).unwrap();
    assert!(rep.os_process_mutations.is_empty());
    assert!(rep.module_global_mutations.is_empty());
    assert_eq!(rep.recommended_backend, "subinterp");
}

#[test]
fn doctor_fixed_port_session_fixture_uses_ast_literals_not_substrings() {
    let repo = TempRepo::new("fixed_port_ast");

    // Flagged: uvicorn.Config with literal port in 1024..=65535 inside session fixture.
    repo.write(
        "tests/conftest_uvicorn.py",
        r#"
import pytest
import uvicorn

@pytest.fixture(scope="session")
def api_server():
    return uvicorn.Config(app=None, host="127.0.0.1", port=8000)
"#,
    );

    // Flagged: aliased `@fixture(scope="session", name="...")` binding a literal port tuple.
    repo.write(
        "tests/conftest_bind.py",
        r#"
import socket
from pytest import fixture

@fixture(scope="session", name="raw_socket_server")
def _make_server():
    sock = socket.socket()
    sock.bind(("127.0.0.1", 9001))
    return sock
"#,
    );

    // Flagged: HTTPServer address tuple with fixed port.
    repo.write(
        "tests/conftest_http.py",
        r#"
from http.server import HTTPServer
import pytest

@pytest.fixture(scope="session")
def http_srv():
    return HTTPServer(("127.0.0.1", 8081), object)
"#,
    );

    // Ignored: docstring/comment port 8080, unrelated integer timeout=3000, ephemeral port=0.
    repo.write(
        "tests/conftest_safe.py",
        r#"
import socket
import pytest
import uvicorn

@pytest.fixture(scope="session")
def safe_server():
    """Reference note: # port 8080 in docstring is not a bind call."""
    # port 8080 in comment
    sock = socket.socket()
    sock.settimeout(3000)
    sock.bind(("127.0.0.1", 0))
    cfg = uvicorn.Config(app=None, port=0, timeout_keep_alive=3000)
    return sock, cfg

@pytest.fixture
def function_scoped_server():
    return uvicorn.Config(app=None, port=8080)
"#,
    );

    let rep = doctor::run_doctor(&repo.path).unwrap();
    assert_eq!(
        rep.fixed_port_session_fixtures,
        vec![
            "tests/conftest_bind.py".to_string(),
            "tests/conftest_http.py".to_string(),
            "tests/conftest_uvicorn.py".to_string(),
        ],
        "fixed-port session fixture detection must match AST literals only: {:?}",
        rep.fixed_port_session_fixtures
    );
}

#[test]
fn doctor_ignores_type_checking_only_single_phase_extension_imports() {
    let repo = TempRepo::new("doctor_tc_cext");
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

    // TYPE_CHECKING-only and __main__-only imports must not be flagged.
    repo.write(
        "typed_only.py",
        r#"
from typing import TYPE_CHECKING

if TYPE_CHECKING:
    import legacy_ext

if __name__ == "__main__":
    import legacy_ext

def ok() -> int:
    return 1
"#,
    );

    // Real runtime import in another module must still be flagged.
    repo.write("runtime_user.py", "import legacy_ext\nVALUE = 1\n");

    let rep = doctor::run_doctor_with_python(&repo.path, Some(&py)).unwrap();
    assert_eq!(
        rep.single_phase_c_extensions,
        vec!["runtime_user.py (legacy_ext)".to_string()],
        "TYPE_CHECKING and __main__ imports must not flag single-phase C extensions: {:?}",
        rep.single_phase_c_extensions
    );
    assert_eq!(rep.recommended_backend, "fork");

    // Remove the runtime importer -> doctor recommends subinterp and reports zero single-phase hits.
    fs::remove_file(repo.path.join("runtime_user.py")).unwrap();
    let rep_clean = doctor::run_doctor_with_python(&repo.path, Some(&py)).unwrap();
    assert!(rep_clean.single_phase_c_extensions.is_empty());
    assert_eq!(rep_clean.recommended_backend, "subinterp");
}

#[test]
fn semantic_hazards_and_fixtures_handle_soundness_edge_cases() {
    use heki_ast::{LineIndex, parse_module};
    use heki_env::{PythonVersion, RuntimeProfile};
    use heki_semantic::analyze_module;
    use ryjin::semantic_hazards::{
        ModuleHazardFlags, analyze_module_hazards, extract_file_fixture_usage,
        resolve_target_python_version,
    };

    let analyze = |src: &str| {
        let parsed = parse_module(src).unwrap();
        let sem = analyze_module(&parsed, src, RuntimeProfile::from(PythonVersion::PY314));
        analyze_module_hazards(&parsed, src, &sem)
    };

    // 1. Unaliased dotted import `import os.path` maps `os -> os` so `os.chdir` is detected.
    let ha_os = analyze("import os.path\ndef test_cd():\n    os.chdir('/tmp')\n");
    assert!(
        ha_os
            .flags
            .contains(ModuleHazardFlags::MUTATES_PROCESS_GLOBALS)
    );

    // 2. Mutated `t.TYPE_CHECKING = True` blocks pruning and hashes raw source.
    let tc_a =
        "import typing as t\nt.TYPE_CHECKING = True\nif t.TYPE_CHECKING:\n    import live1\n";
    let tc_b =
        "import typing as t\nt.TYPE_CHECKING = True\nif t.TYPE_CHECKING:\n    import live2\n";
    let ha_tc_a = analyze(tc_a);
    let ha_tc_b = analyze(tc_b);
    assert!(!ha_tc_a.can_prune_type_checking_binding("live1"));
    assert_ne!(ha_tc_a.module_init_fp, ha_tc_b.module_init_fp);

    // 3. Module-level call invoking undecorated helper preserves its body in `module_init_fp`.
    let call_a = "def build(): return 1\nvalue = build()\n";
    let call_b = "def build(): return 2\nvalue = build()\n";
    assert_ne!(
        analyze(call_a).module_init_fp,
        analyze(call_b).module_init_fp
    );

    // 4. Introspected docstring changes invalidate `module_init_fp`.
    let doc_a = "def f(): '1'\nprint(f.__doc__)\n";
    let doc_b = "def f(): '2'\nprint(f.__doc__)\n";
    assert_ne!(analyze(doc_a).module_init_fp, analyze(doc_b).module_init_fp);

    // 5. `@run_in_subprocess` still scans definition-time defaults and decorators.
    let sub_def = "import os\n@run_in_subprocess\ndef f(a=os.chdir('/tmp')): pass\n";
    assert!(
        analyze(sub_def)
            .flags
            .contains(ModuleHazardFlags::MUTATES_PROCESS_GLOBALS)
    );

    // 6. Annotated `TypeAlias` string references retain TYPE_CHECKING imports.
    let ta_src = "from typing import TYPE_CHECKING, TypeAlias\nif TYPE_CHECKING:\n    import Foo\nT: TypeAlias = 'Foo'\n";
    assert!(!analyze(ta_src).can_prune_type_checking_binding("Foo"));

    // 7. Function defaults with calls mark import-time side effects.
    let def_src = "def fn(arg=register()): pass\n";
    assert!(
        analyze(def_src)
            .flags
            .contains(ModuleHazardFlags::HAS_IMPORT_SIDE_EFFECTS)
    );

    // 8. Class-body `pytestmark` and positional 3rd `indirect` arg preserve fixture dependencies.
    let cls_src = r#"
import pytest
class TestExample:
    pytestmark = pytest.mark.usefixtures("cls_db")
    @pytest.mark.parametrize("param_db", [42], True)
    def testFoo(self, param_db, opt=1):
        pass
"#;
    let parsed_cls = parse_module(cls_src).unwrap();
    let usage = extract_file_fixture_usage(&parsed_cls, &LineIndex::from_source(cls_src));
    assert!(usage.requested_fixtures.contains("cls_db"));
    assert!(usage.requested_fixtures.contains("param_db"));
    assert!(!usage.requested_fixtures.contains("opt"));

    // 9. Explicit executable version beats unrelated `lib/python3.*` entries when no `pyvenv.cfg`.
    let repo = TempRepo::new("py_ver_prec");
    let py311 = repo.path.join("prefix/bin/python3.11");
    fs::create_dir_all(py311.parent().unwrap()).unwrap();
    fs::write(&py311, "").unwrap();
    fs::create_dir_all(repo.path.join("prefix/lib/python3.14")).unwrap();
    assert_eq!(
        resolve_target_python_version(&repo.path, Some(&py311)),
        PythonVersion::PY311
    );

    // 10. Mismatched keys and pop-before-write still flag MUTATES_SYS_MODULES.
    assert!(
        analyze("import sys\ndef test_mismatch(k1, k2):\n    sys.modules[k1] = object()\n    sys.modules.pop(k2, None)\n")
            .flags
            .contains(ModuleHazardFlags::MUTATES_SYS_MODULES)
    );
    assert!(
        analyze("import sys\ndef test_order(k):\n    try:\n        pass\n    finally:\n        sys.modules.pop(k, None)\n    sys.modules[k] = object()\n")
            .flags
            .contains(ModuleHazardFlags::MUTATES_SYS_MODULES)
    );

    // 11. Mutating a top-level class attribute (directly or via setattr) locks file order,
    // while ordinary `self.x = 1` inside a test class does not.
    let cls_mut_repo = TempRepo::new("top_cls_mut");
    cls_mut_repo.write(
        "tests/test_cls_mut.py",
        "class SharedRate:\n    rate = '3/sec'\n\ndef test_rate():\n    SharedRate.rate = '1/sec'\n",
    );
    cls_mut_repo.write(
        "tests/test_cls_setattr.py",
        "class SharedCfg:\n    flag = False\n\ndef test_cfg():\n    setattr(SharedCfg, 'flag', True)\n",
    );
    cls_mut_repo.write(
        "tests/test_cls_self.py",
        "class TestSuite:\n    def test_ok(self):\n        self.x = 1\n",
    );
    let cls_audit = pure_opt::audit_and_prune_test_files(&cls_mut_repo.path, &[], None, None);
    assert_eq!(
        cls_audit.stateful_order_locked_files,
        vec![
            "tests/test_cls_mut.py".to_string(),
            "tests/test_cls_setattr.py".to_string(),
        ]
    );

    // 12. Indirect `getattr(target, "__doc__")` blocks docstring erasure, and escaping `typing`
    // alias (`alias = t; alias.TYPE_CHECKING = True`) blocks TYPE_CHECKING pruning.
    let ga_a = "def target():\n    'v1'\n    return getattr(target, '__doc__')\n";
    let ga_b = "def target():\n    'v2'\n    return getattr(target, '__doc__')\n";
    let ha_ga_a = analyze(ga_a);
    assert!(
        ha_ga_a
            .flags
            .contains(ModuleHazardFlags::INTROSPECTS_SOURCE_OR_DOC)
    );
    assert_ne!(ha_ga_a.module_init_fp, analyze(ga_b).module_init_fp);

    let esc = "import typing as t\nalias = t\nalias.TYPE_CHECKING = True\nif t.TYPE_CHECKING:\n    import registry\n";
    assert!(!analyze(esc).can_prune_type_checking_binding("registry"));
}
