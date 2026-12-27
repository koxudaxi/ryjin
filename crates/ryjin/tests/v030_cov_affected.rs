use rustc_hash::{FxHashMap, FxHashSet};
use ryjin::{
    affected, cache_dir, collector, cov_config, coverage, doctor, durations, init_cmd, lastfailed,
    prefetch, pure_opt, pytest_config, red_green,
};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("ryjin_v030_ca_{tag}_{}_{seq}", std::process::id()));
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

    fn git(&self, args: &[&str]) {
        let st = Command::new("git")
            .args(args)
            .current_dir(&self.path)
            .status()
            .expect("git must run");
        assert!(st.success(), "git {args:?} failed");
    }

    fn init_git(&self) {
        self.git(&["init", "-q"]);
        self.git(&["config", "user.email", "test@example.com"]);
        self.git(&["config", "user.name", "Test"]);
        self.git(&["add", "."]);
        self.git(&["commit", "-q", "-m", "init"]);
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[test]
fn cache_dir_creates_gitignore_and_cachedir_tag_across_cache_writers() {
    let dir = TempDir::new("cache_markers");
    let cache = cache_dir::ensure_ryjin_cache_dir(&dir.path);
    assert_eq!(
        std::fs::read_to_string(cache.join(".gitignore")).unwrap(),
        "*\n"
    );
    let tag = std::fs::read_to_string(cache.join("CACHEDIR.TAG")).unwrap();
    assert!(tag.starts_with("Signature: 8a477f597d28d172789f06886806bc55\n"));

    // Verify each cache writer populates markers on a clean root.
    for (tag_name, action) in [
        (
            "cov",
            Box::new(|root: &Path| {
                let mut m = FxHashMap::default();
                m.insert("pkg/a.py".to_string(), vec![1]);
                coverage::save_cov_cache(root, &m);
            }) as Box<dyn Fn(&Path)>,
        ),
        (
            "dyn_reach",
            Box::new(|root: &Path| {
                let mut m = FxHashMap::default();
                m.insert("pkg/a.py".to_string(), vec!["tests/test_a.py".to_string()]);
                coverage::merge_and_save_dyn_reach(root, &m);
            }),
        ),
        (
            "durations",
            Box::new(|root: &Path| {
                let mut d = BTreeMap::new();
                d.insert("tests/test_a.py".to_string(), 12.5);
                durations::save_unit_durations(root, &d);
            }),
        ),
        (
            "lastfailed",
            Box::new(|root: &Path| {
                let resp = json!({"failures": [{"node_id": "tests/test_a.py::test_x"}]});
                lastfailed::save_lastfailed_from_response_with_opts(
                    root,
                    ".pytest_cache",
                    &BTreeSet::new(),
                    &resp,
                    false,
                )
                .unwrap();
            }),
        ),
        (
            "pure_opt",
            Box::new(|root: &Path| {
                pure_opt::record_green_hashes_scoped(
                    root,
                    "scope1",
                    &[("pkg/a.py".to_string(), "deadbeef".to_string())],
                );
            }),
        ),
    ] {
        let sub = TempDir::new(tag_name);
        action(&sub.path);
        assert!(
            sub.path.join(".ryjin_cache/.gitignore").is_file(),
            "{tag_name} must create .ryjin_cache/.gitignore"
        );
        assert!(
            sub.path.join(".ryjin_cache/CACHEDIR.TAG").is_file(),
            "{tag_name} must create .ryjin_cache/CACHEDIR.TAG"
        );
    }
}

#[test]
fn coverage_multiline_headers_elif_and_except_lines_are_tracked_accurately() {
    let dir = TempDir::new("cov_headers");
    dir.write(
        "pkg/flow.py",
        "\
def check(
    a: int,
    b: int,
) -> str:
    if (
        a > 0
        and b > 0
    ):
        return 'both'
    elif (
        a < 0
    ):
        return 'neg'
    try:
        return str(a / b)
    except (
        ZeroDivisionError
    ):
        return 'zero'
",
    );
    // Simulate CPython reporting line hits on continuation condition lines (2, 7, 11, 17).
    let mut hits = FxHashMap::default();
    hits.insert("pkg/flow.py".to_string(), vec![2, 7, 9, 11, 14, 15, 17, 19]);
    let summary = coverage::build_coverage_summary(&dir.path, &hits, &["pkg".to_string()]);
    assert_eq!(summary.files.len(), 1);
    let fc = &summary.files[0];
    // Multi-line def (line 1), if (line 5), elif (line 10), and except (line 16) are all hit.
    for ln in [1u32, 5, 10, 14, 16] {
        assert!(
            fc.executable_lines.contains(&ln),
            "line {ln} must be executable: {:?}",
            fc.executable_lines
        );
        assert!(
            fc.hit_lines.contains(&ln),
            "line {ln} must be marked hit via header range: hit={:?}",
            fc.hit_lines
        );
    }
    // Line 13 (body of elif) was not executed so it remains missing.
    assert_eq!(fc.missing_lines, vec![13]);
}

