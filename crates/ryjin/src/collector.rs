//! Two-tier static Rust AST test & fixture collector built on `heki_ast` (`ruff_python_parser`).
//!
//! Tier 1 (`StaticExact`): Collects test functions, test classes, fixtures, and literal
//! `@pytest.mark.parametrize` Cartesian expansions in parallel with zero Python imports.
//! Tier 2 (`DynamicLazy`): Flags files/tests using `pytest_generate_tests` or non-literal
//! `parametrize` expressions so only those files trigger lazy worker collection.

use anyhow::Result;
use globset::{Glob, GlobSet, GlobSetBuilder};
use heki_ast::raw_ast::{Decorator, Expr, Stmt, StmtClassDef, StmtFunctionDef};
use heki_ast::{LineIndex, Ranged, parse_module, read_source};
use ignore::WalkBuilder;
use rayon::prelude::*;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CollectionTier {
    StaticExact,
    DynamicLazy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IsolationTier {
    /// No global/process-state mutation fixtures or calls detected; safe for 3.14t/3.15t threads or warm reuse.
    ThreadSafe,
    /// Uses `monkeypatch`, `mocker`, `capsys`/`capfd`, `os.environ`, `sys.*`, or global state; isolate via CoW fork.
    ForkIsolated,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiscoveredTest {
    pub node_id: String,
    pub line: u32,
    pub static_cases: usize,
    pub tier: CollectionTier,
    pub isolation: IsolationTier,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiscoveredFixture {
    pub name: String,
    pub scope: String,
    pub autouse: bool,
    pub line: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct FileCollection {
    pub rel_path: String,
    pub is_conftest: bool,
    pub file_tier: CollectionTier,
    pub file_isolation: IsolationTier,
    pub tests: Vec<DiscoveredTest>,
    pub fixtures: Vec<DiscoveredFixture>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CollectionSummary {
    pub elapsed_ms: f64,
    pub test_files: usize,
    pub conftest_files: usize,
    pub static_files: usize,
    pub dynamic_files: usize,
    pub thread_safe_files: usize,
    pub fork_isolated_files: usize,
    pub test_definitions: usize,
    pub expanded_static_cases: usize,
    pub fixtures_discovered: usize,
    pub files: Vec<FileCollection>,
}

const STATEFUL_FIXTURES: &[&str] = &[
    "monkeypatch",
    "mocker",
    "module_mocker",
    "class_mocker",
    "session_mocker",
    "capsys",
    "capsysbinary",
    "capfd",
    "capfdbinary",
    "caplog",
];

/// Build a `GlobSet` from resolved `norecursedirs` patterns plus always-skipped VCS/venv dirs.
pub fn build_norecursedirs_globset(patterns: &[String]) -> GlobSet {
    let mut builder = GlobSetBuilder::new();
    for default_pat in &[
        ".git",
        ".venv",
        "__pycache__",
        ".ryjin_cache",
        ".pytest_cache",
    ] {
        if let Ok(g) = Glob::new(default_pat) {
            builder.add(g);
        }
    }
    for item in patterns {
        if let Ok(g) = Glob::new(item) {
            builder.add(g);
        }
        let trimmed = item.trim_end_matches("/*");
        if trimmed != item
            && let Ok(g) = Glob::new(trimmed)
        {
            builder.add(g);
        }
    }
    builder.build().unwrap_or_default()
}

/// Read `norecursedirs` from `pyproject.toml` (`[tool.pytest]` or `[tool.pytest.ini_options]`).
pub fn read_norecursedirs(root: &Path) -> GlobSet {
    let mut patterns: Vec<String> = [
        ".git",
        ".hg",
        ".svn",
        ".tox",
        ".nox",
        ".venv",
        "venv",
        ".hypothesis",
        "__pycache__",
        "build",
        "dist",
        "*.egg-info",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    if let Ok(text) = std::fs::read_to_string(root.join("pyproject.toml"))
        && let Ok(table) = toml::from_str::<toml::Table>(&text)
        && let Some(pytest_tbl) = table
            .get("tool")
            .and_then(|t| t.get("pytest"))
            .and_then(|p| p.as_table())
    {
        let norec = pytest_tbl
            .get("norecursedirs")
            .or_else(|| {
                pytest_tbl
                    .get("ini_options")
                    .and_then(|io| io.get("norecursedirs"))
            })
            .and_then(|v| v.as_array());
        if let Some(arr) = norec {
            patterns.extend(arr.iter().filter_map(|x| x.as_str().map(str::to_string)));
        }
    }
    build_norecursedirs_globset(&patterns)
}

pub fn discover_candidate_files(root: &Path, targets: &[PathBuf]) -> Vec<PathBuf> {
    let settings =
        crate::pytest_config::resolve_active_settings_with_env(root, None, &[], None, true, &[]);
    discover_candidate_files_with_config(
        root,
        targets,
        Some(&settings.python_files),
        settings.testpaths.as_deref(),
    )
}

pub fn discover_candidate_files_with_config(
    root: &Path,
    targets: &[PathBuf],
    python_files: Option<&[String]>,
    testpaths: Option<&[String]>,
) -> Vec<PathBuf> {
    let norecurse = read_norecursedirs(root);
    let py_pats: Vec<String> = match python_files {
        Some(pats) if !pats.is_empty() => pats.to_vec(),
        _ => crate::lastfailed::read_active_python_files(root)
            .unwrap_or_else(|| vec!["test_*.py".into(), "*_test.py".into()]),
    };
    let search_roots: Vec<PathBuf> = if targets.is_empty() {
        if let Some(tps) = testpaths.filter(|v| !v.is_empty()) {
            tps.iter()
                .map(|tp| {
                    let p = Path::new(tp);
                    if p.is_absolute() {
                        p.to_path_buf()
                    } else {
                        root.join(p)
                    }
                })
                .collect()
        } else {
            vec![root.to_path_buf()]
        }
    } else {
        targets
            .iter()
            .map(|t| {
                if t.is_absolute() {
                    t.clone()
                } else {
                    root.join(t)
                }
            })
            .collect()
    };

    let mut out = Vec::new();
    for sroot in search_roots {
        if sroot.is_file() {
            out.push(sroot);
            continue;
        }
        let root_clone = root.to_path_buf();
        let norec_clone = norecurse.clone();
        let walker = WalkBuilder::new(&sroot)
            .hidden(false)
            .git_ignore(true)
            .filter_entry(move |entry| {
                if entry.depth() == 0 {
                    return true;
                }
                let path = entry.path();
                let rel = path.strip_prefix(&root_clone).unwrap_or(path);
                let rel_str = rel.to_string_lossy().replace('\\', "/");
                let name = entry.file_name().to_string_lossy();
                if entry.file_type().is_some_and(|ft| ft.is_dir())
                    && (matches!(
                        name.as_ref(),
                        "env" | "node_modules" | "target" | "site" | "docs"
                    ) || (name == "data"
                        && (rel_str == "tests/data" || rel_str.starts_with("tests/data/"))))
                {
                    return false;
                }
                if norec_clone.is_match(name.as_ref()) || norec_clone.is_match(&rel_str) {
                    return false;
                }
                true
            })
            .build();

        let heki_test_files = {
            let mut s = heki_env::pytest_settings::resolve_pytest_settings(root, None);
            let tp_override = if targets.is_empty() {
                testpaths.unwrap_or(&[]).join(" ")
            } else {
                String::new()
            };
            let ov = vec![
                format!("python_files={}", py_pats.join(" ")),
                format!("testpaths={tp_override}"),
            ];
            if let Ok(next) = s.clone().with_overrides(&ov) {
                s = next;
            }
            heki_env::pytest_settings::TestFiles::of(&s)
        };
        for entry in walker.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let rel_posix = path
                .strip_prefix(root)
                .unwrap_or(path)
                .to_string_lossy()
                .replace('\\', "/");
            if let Some(name) = path.file_name().and_then(|n| n.to_str())
                && (name == "conftest.py"
                    || crate::affected::is_explicit_testpath_file(&rel_posix, testpaths)
                    || heki_test_files.contains(&rel_posix))
            {
                out.push(path.to_path_buf());
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

pub fn collect_suite(
    root: &Path,
    targets: &[PathBuf],
    keyword: Option<&str>,
) -> Result<CollectionSummary> {
    let settings =
        crate::pytest_config::resolve_active_settings_with_env(root, None, &[], None, true, &[]);
    collect_suite_with_config(
        root,
        targets,
        keyword,
        Some(&settings.python_files),
        settings.testpaths.as_deref(),
    )
}

pub fn collect_suite_with_config(
    root: &Path,
    targets: &[PathBuf],
    keyword: Option<&str>,
    python_files: Option<&[String]>,
    testpaths: Option<&[String]>,
) -> Result<CollectionSummary> {
    let t0 = Instant::now();
    let files = discover_candidate_files_with_config(root, targets, python_files, testpaths);

    let mut parsed_files: Vec<FileCollection> = files
        .par_iter()
        .filter_map(|path| analyze_test_file(root, path, keyword).ok())
        .filter(|fc| fc.is_conftest || !fc.tests.is_empty() || keyword.is_none())
        .collect();

    parsed_files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));

    let mut test_files = 0usize;
    let mut conftest_files = 0usize;
    let mut static_files = 0usize;
    let mut dynamic_files = 0usize;
    let mut thread_safe_files = 0usize;
    let mut fork_isolated_files = 0usize;
    let mut test_definitions = 0usize;
    let mut expanded_static_cases = 0usize;
    let mut fixtures_discovered = 0usize;

    for fc in &parsed_files {
        fixtures_discovered += fc.fixtures.len();
        if fc.is_conftest {
            conftest_files += 1;
        } else {
            test_files += 1;
            match fc.file_tier {
                CollectionTier::StaticExact => static_files += 1,
                CollectionTier::DynamicLazy => dynamic_files += 1,
            }
            match fc.file_isolation {
                IsolationTier::ThreadSafe => thread_safe_files += 1,
                IsolationTier::ForkIsolated => fork_isolated_files += 1,
            }
            test_definitions += fc.tests.len();
            expanded_static_cases += fc.tests.iter().map(|t| t.static_cases).sum::<usize>();
        }
    }

    Ok(CollectionSummary {
        elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
        test_files,
        conftest_files,
        static_files,
        dynamic_files,
        thread_safe_files,
        fork_isolated_files,
        test_definitions,
        expanded_static_cases,
        fixtures_discovered,
        files: parsed_files,
    })
}

fn analyze_test_file(root: &Path, path: &Path, keyword: Option<&str>) -> Result<FileCollection> {
    let source = read_source(path)?;
    let line_idx = LineIndex::from_source(&source);
    let rel_path = path
        .strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/");
    let is_conftest = path.file_name().and_then(|n| n.to_str()) == Some("conftest.py");

    let parsed = match parse_module(&source) {
        Ok(m) => m,
        Err(_) => {
            return Ok(FileCollection {
                rel_path,
                is_conftest,
                file_tier: CollectionTier::DynamicLazy,
                file_isolation: IsolationTier::ForkIsolated,
                tests: Vec::new(),
                fixtures: Vec::new(),
            });
        }
    };

    let mut tests = Vec::new();
    let mut fixtures = Vec::new();
    let mut has_dynamic_hook = false;

    // Lightweight source-level check for global state mutation indicators (mirrors heki MUT/EFF premise scan)
    let mut file_mutates_globals = source.contains("os.environ")
        || source.contains("monkeypatch")
        || source.contains("sys.modules")
        || source.contains("time_machine");

    for stmt in parsed.suite() {
        match stmt {
            Stmt::FunctionDef(f) => {
                let fname = f.name.as_str();
                if fname == "pytest_generate_tests" || fname == "pytest_collection_modifyitems" {
                    has_dynamic_hook = true;
                }
                if let Some(fix) = extract_fixture(f, &line_idx) {
                    if fix.autouse && STATEFUL_FIXTURES.contains(&fix.name.as_str()) {
                        file_mutates_globals = true;
                    }
                    fixtures.push(fix);
                } else if !is_conftest && fname.starts_with("test_") {
                    let node_id = format!("{rel_path}::{fname}");
                    if keyword.is_none_or(|kw| node_id.contains(kw)) {
                        let t =
                            build_discovered_test(node_id, f, &line_idx, file_mutates_globals, &[]);
                        tests.push(t);
                    }
                }
            }
            Stmt::ClassDef(cls) if !is_conftest && cls.name.as_str().starts_with("Test") => {
                if !class_has_init(cls) {
                    collect_class_tests(
                        &rel_path,
                        cls.name.as_str(),
                        cls,
                        &cls.decorator_list,
                        &line_idx,
                        file_mutates_globals,
                        keyword,
                        &mut tests,
                    );
                }
            }
            Stmt::For(_) | Stmt::While(_) if !is_conftest => {
                has_dynamic_hook = true;
            }
            _ => {}
        }
    }

    let file_tier =
        if has_dynamic_hook || tests.iter().any(|t| t.tier == CollectionTier::DynamicLazy) {
            CollectionTier::DynamicLazy
        } else {
            CollectionTier::StaticExact
        };

    let file_isolation = if file_mutates_globals
        || tests
            .iter()
            .any(|t| t.isolation == IsolationTier::ForkIsolated)
    {
        IsolationTier::ForkIsolated
    } else {
        IsolationTier::ThreadSafe
    };

    Ok(FileCollection {
        rel_path,
        is_conftest,
        file_tier,
        file_isolation,
        tests,
        fixtures,
    })
}

fn class_has_init(cls: &StmtClassDef) -> bool {
    cls.body.iter().any(|stmt| {
        matches!(stmt, Stmt::FunctionDef(f) if f.name.as_str() == "__init__" || f.name.as_str() == "__new__")
    })
}

#[allow(clippy::too_many_arguments)]
fn collect_class_tests(
    rel_path: &str,
    qual_class: &str,
    cls: &StmtClassDef,
    inherited_decorators: &[Decorator],
    line_idx: &LineIndex,
    file_mutates_globals: bool,
    keyword: Option<&str>,
    out: &mut Vec<DiscoveredTest>,
) {
    for stmt in &cls.body {
        match stmt {
            Stmt::FunctionDef(f) if f.name.as_str().starts_with("test_") => {
                let node_id = format!("{rel_path}::{qual_class}::{}", f.name.as_str());
                if keyword.is_none_or(|kw| node_id.contains(kw)) {
                    let t = build_discovered_test(
                        node_id,
                        f,
                        line_idx,
                        file_mutates_globals,
                        inherited_decorators,
                    );
                    out.push(t);
                }
            }
            Stmt::ClassDef(nested)
                if nested.name.as_str().starts_with("Test") && !class_has_init(nested) =>
            {
                let mut combined = inherited_decorators.to_vec();
                combined.extend(nested.decorator_list.iter().cloned());
                let nested_qual = format!("{qual_class}::{}", nested.name.as_str());
                collect_class_tests(
                    rel_path,
                    &nested_qual,
                    nested,
                    &combined,
                    line_idx,
                    file_mutates_globals,
                    keyword,
                    out,
                );
            }
            _ => {}
        }
    }
}

fn build_discovered_test(
    node_id: String,
    f: &StmtFunctionDef,
    line_idx: &LineIndex,
    file_mutates_globals: bool,
    class_decorators: &[Decorator],
) -> DiscoveredTest {
    let line = line_idx.line(f.range().start().to_u32());
    let mut total_cases = 1usize;
    let mut tier = CollectionTier::StaticExact;

    for dec in class_decorators.iter().chain(f.decorator_list.iter()) {
        if let Some((count_opt, is_dyn)) = inspect_parametrize(&dec.expression) {
            if is_dyn {
                tier = CollectionTier::DynamicLazy;
            }
            if let Some(c) = count_opt {
                total_cases = total_cases.saturating_mul(c.max(1));
            }
        }
    }

    let uses_stateful_fixture = f.parameters.args.iter().any(|arg| {
        let pname = arg.parameter.name.as_str();
        STATEFUL_FIXTURES.contains(&pname)
    }) || f.parameters.kwonlyargs.iter().any(|arg| {
        let pname = arg.parameter.name.as_str();
        STATEFUL_FIXTURES.contains(&pname)
    });

    let body_has_global = f.body.iter().any(|s| matches!(s, Stmt::Global(_)));

    let isolation = if file_mutates_globals || uses_stateful_fixture || body_has_global {
        IsolationTier::ForkIsolated
    } else {
        IsolationTier::ThreadSafe
    };

    DiscoveredTest {
        node_id,
        line,
        static_cases: total_cases,
        tier,
        isolation,
    }
}

/// Inspect a decorator expression to see if it is `@pytest.mark.parametrize(argnames, argvalues, ...)`.
fn inspect_parametrize(expr: &Expr) -> Option<(Option<usize>, bool)> {
    let Expr::Call(call) = expr else {
        return None;
    };
    if !callee_ends_with(&call.func, "parametrize") {
        return None;
    }
    let argvalues = call.arguments.args.get(1).or_else(|| {
        call.arguments
            .keywords
            .iter()
            .find(|kw| kw.arg.as_ref().map(|i| i.as_str()) == Some("argvalues"))
            .map(|kw| &kw.value)
    })?;

    match argvalues {
        Expr::List(l) => {
            let has_star = l.elts.iter().any(|e| matches!(e, Expr::Starred(_)));
            Some((Some(l.elts.len()), has_star))
        }
        Expr::Tuple(t) => {
            let has_star = t.elts.iter().any(|e| matches!(e, Expr::Starred(_)));
            Some((Some(t.elts.len()), has_star))
        }
        Expr::Set(s) => Some((Some(s.elts.len()), false)),
        _ => Some((None, true)),
    }
}

fn extract_fixture(f: &StmtFunctionDef, line_idx: &LineIndex) -> Option<DiscoveredFixture> {
    for dec in &f.decorator_list {
        match &dec.expression {
            Expr::Name(n) if n.id.as_str() == "fixture" => {
                return Some(DiscoveredFixture {
                    name: f.name.to_string(),
                    scope: "function".to_string(),
                    autouse: false,
                    line: line_idx.line(f.range().start().to_u32()),
                });
            }
            Expr::Attribute(attr) if attr.attr.as_str() == "fixture" => {
                return Some(DiscoveredFixture {
                    name: f.name.to_string(),
                    scope: "function".to_string(),
                    autouse: false,
                    line: line_idx.line(f.range().start().to_u32()),
                });
            }
            Expr::Call(call) if callee_ends_with(&call.func, "fixture") => {
                let mut scope = "function".to_string();
                let mut autouse = false;
                for kw in &call.arguments.keywords {
                    match kw.arg.as_ref().map(|a| a.as_str()) {
                        Some("scope") => {
                            if let Expr::StringLiteral(s) = &kw.value {
                                scope = s.value.to_str().to_string();
                            }
                        }
                        Some("autouse") => {
                            if let Expr::BooleanLiteral(b) = &kw.value {
                                autouse = b.value;
                            }
                        }
                        _ => {}
                    }
                }
                return Some(DiscoveredFixture {
                    name: f.name.to_string(),
                    scope,
                    autouse,
                    line: line_idx.line(f.range().start().to_u32()),
                });
            }
            _ => {}
        }
    }
    None
}

fn callee_ends_with(func: &Expr, target: &str) -> bool {
    match func {
        Expr::Name(n) => n.id.as_str() == target,
        Expr::Attribute(attr) => attr.attr.as_str() == target,
        _ => false,
    }
}
