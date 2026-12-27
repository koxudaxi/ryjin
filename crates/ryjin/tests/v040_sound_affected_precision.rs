use ryjin::{affected, collector};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempRepo {
    path: PathBuf,
}

impl TempRepo {
    fn new(tag: &str) -> Self {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("ryjin_v040_aff_{tag}_{}_{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn write(&self, rel: &str, content: &str) -> PathBuf {
        let full = self.path.join(rel);
        if let Some(p) = full.parent() {
            std::fs::create_dir_all(p).unwrap();
        }
        std::fs::write(&full, content).unwrap();
        full
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[test]
fn type_checking_indirect_runtime_annotation_kept_while_unused_pruned() {
    let repo = TempRepo::new("tc_indirect");
    repo.write("pkg/__init__.py", "");
    repo.write("pkg/a.py", "class Base:\n    pass\n");
    repo.write("pkg/c.py", "class Payload:\n    value: int = 1\n");
    repo.write(
        "pkg/b.py",
        r#"from __future__ import annotations
from typing import TYPE_CHECKING
from pkg.a import Base

if TYPE_CHECKING:
    from pkg.c import Payload

class Sub(Base):
    payload: Payload
"#,
    );
    repo.write(
        "pkg/d.py",
        r#"from typing import TYPE_CHECKING

if TYPE_CHECKING:
    from pkg.c import Payload

def compute(x: int) -> int:
    return x + 1
"#,
    );
    repo.write(
        "tests/test_b.py",
        "from pkg.b import Sub\n\ndef test_sub():\n    assert Sub is not None\n",
    );
    repo.write(
        "tests/test_d.py",
        "from pkg.d import compute\n\ndef test_compute():\n    assert compute(1) == 2\n",
    );

    let aff = affected::compute_affected_tests(&repo.path, &[PathBuf::from("pkg/c.py")]).unwrap();
    assert!(!aff.fallback_full_suite);
    assert_eq!(aff.affected_test_files, vec!["tests/test_b.py"]);

    // Confirm dep_graph_v3.json records in_type_checking and prunable_tc accurately.
    let cache_path = repo.path.join(".ryjin_cache/dep_graph_v3.json");
    assert!(cache_path.is_file(), "dep_graph_v3.json must be written");
    let doc: Value = serde_json::from_slice(&std::fs::read(&cache_path).unwrap()).unwrap();
    let nodes = doc["nodes"].as_array().unwrap();
    let node_b = nodes.iter().find(|n| n["rel_path"] == "pkg/b.py").unwrap();
    let imp_b = node_b["runtime_imports"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["imported_name"] == "Payload")
        .expect("b.py must retain TYPE_CHECKING import Payload");
    assert_eq!(imp_b["in_type_checking"], true);
    assert_eq!(imp_b["prunable_tc"], false);

    let node_d = nodes.iter().find(|n| n["rel_path"] == "pkg/d.py").unwrap();
    let imp_d = node_d["runtime_imports"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["imported_name"] == "Payload")
        .expect("d.py records prunable TYPE_CHECKING import");
    assert_eq!(imp_d["in_type_checking"], true);
    assert_eq!(imp_d["prunable_tc"], true);
}

#[test]
fn patch_targets_and_file_relative_paths_invalidate_owning_tests() {
    let repo = TempRepo::new("patch_and_relpath");
    repo.write("pkg/__init__.py", "");
    repo.write("pkg/sub.py", "def fn():\n    return 1\n");
    repo.write(
        "pkg/other.py",
        "class Worker:\n    def run(self):\n        return 2\n",
    );
    repo.write("tests/data/fixture.json", "{\"v\": 1}\n");
    repo.write("tests/data/resolved.json", "{\"v\": 1}\n");
    repo.write("tests/data/joined.json", "{\"v\": 1}\n");
    repo.write("tests/sibling.json", "{\"v\": 1}\n");

    repo.write(
        "tests/test_mock_patch.py",
        r#"from unittest import mock

def test_mock():
    with mock.patch("pkg.sub.fn", return_value=42):
        assert True
"#,
    );
    repo.write(
        "tests/test_monkeypatch.py",
        r#"def test_mp(monkeypatch):
    monkeypatch.setattr("pkg.sub.fn", lambda: 99)
    assert True
"#,
    );
    repo.write(
        "tests/test_colon_patch.py",
        r#"import unittest.mock

def test_colon():
    with unittest.mock.patch("pkg.other:Worker.run", return_value=3):
        assert True
"#,
    );
    repo.write(
        "tests/test_rel_parent.py",
        r#"from pathlib import Path

def test_parent_asset():
    p = Path(__file__).parent / "data/fixture.json"
    assert p.name == "fixture.json"
"#,
    );
    repo.write(
        "tests/test_rel_resolve.py",
        r#"from pathlib import Path

def test_resolve_asset():
    text = (Path(__file__).resolve().parent / "data" / "resolved.json").read_text()
    assert text
"#,
    );
    repo.write(
        "tests/test_rel_with_name.py",
        r#"from pathlib import Path

def test_sibling_asset():
    p = Path(__file__).with_name("sibling.json")
    assert p.exists()
"#,
    );
    repo.write(
        "tests/test_rel_os_join.py",
        r#"import os

def test_join_asset():
    p = os.path.join(os.path.dirname(__file__), "data/joined.json")
    assert p
"#,
    );
    repo.write(
        "tests/test_unrelated.py",
        "def test_u():\n    assert True\n",
    );

    let aff_sub =
        affected::compute_affected_tests(&repo.path, &[PathBuf::from("pkg/sub.py")]).unwrap();
    assert!(!aff_sub.fallback_full_suite);
    assert_eq!(
        aff_sub.affected_test_files,
        vec!["tests/test_mock_patch.py", "tests/test_monkeypatch.py"]
    );

    let aff_other =
        affected::compute_affected_tests(&repo.path, &[PathBuf::from("pkg/other.py")]).unwrap();
    assert!(!aff_other.fallback_full_suite);
    assert_eq!(
        aff_other.affected_test_files,
        vec!["tests/test_colon_patch.py"]
    );

    for (asset, expected_test) in [
        ("tests/data/fixture.json", "tests/test_rel_parent.py"),
        ("tests/data/resolved.json", "tests/test_rel_resolve.py"),
        ("tests/sibling.json", "tests/test_rel_with_name.py"),
        ("tests/data/joined.json", "tests/test_rel_os_join.py"),
    ] {
        let aff = affected::compute_affected_tests(&repo.path, &[PathBuf::from(asset)]).unwrap();
        assert!(!aff.fallback_full_suite, "{asset} must not fall back");
        assert_eq!(
            aff.affected_test_files,
            vec![expected_test],
            "editing {asset} must select {expected_test}"
        );
    }
}

#[test]
fn pure_barrel_forwarding_narrows_and_widens_fail_closed() {
    let repo = TempRepo::new("barrel_forwarding");
    let clean_init =
        "from .alpha import alpha\nfrom .beta import beta\n\n__all__ = [\"alpha\", \"beta\"]\n";
    let clean_alpha = "def alpha():\n    return 1\n";
    let clean_beta = "def beta():\n    return 2\n";
    let clean_test_beta = "from pkg import beta\n\ndef test_beta():\n    assert beta() == 2\n";

    repo.write("pkg/__init__.py", clean_init);
    repo.write("pkg/alpha.py", clean_alpha);
    repo.write("pkg/beta.py", clean_beta);
    repo.write(
        "tests/test_alpha.py",
        "from pkg import alpha\n\ndef test_alpha():\n    assert alpha() == 1\n",
    );
    repo.write("tests/test_beta.py", clean_test_beta);

    // Warm dep_graph_v3.json + dep_baseline_v1.json.
    let warm = affected::compute_affected_tests(&repo.path, &[]).unwrap();
    assert!(!warm.fallback_full_suite);
    assert!(repo.path.join(".ryjin_cache/dep_graph_v3.json").is_file());
    assert!(
        repo.path
            .join(".ryjin_cache/dep_baseline_v1.json")
            .is_file()
    );

    // 1. Pure function body edit in pkg/alpha.py selects ONLY test_alpha.py, NOT test_beta.py.
    repo.write("pkg/alpha.py", "def alpha():\n    return 100\n");
    let aff_pure =
        affected::compute_affected_tests(&repo.path, &[PathBuf::from("pkg/alpha.py")]).unwrap();
    assert!(!aff_pure.fallback_full_suite);
    assert_eq!(aff_pure.affected_test_files, vec!["tests/test_alpha.py"]);

    // 2. Adding an import-time side effect in pkg/alpha.py widens back to BOTH tests.
    repo.write(
        "pkg/alpha.py",
        "BOOT = list(range(3))\n\ndef alpha():\n    return 100\n",
    );
    let aff_side =
        affected::compute_affected_tests(&repo.path, &[PathBuf::from("pkg/alpha.py")]).unwrap();
    assert!(!aff_side.fallback_full_suite);
    assert_eq!(
        aff_side.affected_test_files,
        vec!["tests/test_alpha.py", "tests/test_beta.py"]
    );

    // Restore pure alpha and warm baseline.
    repo.write("pkg/alpha.py", clean_alpha);
    let _ = affected::compute_affected_tests(&repo.path, &[]).unwrap();

    // 3. Adding PEP 562 __getattr__ in pkg/__init__.py widens back safely.
    repo.write(
        "pkg/__init__.py",
        &format!("{clean_init}\ndef __getattr__(name):\n    raise AttributeError(name)\n"),
    );
    repo.write("pkg/alpha.py", "def alpha():\n    return 200\n");
    let aff_getattr =
        affected::compute_affected_tests(&repo.path, &[PathBuf::from("pkg/alpha.py")]).unwrap();
    assert!(!aff_getattr.fallback_full_suite);
    assert_eq!(
        aff_getattr.affected_test_files,
        vec!["tests/test_alpha.py", "tests/test_beta.py"]
    );

    // Restore clean __init__.py and warm baseline.
    repo.write("pkg/__init__.py", clean_init);
    repo.write("pkg/alpha.py", clean_alpha);
    let _ = affected::compute_affected_tests(&repo.path, &[]).unwrap();

    // 4. Adding mock.patch("pkg.beta") disables barrel forwarding for pkg.beta and widens safely.
    repo.write(
        "tests/test_beta.py",
        "from unittest import mock\nfrom pkg import beta\n\ndef test_beta():\n    with mock.patch(\"pkg.beta\", return_value=7):\n        assert beta() == 2\n",
    );
    repo.write("pkg/alpha.py", "def alpha():\n    return 300\n");
    let aff_patched =
        affected::compute_affected_tests(&repo.path, &[PathBuf::from("pkg/alpha.py")]).unwrap();
    assert!(!aff_patched.fallback_full_suite);
    assert_eq!(
        aff_patched.affected_test_files,
        vec!["tests/test_alpha.py", "tests/test_beta.py"]
    );
}

#[test]
fn conftest_fixture_level_invalidation_and_fallbacks() {
    let repo = TempRepo::new("conftest_fixtures");
    let base_conftest = r#"import pytest

@pytest.fixture
def fx_inner():
    return 1

@pytest.fixture
def fx_outer(fx_inner):
    return fx_inner + 10

@pytest.fixture
def fx_use():
    return "use"

@pytest.fixture
def fx_modmark():
    return "modmark"

@pytest.fixture
def fx_indirect(request):
    return request.param

@pytest.fixture(name="alias_fx")
def _impl_alias():
    return "alias"

@pytest.fixture(autouse=True)
def auto_guard():
    return True
"#;
    repo.write("tests/conftest.py", base_conftest);
    repo.write(
        "tests/test_chain.py",
        "def test_chain(fx_outer):\n    assert fx_outer == 11\n",
    );
    repo.write(
        "tests/test_usefixtures.py",
        "import pytest\n\n@pytest.mark.usefixtures(\"fx_use\")\ndef test_u():\n    assert True\n",
    );
    repo.write(
        "tests/test_modmark.py",
        "import pytest\n\npytestmark = pytest.mark.usefixtures(\"fx_modmark\")\n\ndef test_m():\n    assert True\n",
    );
    repo.write(
        "tests/test_indirect.py",
        "import pytest\n\n@pytest.mark.parametrize(\"fx_indirect\", [1, 2], indirect=True)\ndef test_ind(fx_indirect):\n    assert fx_indirect > 0\n",
    );
    repo.write(
        "tests/test_non_indirect.py",
        "import pytest\n\n@pytest.mark.parametrize(\"fx_indirect\", [1, 2])\ndef test_plain_param(fx_indirect):\n    assert fx_indirect > 0\n",
    );
    repo.write(
        "tests/test_alias.py",
        "def test_al(alias_fx):\n    assert alias_fx == 'alias'\n",
    );
    repo.write(
        "tests/test_plain.py",
        "def test_plain():\n    assert True\n",
    );

    let all_tests = vec![
        "tests/test_alias.py",
        "tests/test_chain.py",
        "tests/test_indirect.py",
        "tests/test_modmark.py",
        "tests/test_non_indirect.py",
        "tests/test_plain.py",
        "tests/test_usefixtures.py",
    ];

    // Warm cache + baseline.
    let _ = affected::compute_affected_tests(&repo.path, &[]).unwrap();

    // 1. Transitive fixture chain: editing fx_inner selects ONLY test_chain.py.
    repo.write(
        "tests/conftest.py",
        &base_conftest.replace("return 1", "return 99"),
    );
    let aff_chain =
        affected::compute_affected_tests(&repo.path, &[PathBuf::from("tests/conftest.py")])
            .unwrap();
    assert!(!aff_chain.fallback_full_suite);
    assert_eq!(aff_chain.affected_test_files, vec!["tests/test_chain.py"]);

    // 2. @pytest.mark.usefixtures("fx_use") selects ONLY test_usefixtures.py.
    repo.write("tests/conftest.py", base_conftest);
    let _ = affected::compute_affected_tests(&repo.path, &[]).unwrap();
    repo.write(
        "tests/conftest.py",
        &base_conftest.replace("return \"use\"", "return \"use2\""),
    );
    let aff_use =
        affected::compute_affected_tests(&repo.path, &[PathBuf::from("tests/conftest.py")])
            .unwrap();
    assert_eq!(
        aff_use.affected_test_files,
        vec!["tests/test_usefixtures.py"]
    );

    // 3. Module pytestmark = pytest.mark.usefixtures("fx_modmark") selects ONLY test_modmark.py.
    repo.write("tests/conftest.py", base_conftest);
    let _ = affected::compute_affected_tests(&repo.path, &[]).unwrap();
    repo.write(
        "tests/conftest.py",
        &base_conftest.replace("return \"modmark\"", "return \"modmark2\""),
    );
    let aff_mod =
        affected::compute_affected_tests(&repo.path, &[PathBuf::from("tests/conftest.py")])
            .unwrap();
    assert_eq!(aff_mod.affected_test_files, vec!["tests/test_modmark.py"]);

    // 4. @pytest.mark.parametrize("fx_indirect", ..., indirect=True) selects test_indirect.py
    //    and NOT test_non_indirect.py.
    repo.write("tests/conftest.py", base_conftest);
    let _ = affected::compute_affected_tests(&repo.path, &[]).unwrap();
    repo.write(
        "tests/conftest.py",
        &base_conftest.replace("return request.param", "return request.param + 1"),
    );
    let aff_ind =
        affected::compute_affected_tests(&repo.path, &[PathBuf::from("tests/conftest.py")])
            .unwrap();
    assert_eq!(aff_ind.affected_test_files, vec!["tests/test_indirect.py"]);

    // 5. @pytest.fixture(name="alias_fx") selects ONLY test_alias.py.
    repo.write("tests/conftest.py", base_conftest);
    let _ = affected::compute_affected_tests(&repo.path, &[]).unwrap();
    repo.write(
        "tests/conftest.py",
        &base_conftest.replace("return \"alias\"", "return \"alias2\""),
    );
    let aff_alias =
        affected::compute_affected_tests(&repo.path, &[PathBuf::from("tests/conftest.py")])
            .unwrap();
    assert_eq!(aff_alias.affected_test_files, vec!["tests/test_alias.py"]);

    // 6. Editing autouse=True fixture falls back to ALL tests under tests/.
    repo.write("tests/conftest.py", base_conftest);
    let _ = affected::compute_affected_tests(&repo.path, &[]).unwrap();
    repo.write(
        "tests/conftest.py",
        &base_conftest.replace("return True", "return False"),
    );
    let aff_auto =
        affected::compute_affected_tests(&repo.path, &[PathBuf::from("tests/conftest.py")])
            .unwrap();
    assert_eq!(aff_auto.affected_test_files, all_tests);

    // 7. Adding a comment outside fixture bodies changes conftest.module_init_fp and falls back.
    repo.write("tests/conftest.py", base_conftest);
    let _ = affected::compute_affected_tests(&repo.path, &[]).unwrap();
    repo.write(
        "tests/conftest.py",
        &format!("# top-level comment outside fixtures\n{base_conftest}"),
    );
    let aff_comment =
        affected::compute_affected_tests(&repo.path, &[PathBuf::from("tests/conftest.py")])
            .unwrap();
    assert_eq!(aff_comment.affected_test_files, all_tests);

    // 8. Editing a pytest_collection_modifyitems hook in conftest.py falls back to ALL tests.
    let hook_conftest =
        format!("{base_conftest}\ndef pytest_collection_modifyitems(items):\n    return None\n");
    repo.write("tests/conftest.py", &hook_conftest);
    let _ = affected::compute_affected_tests(&repo.path, &[]).unwrap();
    repo.write(
        "tests/conftest.py",
        &hook_conftest.replace("return None", "items.reverse()"),
    );
    let aff_hook =
        affected::compute_affected_tests(&repo.path, &[PathBuf::from("tests/conftest.py")])
            .unwrap();
    assert_eq!(aff_hook.affected_test_files, all_tests);

    // 9. Non-literal request.getfixturevalue(var) anywhere in subtree forces full subtree fallback.
    repo.write("tests/conftest.py", base_conftest);
    repo.write(
        "tests/test_dyn_gfv.py",
        "def test_dyn(request):\n    name = 'fx_inner'\n    assert request.getfixturevalue(name)\n",
    );
    let _ = affected::compute_affected_tests(&repo.path, &[]).unwrap();
    repo.write(
        "tests/conftest.py",
        &base_conftest.replace("return 1", "return 777"),
    );
    let aff_dyn =
        affected::compute_affected_tests(&repo.path, &[PathBuf::from("tests/conftest.py")])
            .unwrap();
    let mut expected_with_dyn = all_tests;
    expected_with_dyn.push("tests/test_dyn_gfv.py");
    expected_with_dyn.sort();
    assert_eq!(aff_dyn.affected_test_files, expected_with_dyn);
}

#[test]
fn pytest_plugins_literal_and_dynamic_and_collector_unification() {
    let repo = TempRepo::new("plugins_and_collector");
    repo.write("tests/__init__.py", "");
    repo.write(
        "tests/my_plugin.py",
        "import pytest\n\n@pytest.fixture\ndef plug_fx():\n    return 1\n",
    );
    repo.write(
        "tests/conftest.py",
        "pytest_plugins = [\"tests.my_plugin\"]\n\nimport pytest\n\n@pytest.fixture(name=\"renamed_fx\")\ndef _hidden():\n    return 1\n",
    );
    repo.write(
        "tests/test_ok.py",
        "# os.environ in comment must not trigger ForkIsolated\ndef test_pure():\n    msg = 'monkeypatch'\n    assert msg\n",
    );
    repo.write(
        "tests/test_env.py",
        "import os\n\ndef test_mut():\n    os.environ['RYJIN_K'] = '1'\n    assert True\n",
    );

    // Collector uses extract_fixture_def_meta (name="renamed_fx") and AST hazard flags.
    let coll = collector::collect_suite(&repo.path, &[], None).unwrap();
    let conftest_fc = coll
        .files
        .iter()
        .find(|f| f.rel_path == "tests/conftest.py")
        .unwrap();
    assert!(
        conftest_fc.fixtures.iter().any(|f| f.name == "renamed_fx"),
        "collector must resolve @pytest.fixture(name=\"renamed_fx\"): {:?}",
        conftest_fc.fixtures
    );
    let pure_fc = coll
        .files
        .iter()
        .find(|f| f.rel_path == "tests/test_ok.py")
        .unwrap();
    assert_eq!(pure_fc.file_isolation, collector::IsolationTier::ThreadSafe);
    let env_fc = coll
        .files
        .iter()
        .find(|f| f.rel_path == "tests/test_env.py")
        .unwrap();
    assert_eq!(
        env_fc.file_isolation,
        collector::IsolationTier::ForkIsolated
    );

    // Editing literal pytest_plugins module invalidates the conftest subtree.
    let aff_plug =
        affected::compute_affected_tests(&repo.path, &[PathBuf::from("tests/my_plugin.py")])
            .unwrap();
    assert!(!aff_plug.fallback_full_suite);
    assert_eq!(
        aff_plug.affected_test_files,
        vec!["tests/test_env.py", "tests/test_ok.py"]
    );

    // Dynamic pytest_plugins on a test file is conservatively included on any module change.
    repo.write("pkg/extra.py", "X = 1\n");
    repo.write(
        "tests/test_dyn_plugins.py",
        "def _load():\n    return []\n\npytest_plugins = _load()\n\ndef test_d():\n    assert True\n",
    );
    let aff_dyn_plug =
        affected::compute_affected_tests(&repo.path, &[PathBuf::from("pkg/extra.py")]).unwrap();
    assert!(
        aff_dyn_plug
            .affected_test_files
            .contains(&"tests/test_dyn_plugins.py".to_string()),
        "dynamic pytest_plugins test file must be conservatively selected: {:?}",
        aff_dyn_plug.affected_test_files
    );
}

#[test]
fn collect_static_imported_modules_scans_beyond_64_files_and_reads_v3_cache() {
    let repo = TempRepo::new("static_imports_75");
    for i in 0..75 {
        repo.write(
            &format!("pkg/m_{i:03}.py"),
            &format!("import ext_mod_{i:03}\nX = {i}\n"),
        );
    }
    repo.write("tests/test_one.py", "def test_one():\n    assert True\n");

    // Cold scan without dep_graph_v3.json must NOT truncate at 64 files.
    let cold_mods = affected::collect_static_imported_modules(&repo.path);
    assert!(
        cold_mods.contains(&"ext_mod_074".to_string()),
        "cold collect_static_imported_modules must scan past 64 files"
    );

    // Populate dep_graph_v3.json and verify cached read also includes all 75 modules.
    let _ = affected::compute_affected_tests(&repo.path, &[]).unwrap();
    assert!(repo.path.join(".ryjin_cache/dep_graph_v3.json").is_file());
    let warm_mods = affected::collect_static_imported_modules(&repo.path);
    assert!(
        warm_mods.contains(&"ext_mod_074".to_string()),
        "warm collect_static_imported_modules must read dep_graph_v3.json"
    );
}

#[test]
fn aliased_barrel_dynamic_fixture_and_sticky_baseline_fail_closed() {
    // 1. Aliased barrel `from pkg.inner import foo as bar` routes to `foo_impl`, not `bar_impl`.
    let repo_b = TempRepo::new("aliased_barrel");
    repo_b.write("pkg/__init__.py", "from pkg.inner import foo as bar\n");
    repo_b.write(
        "pkg/inner/__init__.py",
        "from pkg.inner.foo_impl import foo\nfrom pkg.inner.bar_impl import bar\n",
    );
    repo_b.write("pkg/inner/foo_impl.py", "def foo():\n    return 1\n");
    repo_b.write("pkg/inner/bar_impl.py", "def bar():\n    return 2\n");
    repo_b.write(
        "tests/test_use_bar_alias.py",
        "from pkg import bar\n\ndef test_bar():\n    assert bar() == 1\n",
    );
    let _ = affected::compute_affected_tests(&repo_b.path, &[]).unwrap();
    repo_b.write("pkg/inner/foo_impl.py", "def foo():\n    return 99\n");
    let aff_foo =
        affected::compute_affected_tests(&repo_b.path, &[PathBuf::from("pkg/inner/foo_impl.py")])
            .unwrap();
    assert!(
        aff_foo
            .affected_test_files
            .contains(&"tests/test_use_bar_alias.py".to_string()),
        "aliased reexport must trace back to original symbol's defining module: {:?}",
        aff_foo.affected_test_files
    );

    // 2. Dynamic `@pytest.fixture(name=FIXTURE_NAME)` forces full subtree fallback.
    let repo_d = TempRepo::new("dyn_fixture_name");
    repo_d.write(
        "tests/conftest.py",
        "import pytest\nFIXTURE_NAME = 'rt_fx'\n@pytest.fixture(name=FIXTURE_NAME)\ndef _impl():\n    return 1\n",
    );
    repo_d.write(
        "tests/test_a.py",
        "def test_a(rt_fx):\n    assert rt_fx == 1\n",
    );
    repo_d.write("tests/test_b.py", "def test_b():\n    assert True\n");
    let _ = affected::compute_affected_tests(&repo_d.path, &[]).unwrap();
    repo_d.write(
        "tests/conftest.py",
        "import pytest\nFIXTURE_NAME = 'rt_fx'\n@pytest.fixture(name=FIXTURE_NAME)\ndef _impl():\n    return 2\n",
    );
    let aff_d =
        affected::compute_affected_tests(&repo_d.path, &[PathBuf::from("tests/conftest.py")])
            .unwrap();
    assert_eq!(
        aff_d.affected_test_files,
        vec!["tests/test_a.py".to_string(), "tests/test_b.py".to_string()]
    );

    // 3. Successive edits to two fixtures keep comparing against the original baseline.
    let repo_s = TempRepo::new("sticky_baseline");
    repo_s.write(
        "tests/conftest.py",
        "import pytest\n@pytest.fixture\ndef fx_a():\n    return 1\n@pytest.fixture\ndef fx_b():\n    return 2\n",
    );
    repo_s.write(
        "tests/test_a.py",
        "def test_a(fx_a):\n    assert fx_a == 1\n",
    );
    repo_s.write(
        "tests/test_b.py",
        "def test_b(fx_b):\n    assert fx_b == 2\n",
    );
    repo_s.write("tests/test_c.py", "def test_c():\n    assert True\n");
    let _ = affected::compute_affected_tests(&repo_s.path, &[]).unwrap();
    repo_s.write(
        "tests/conftest.py",
        "import pytest\n@pytest.fixture\ndef fx_a():\n    return 10\n@pytest.fixture\ndef fx_b():\n    return 2\n",
    );
    let aff_1 =
        affected::compute_affected_tests(&repo_s.path, &[PathBuf::from("tests/conftest.py")])
            .unwrap();
    assert_eq!(
        aff_1.affected_test_files,
        vec!["tests/test_a.py".to_string()]
    );
    repo_s.write(
        "tests/conftest.py",
        "import pytest\n@pytest.fixture\ndef fx_a():\n    return 10\n@pytest.fixture\ndef fx_b():\n    return 20\n",
    );
    let aff_2 =
        affected::compute_affected_tests(&repo_s.path, &[PathBuf::from("tests/conftest.py")])
            .unwrap();
    assert_eq!(
        aff_2.affected_test_files,
        vec!["tests/test_a.py".to_string(), "tests/test_b.py".to_string()]
    );

    // 4. Ancestor autouse fixture depending on a fixture overridden in child conftest
    //    invalidates the entire child subtree.
    let repo_anc = TempRepo::new("ancestor_autouse");
    repo_anc.write(
        "tests/conftest.py",
        "import pytest\n@pytest.fixture\ndef value():\n    return 1\n@pytest.fixture(autouse=True)\ndef enforce(value):\n    assert value > 0\n",
    );
    repo_anc.write(
        "tests/sub/conftest.py",
        "import pytest\n@pytest.fixture\ndef value():\n    return 2\n",
    );
    repo_anc.write(
        "tests/sub/test_plain.py",
        "def test_plain():\n    assert True\n",
    );
    let _ = affected::compute_affected_tests(&repo_anc.path, &[]).unwrap();
    repo_anc.write(
        "tests/sub/conftest.py",
        "import pytest\n@pytest.fixture\ndef value():\n    return 0\n",
    );
    let aff_anc =
        affected::compute_affected_tests(&repo_anc.path, &[PathBuf::from("tests/sub/conftest.py")])
            .unwrap();
    assert_eq!(
        aff_anc.affected_test_files,
        vec!["tests/sub/test_plain.py".to_string()]
    );
}