#[test]
fn coverage_exclude_also_omit_and_overload_stubs_from_pyproject() {
    let dir = TempDir::new("cov_excludes");
    dir.write(
        "pyproject.toml",
        r#"
[tool.coverage.run]
source = ["pkg"]
omit = ["pkg/generated/*"]

[tool.coverage.report]
exclude_also = [
    "def __repr__",
    "if settings\\.DEBUG:",
    "raise NotImplementedError",
]
"#,
    );
    dir.write(
        "pkg/mod.py",
        r#"from typing import TYPE_CHECKING, overload

if TYPE_CHECKING:
    import nonexistent_type_only

@overload
def parse(x: int) -> int: ...

@overload
def parse(x: str) -> str:
    ...

def parse(x):
    if settings.DEBUG:
        return "debug"
    return x

class Item:
    def __repr__(self) -> str:
        return "Item()"

    def abstract_hook(self):
        raise NotImplementedError

if __name__ == "__main__":
    parse(1)
"#,
    );
    dir.write("pkg/generated/auto.py", "x = 1\ny = 2\n");

    let cfg = cov_config::resolve_cov_config(&dir.path, None, &[], None).unwrap();
    assert!(cfg.omit.iter().any(|o| o == "pkg/generated/*"));
    assert!(cfg.exclude_patterns.iter().any(|p| p == "def __repr__"));

    let mut hits = FxHashMap::default();
    // Execute import (1), def parse (13), return x (16), class Item (18), def abstract_hook (22).
    hits.insert("pkg/mod.py".to_string(), vec![1, 13, 16, 18, 22]);
    let rep = coverage::analyze_coverage_with_branches(
        &dir.path,
        &hits,
        &FxHashMap::default(),
        &cfg,
        &FxHashSet::default(),
    );
    assert_eq!(rep.summary.files.len(), 1);
    assert_eq!(rep.summary.files[0].rel_path, "pkg/mod.py");
    assert!(
        rep.summary.files[0].missing_lines.is_empty(),
        "excluded blocks (@overload, TYPE_CHECKING, __repr__, DEBUG, NotImplementedError, __main__) must not be missing: {:?}",
        rep.summary.files[0].missing_lines
    );
    assert!((rep.summary.percent - 100.0).abs() < 1e-6);
}

#[test]
fn native_branch_coverage_computes_arcs_and_renders_term_json_xml() {
    let dir = TempDir::new("cov_branches");
    dir.write(
        "pyproject.toml",
        "[tool.coverage.run]\nsource = [\"pkg\"]\nbranch = true\n",
    );
    dir.write(
        "pkg/calc.py",
        "\
def classify(x):
    if x > 0:
        return 'pos'
    elif x < 0:
        return 'neg'
    else:
        return 'zero'
",
    );
    let cfg = cov_config::resolve_cov_config(&dir.path, None, &[], None).unwrap();
    assert!(cfg.branch_enabled);

    let resp = json!({
        "branch_arcs": {
            "pkg/calc.py": [[2, 3], [2, 4], [4, 5]]
        }
    });
    let arcs = coverage::extract_branch_arcs_from_response(&resp);
    let mut hits = FxHashMap::default();
    hits.insert("pkg/calc.py".to_string(), vec![1, 2, 3, 4, 5]);

    let rep = coverage::analyze_coverage_with_branches(
        &dir.path,
        &hits,
        &arcs,
        &cfg,
        &FxHashSet::default(),
    );
    assert!(rep.branch_enabled);
    assert_eq!(rep.total_branches, 4);
    assert_eq!(rep.covered_branches, 3);
    let fb = &rep.file_branches["pkg/calc.py"];
    assert_eq!(fb.partial_branches, 1);
    assert_eq!(fb.missing_branches, vec![(4, 7)]);

    let term = coverage::render_term_report_with_branches(&rep, true);
    assert!(term.contains("Branch"));
    assert!(term.contains("BrPart"));
    assert!(term.contains("pkg/calc.py"));

    let json_str = coverage::render_json_report_with_branches(&rep).unwrap();
    let jv: serde_json::Value = serde_json::from_str(&json_str).unwrap();
    assert_eq!(jv["totals"]["num_branches"], 4);
    assert_eq!(jv["totals"]["covered_branches"], 3);
    assert_eq!(jv["totals"]["missing_branches"], 1);
    assert_eq!(jv["files"]["pkg/calc.py"]["summary"]["num_branches"], 4);

    let xml = coverage::render_cobertura_xml_with_branches(&rep);
    assert!(xml.contains("branch-rate=\"0.7500\""));
    assert!(xml.contains("branches-valid=\"4\""));
    assert!(xml.contains("branches-covered=\"3\""));
}

#[test]
fn affected_supports_python_files_testpaths_dyn_edges_non_py_lockfiles_and_tool_config() {
    let dir = TempDir::new("aff_unified");
    dir.write(
        "pyproject.toml",
        r#"
[tool.pytest.ini_options]
python_files = ["spec_*.py"]
testpaths = ["specs", "custom/smoke.py"]

[tool.ryjin.affected]
ignore = ["assets/ignored.txt"]
always_run_on = ["config/feature_flags.txt"]
"#,
    );
    dir.write("src/pkg/__init__.py", "VERSION = '1'\n");
    dir.write("src/pkg/core.py", "def value():\n    return 1\n");
    dir.write("src/pkg/templates/x.html", "<h1>hi</h1>\n");
    dir.write("src/orphan/__init__.py", "ORPHAN = True\n");
    dir.write("src/orphan/data.json", "{}\n");
    dir.write("resources/rules.json", "{\"a\": 1}\n");
    dir.write("uv.lock", "version = 1\n");
    dir.write("README.md", "# Docs\n");
    dir.write("docs/guide.md", "# Guide\n");
    dir.write(".github/workflows/ci.yml", "name: ci\n");
    dir.write("assets/ignored.txt", "noop\n");
    dir.write("config/feature_flags.txt", "flag=1\n");
    dir.write(
        "specs/spec_core.py",
        "from pkg.core import value\ndef test_val():\n    assert value() == 1\n",
    );
    dir.write("custom/smoke.py", "def test_smoke():\n    assert True\n");
    dir.write(
        "other/spec_outside.py",
        "def test_out():\n    assert True\n",
    );
    dir.init_git();

    // collector.rs honors python_files = spec_*.py and testpaths.
    let coll = collector::collect_suite(&dir.path, &[], None).unwrap();
    let coll_paths: Vec<&str> = coll.files.iter().map(|f| f.rel_path.as_str()).collect();
    assert!(coll_paths.contains(&"specs/spec_core.py"));
    assert!(coll_paths.contains(&"custom/smoke.py"));
    assert!(!coll_paths.contains(&"other/spec_outside.py"));

    // Dynamic reachability edge to explicitly configured testpaths file `custom/smoke.py` is retained,
    // while edge to `other/spec_outside.py` (outside testpaths) is dropped.
    let mut dyn_edges = FxHashMap::default();
    dyn_edges.insert(
        "src/pkg/core.py".to_string(),
        vec![
            "custom/smoke.py".to_string(),
            "other/spec_outside.py".to_string(),
        ],
    );
    coverage::merge_and_save_dyn_reach(&dir.path, &dyn_edges);

    let aff =
        affected::compute_affected_tests(&dir.path, &[PathBuf::from("src/pkg/core.py")]).unwrap();
    assert!(!aff.fallback_full_suite);
    assert_eq!(
        aff.affected_test_files,
        vec!["custom/smoke.py", "specs/spec_core.py"]
    );

    // Non-runtime docs/CI/configured ignore edits do NOT trigger tests.
    dir.write("README.md", "# Updated\n");
    dir.write("docs/guide.md", "# Updated\n");
    dir.write(".github/workflows/ci.yml", "name: ci2\n");
    dir.write("assets/ignored.txt", "changed\n");
    let gd_docs = affected::collect_git_affected_files_with_cfg(&dir.path, None, None);
    assert!(!gd_docs.force_full_suite);
    assert!(gd_docs.changed_files.is_empty());

    // Package-internal template edit maps to src/pkg/__init__.py (covered by specs/spec_core.py).
    dir.write("src/pkg/templates/x.html", "<h1>updated</h1>\n");
    let gd_tpl = affected::collect_git_affected_files_with_cfg(&dir.path, None, None);
    assert!(
        gd_tpl
            .changed_files
            .contains(&PathBuf::from("src/pkg/__init__.py")),
        "expected enclosing package __init__.py: {:?}",
        gd_tpl.changed_files
    );
    assert!(!gd_tpl.force_full_suite);

    // Unreferenced package resource falls back to full suite.
    dir.write("src/orphan/data.json", "{\"v\": 2}\n");
    let gd_orphan = affected::collect_git_affected_files_with_cfg(&dir.path, None, None);
    assert!(gd_orphan.force_full_suite);
    assert!(
        gd_orphan
            .changed_files
            .contains(&PathBuf::from("src/orphan/__init__.py"))
    );

    // Repo-level resources/rules.json, uv.lock, and [tool.ryjin.affected] always_run_on force full suite.
    for path in [
        "resources/rules.json",
        "uv.lock",
        "config/feature_flags.txt",
    ] {
        assert!(
            affected::requires_full_suite_fallback_with_cfg(
                &dir.path,
                &[PathBuf::from(path)],
                None
            ),
            "{path} must require full suite fallback"
        );
    }
    assert!(!affected::requires_full_suite_fallback_with_cfg(
        &dir.path,
        &[PathBuf::from("README.md")],
        None
    ));
}

#[test]
fn autoload_pytest11_pruning_guard_and_pytest_config_helpers() {
    let dir = TempDir::new("autoload_guard");
    #[cfg(windows)]
    let (py, sp) = (
        dir.path.join(".venv/Scripts/python.exe"),
        dir.path.join(".venv/Lib/site-packages"),
    );
    #[cfg(not(windows))]
    let (py, sp) = (
        dir.path.join(".venv/bin/python"),
        dir.path.join(".venv/lib/python3.13/site-packages"),
    );
    std::fs::create_dir_all(py.parent().unwrap()).unwrap();
    std::fs::write(&py, "").unwrap();
    std::fs::create_dir_all(&sp).unwrap();

    // Only neutral + denylisted plugins -> static pruning remains safe (false).
    let neutral_ep = sp.join("anyio-4.0.dist-info/entry_points.txt");
    std::fs::create_dir_all(neutral_ep.parent().unwrap()).unwrap();
    std::fs::write(&neutral_ep, "[pytest11]\nanyio = anyio.pytest_plugin\n").unwrap();
    let cov_ep = sp.join("pytest_cov-5.0.dist-info/entry_points.txt");
    std::fs::create_dir_all(cov_ep.parent().unwrap()).unwrap();
    std::fs::write(&cov_ep, "[pytest11]\npytest_cov = pytest_cov.plugin\n").unwrap();
    assert!(!prefetch::has_collection_altering_autoload_plugins(
        &dir.path,
        Some(&py),
        &BTreeSet::new()
    ));

    // Unknown third-party [pytest11] plugin -> disables static pruning (true), unless disabled via -p no:...
    let custom_ep = sp.join("custom_collector-1.0.dist-info/entry_points.txt");
    std::fs::create_dir_all(custom_ep.parent().unwrap()).unwrap();
    std::fs::write(
        &custom_ep,
        "[pytest11]\ncustom_collector = custom_collector.plugin\n",
    )
    .unwrap();
    assert!(prefetch::has_collection_altering_autoload_plugins(
        &dir.path,
        Some(&py),
        &BTreeSet::new()
    ));
    assert!(!prefetch::has_collection_altering_autoload_plugins(
        &dir.path,
        Some(&py),
        &BTreeSet::from(["custom_collector".to_string()])
    ));

    // POSIX shlex splitting preserves escaped spaces and quotes.
    assert_eq!(
        pytest_config::split_shlex_words(r"-k my\ test --ignore='dir with spaces' -m 'not slow'"),
        vec![
            "-k",
            "my test",
            "--ignore=dir with spaces",
            "-m",
            "not slow"
        ]
    );

    // Lexical `..` normalization on expanded testpaths.
    dir.write("tests/test_ok.py", "def test_ok():\n    assert True\n");
    dir.write("sub/keep.txt", "");
    dir.write("pytest.ini", "[pytest]\ntestpaths = sub/../tests\n");
    let settings = pytest_config::resolve_active_settings(
        &dir.path,
        None,
        &[],
        Some(&py),
        &["--disable-plugin-autoload".to_string()],
    );
    assert_eq!(settings.testpaths, Some(vec!["tests".to_string()]));
    assert!(!settings.has_active_external_plugins);

    // pure_opt preserves hazard/feature flags when conftest_alters_collection retains files.
    let po_dir = TempDir::new("pure_opt_conftest");
    po_dir.write(
        "conftest.py",
        "def pytest_collection_modifyitems(items):\n    pass\n",
    );
    po_dir.write(
        "test_env.py",
        "import os\nimport anyio\ndef test_other():\n    os.environ['X'] = '1'\n    assert True\n",
    );
    let audit = pure_opt::audit_and_prune_test_files(&po_dir.path, &[], Some("nonexistent"), None);
    assert_eq!(audit.surviving_test_files, vec!["test_env.py"]);
    assert!(audit.requires_process_isolation);
    assert!(audit.has_async_tests);
}

#[test]
fn red_green_allows_first_party_missing_symbol_and_rejects_broken_tests() {
    // First-party ImportError (explicit flag or hit_project_code + "cannot import name") -> valid_red.
    let imp_flag = json!({
        "node_id": "tests/test_feat.py",
        "stage": "collect",
        "exc_type": "ImportError",
        "hit_project_code": false,
        "first_party_missing_symbol": true,
        "longrepr": "ImportError: cannot import name 'new_fn' from 'pkg.core'",
    });
    let out1 = red_green::evaluate_red_status(0, 1, &[imp_flag], false, 0);
    assert_eq!(out1.status, "valid_red");
    assert_eq!(out1.exit_code, 0);

    let imp_hit = json!({
        "node_id": "tests/test_feat.py::test_new",
        "stage": "call",
        "exc_type": "ImportError",
        "hit_project_code": true,
        "longrepr": "cannot import name 'new_fn' from 'pkg.core'",
    });
    let out2 = red_green::evaluate_red_status(0, 1, &[imp_hit], false, 0);
    assert_eq!(out2.status, "valid_red");
    assert_eq!(out2.exit_code, 0);

    // First-party AttributeError -> valid_red.
    let attr_missing = json!({
        "node_id": "tests/test_feat.py::test_attr",
        "stage": "call",
        "exc_type": "AttributeError",
        "hit_project_code": true,
        "longrepr": "module 'pkg.core' has no attribute 'new_fn'",
    });
    let out3 = red_green::evaluate_red_status(0, 1, &[attr_missing], false, 0);
    assert_eq!(out3.status, "valid_red");
    assert_eq!(out3.exit_code, 0);

    // SyntaxError, IndentationError, TabError, ModuleNotFoundError, FixtureLookupError remain bad_red.
    for exc in [
        "SyntaxError",
        "IndentationError",
        "TabError",
        "ModuleNotFoundError",
        "FixtureLookupError",
    ] {
        let bad = json!({
            "node_id": "tests/test_bad.py",
            "stage": "call",
            "exc_type": exc,
            "hit_project_code": true,
            "longrepr": "broken test",
        });
        let out = red_green::evaluate_red_status(0, 1, &[bad], false, 0);
        assert_eq!(out.status, "bad_red", "{exc} must be bad_red");
        assert_eq!(out.exit_code, 1);
    }
}

#[test]
fn doctor_compat_and_init_cmd_work_end_to_end() {
    let dir = TempDir::new("doctor_init");
    dir.write(
        "pyproject.toml",
        r#"
[project.entry-points.pytest11]
pytest_cov = "pytest_cov.plugin"
django = "pytest_django.plugin"
my_helper = "my_helper.plugin"

[tool.pytest.ini_options]
addopts = "-q"

[tool.coverage.run]
source = ["pkg"]
branch = true
"#,
    );
    dir.write("pkg/app.py", "import numpy\nx = 1\n");

    let rep = doctor::run_doctor_compat(&dir.path, None).unwrap();
    let json_val = serde_json::to_value(&rep).unwrap();
    let plugins = json_val["plugins"].as_array().unwrap();
    let find_status = |name: &str| {
        plugins
            .iter()
            .find(|p| p["name"] == name)
            .and_then(|p| p["status"].as_str())
            .map(str::to_string)
    };
    assert_eq!(
        find_status("pytest_cov").as_deref(),
        Some("native_replaced")
    );
    assert_eq!(find_status("django").as_deref(), Some("tier_b_isolated"));
    assert_eq!(find_status("my_helper").as_deref(), Some("loaded"));
    assert!(
        rep.single_phase_c_extensions.is_empty(),
        "bare import without a confirmed single-phase binary must not be flagged: {:?}",
        rep.single_phase_c_extensions
    );
    assert_eq!(rep.active_addopts, vec!["-q"]);
    assert!(rep.coverage_config.branch_enabled);
    assert_eq!(rep.recommended_backend, "fork");

    // Verify init_cmd generates AGENTS.md + .claude/skills/ryjin/SKILL.md idempotently.
    let first = init_cmd::run_init(&dir.path, true, true, false).unwrap();
    assert_eq!(first.len(), 2);
    let agents_1 = std::fs::read_to_string(dir.path.join("AGENTS.md")).unwrap();
    assert!(agents_1.contains("--llm --locals"));
    assert!(agents_1.contains("--expect-red"));
    assert!(agents_1.contains("--affected"));
    assert!(agents_1.contains("--probe"));

    let _ = init_cmd::run_init(&dir.path, true, true, true).unwrap();
    let agents_2 = std::fs::read_to_string(dir.path.join("AGENTS.md")).unwrap();
    assert_eq!(agents_1, agents_2);
    assert!(dir.path.join(".claude/skills/ryjin/SKILL.md").is_file());
}
