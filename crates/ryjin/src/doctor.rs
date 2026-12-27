//! Static repository audit (`ryjin doctor`) and zero-execution scheduler visualizer (`ryjin plan`).

use crate::affected::discover_all_project_python_files;
use crate::cli::RunConfig;
use crate::collector::collect_suite;
use crate::pure_opt::audit_and_prune_test_files_with_ignores;
use anyhow::Result;
use heki_ast::raw_ast::{Expr, Stmt};
use heki_ast::{parse_module, read_source};
use rayon::prelude::*;
use serde::Serialize;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};
use std::path::Path;

#[derive(Debug, Clone, Serialize)]
pub struct DoctorReport {
    pub indexed_python_files: usize,
    pub total_test_files: usize,
    pub zero_assert_test_files: usize,
    pub zero_assert_ratio: f64,
    pub module_global_mutations: Vec<String>,
    pub os_process_mutations: Vec<String>,
    pub single_phase_c_extensions: Vec<String>,
    pub fixed_port_session_fixtures: Vec<String>,
    pub recommended_backend: String,
}

fn extract_imports(stmts: &[Stmt], out: &mut Vec<String>) {
    for s in stmts {
        match s {
            Stmt::Import(im) => {
                for a in &im.names {
                    out.push(a.name.to_string());
                    if let Some(top) = a.name.split('.').next() {
                        out.push(top.to_string());
                    }
                }
            }
            Stmt::ImportFrom(im) => {
                if im.level == 0
                    && let Some(m) = &im.module
                {
                    out.push(m.to_string());
                    if let Some(top) = m.split('.').next() {
                        out.push(top.to_string());
                    }
                }
            }
            Stmt::FunctionDef(f) => extract_imports(&f.body, out),
            Stmt::ClassDef(c) => extract_imports(&c.body, out),
            Stmt::If(i) => {
                extract_imports(&i.body, out);
                for cl in &i.elif_else_clauses {
                    extract_imports(&cl.body, out);
                }
            }
            Stmt::Try(t) => {
                extract_imports(&t.body, out);
                extract_imports(&t.orelse, out);
                extract_imports(&t.finalbody, out);
            }
            Stmt::With(w) => extract_imports(&w.body, out),
            _ => {}
        }
    }
}

fn has_global_mutation(stmts: &[Stmt]) -> bool {
    for s in stmts {
        match s {
            Stmt::Global(_) => return true,
            Stmt::FunctionDef(f) if has_global_mutation(&f.body) => return true,
            Stmt::ClassDef(c) if has_global_mutation(&c.body) => return true,
            Stmt::If(i) => {
                if has_global_mutation(&i.body)
                    || i.elif_else_clauses
                        .iter()
                        .any(|cl| has_global_mutation(&cl.body))
                {
                    return true;
                }
            }
            Stmt::For(f) if has_global_mutation(&f.body) || has_global_mutation(&f.orelse) => {
                return true;
            }
            Stmt::While(w) if has_global_mutation(&w.body) || has_global_mutation(&w.orelse) => {
                return true;
            }
            Stmt::With(w) if has_global_mutation(&w.body) => return true,
            Stmt::Try(t)
                if has_global_mutation(&t.body)
                    || has_global_mutation(&t.orelse)
                    || has_global_mutation(&t.finalbody) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

fn has_fixed_port_session_fixture(stmts: &[Stmt], src: &str) -> bool {
    for s in stmts {
        if let Stmt::FunctionDef(f) = s {
            let is_session_fixture = f.decorator_list.iter().any(|dec| {
                if let Expr::Call(call) = &dec.expression {
                    let is_fix = matches!(&*call.func, Expr::Name(n) if n.id.as_str() == "fixture")
                        || matches!(&*call.func, Expr::Attribute(a) if a.attr.as_str() == "fixture");
                    if !is_fix {
                        return false;
                    }
                    call.arguments.keywords.iter().any(|kw| {
                        kw.arg.as_ref().map(|a| a.as_str()) == Some("scope")
                            && matches!(&kw.value, Expr::StringLiteral(sl) if sl.value.to_str() == "session")
                    })
                } else {
                    false
                }
            });
            if is_session_fixture && stmt_slice_has_fixed_port(src, f) {
                return true;
            }
        }
    }
    false
}

fn stmt_slice_has_fixed_port(src: &str, f: &heki_ast::raw_ast::StmtFunctionDef) -> bool {
    use heki_ast::Ranged;
    let start = f.range().start().to_usize().min(src.len());
    let end = f.range().end().to_usize().min(src.len());
    let body = &src[start..end];
    if !(body.contains(".bind(")
        || body.contains("HTTPServer")
        || body.contains("TCPServer")
        || body.contains("port=")
        || body.contains("uvicorn"))
    {
        return false;
    }
    let bytes = body.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let j = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if let Ok(num) = body[j..i].parse::<u32>()
                && (1024..=65535).contains(&num)
            {
                return true;
            }
        } else {
            i += 1;
        }
    }
    false
}

pub fn run_doctor(root: &Path) -> Result<DoctorReport> {
    run_doctor_with_python(root, None)
}

pub fn run_doctor_with_python(root: &Path, python: Option<&Path>) -> Result<DoctorReport> {
    let files = discover_all_project_python_files(root);
    let single_phase_exts = crate::prefetch::find_single_phase_extensions(root, python);
    struct FileFinding {
        rel: String,
        is_test: bool,
        zero_assert: bool,
        mod_global: bool,
        os_global: bool,
        cext_mods: Vec<String>,
        fixed_port: bool,
    }

    let findings: Vec<FileFinding> = files
        .par_iter()
        .filter_map(|path| {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(path)
                .to_string_lossy()
                .replace('\\', "/");
            let fname = path.file_name()?.to_str()?;
            let is_test = (fname.starts_with("test_") && fname.ends_with(".py"))
                || fname.ends_with("_test.py");
            let src = read_source(path).ok()?;
            let parsed = parse_module(&src).ok()?;

            let mut imps = Vec::new();
            extract_imports(parsed.suite(), &mut imps);
            let cext_mods = crate::prefetch::matches_single_phase_import(&imps, &single_phase_exts);

            let mod_global = has_global_mutation(parsed.suite())
                || src.contains("sys.modules[")
                || src.contains("os.environ[");

            let os_global = src.contains("os.umask(")
                || src.contains("os.chdir(")
                || src.contains("monkeypatch.chdir(")
                || src.contains("monkeypatch.setenv(")
                || src.contains("monkeypatch.delenv(")
                || src.contains("os.putenv(")
                || src.contains("pytester")
                || src.contains("testdir");

            let fixed_port = has_fixed_port_session_fixture(parsed.suite(), &src);
            let zero_assert = is_test && !crate::pure_opt::stmt_contains_assert(parsed.suite());

            Some(FileFinding {
                rel,
                is_test,
                zero_assert,
                mod_global,
                os_global,
                cext_mods,
                fixed_port,
            })
        })
        .collect();

    let mut total_test_files = 0usize;
    let mut zero_assert_test_files = 0usize;
    let mut module_global_mutations = Vec::new();
    let mut os_process_mutations = Vec::new();
    let mut single_phase_c_extensions = Vec::new();
    let mut fixed_port_session_fixtures = Vec::new();

    for f in findings {
        if f.is_test {
            total_test_files += 1;
            if f.zero_assert {
                zero_assert_test_files += 1;
            }
        }
        if f.mod_global {
            module_global_mutations.push(f.rel.clone());
        }
        if f.os_global {
            os_process_mutations.push(f.rel.clone());
        }
        if !f.cext_mods.is_empty() {
            single_phase_c_extensions.push(format!("{} ({})", f.rel, f.cext_mods.join(", ")));
        }
        if f.fixed_port {
            fixed_port_session_fixtures.push(f.rel);
        }
    }

    module_global_mutations.sort();
    os_process_mutations.sort();
    single_phase_c_extensions.sort();
    fixed_port_session_fixtures.sort();

    let zero_assert_ratio = if total_test_files == 0 {
        0.0
    } else {
        zero_assert_test_files as f64 / total_test_files as f64
    };
    let recommended_backend =
        if !os_process_mutations.is_empty() || !single_phase_c_extensions.is_empty() {
            "fork".to_string()
        } else {
            "subinterp".to_string()
        };

    Ok(DoctorReport {
        indexed_python_files: files.len(),
        total_test_files,
        zero_assert_test_files,
        zero_assert_ratio,
        module_global_mutations,
        os_process_mutations,
        single_phase_c_extensions,
        fixed_port_session_fixtures,
        recommended_backend,
    })
}

pub fn print_doctor_report(rep: &DoctorReport) {
    println!(
        "ryjin doctor: {} Python files scanned ({} test files, zero-assert ratio {:.1}%)",
        rep.indexed_python_files,
        rep.total_test_files,
        rep.zero_assert_ratio * 100.0
    );
    println!("  recommended backend:       {}", rep.recommended_backend);
    println!(
        "  module global mutations:   {}",
        rep.module_global_mutations.len()
    );
    println!(
        "  OS process mutations:      {}",
        rep.os_process_mutations.len()
    );
    println!(
        "  single-phase C-extensions: {}",
        rep.single_phase_c_extensions.len()
    );
    println!(
        "  fixed-port session fix.:   {}",
        rep.fixed_port_session_fixtures.len()
    );
    for (label, list) in [
        ("module_global", &rep.module_global_mutations),
        ("os_process", &rep.os_process_mutations),
        ("single_phase_cext", &rep.single_phase_c_extensions),
        ("fixed_port_fixture", &rep.fixed_port_session_fixtures),
    ] {
        for item in list.iter().take(10) {
            println!("    [{label}] {item}");
        }
    }
}

const PROCESS_ISOLATED_PYTEST11: &[&str] = &[
    "django",
    "pytest_django",
    "time_machine",
    "_time_machine",
    "pytester",
    "freezegun",
    "pytest_freezer",
    "pytest_flask",
    "pytest_qt",
    "pytest_playwright",
    "playwright",
    "pytest_selenium",
    "pytest_bdd",
    "pytest_vcr",
    "pytest_recording",
    "pytest_celery",
    "pytest_postgresql",
    "pytest_redis",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum PluginCompatClass {
    #[serde(rename = "native_replaced")]
    NativeReplaced,
    #[serde(rename = "loaded")]
    Loaded,
    #[serde(rename = "tier_b_isolated")]
    ProcessIsolated,
}

#[derive(Debug, Clone, Serialize)]
pub struct PluginCompatEntry {
    pub name: String,
    pub entry_point: String,
    pub source: String,
    pub status: PluginCompatClass,
}

#[derive(Debug, Clone, Serialize)]
pub struct CovCompatInfo {
    pub sources: Vec<String>,
    pub omit: Vec<String>,
    pub branch_enabled: bool,
    pub fail_under: Option<f64>,
    pub exclude_patterns_count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorCompatReport {
    pub python_path: String,
    pub python_version: Option<String>,
    pub pytest_version: Option<String>,
    pub plugins: Vec<PluginCompatEntry>,
    pub single_phase_c_extensions: Vec<String>,
    pub custom_runtest_hooks: Vec<String>,
    pub unsupported_cov_plugins: Vec<String>,
    pub active_config_path: Option<String>,
    pub active_addopts: Vec<String>,
    pub coverage_config: CovCompatInfo,
    pub recommended_backend: String,
    pub migration_safe: bool,
    pub warnings: Vec<String>,
}

const CONFTEST_RUNTEST_HOOKS: &[&str] = &[
    "pytest_runtest_protocol",
    "pytest_runtest_call",
    "pytest_runtest_setup",
];

fn find_custom_conftest_runtest_hooks(root: &Path) -> Vec<String> {
    let files = discover_all_project_python_files(root);
    let mut found = Vec::new();
    for path in files {
        if path.file_name().and_then(|n| n.to_str()) != Some("conftest.py") {
            continue;
        }
        let Ok(src) = read_source(&path) else {
            continue;
        };
        let Ok(parsed) = parse_module(&src) else {
            continue;
        };
        let rel = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        for stmt in parsed.suite() {
            if let Stmt::FunctionDef(f) = stmt {
                let name = f.name.as_str();
                if CONFTEST_RUNTEST_HOOKS.contains(&name) {
                    found.push(format!("{rel}:{name}"));
                }
            }
        }
    }
    found.sort();
    found.dedup();
    found
}

fn parse_ini_cov_run_plugins(txt: &str, run_sections: &[&str]) -> Vec<String> {
    let mut plugins = Vec::new();
    let mut section = String::new();
    let mut lines = txt.lines().peekable();
    while let Some(line) = lines.next() {
        let t = line.trim();
        if t.is_empty() || t.starts_with(['#', ';']) {
            continue;
        }
        if let Some(h) = t.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            section = h.trim().to_ascii_lowercase();
            continue;
        }
        if !run_sections.contains(&section.as_str()) {
            continue;
        }
        let sep_pos = match (t.find('='), t.find(':')) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let Some(pos) = sep_pos else {
            continue;
        };
        let key = t[..pos].trim().to_ascii_lowercase();
        if key != "plugins" {
            continue;
        }
        let mut val = t[pos + 1..].trim().to_string();
        while let Some(next_line) = lines.peek() {
            let nt = next_line.trim();
            if nt.is_empty() || nt.starts_with(['#', ';']) {
                lines.next();
                continue;
            }
            if next_line.starts_with([' ', '\t']) {
                lines.next();
                if !val.is_empty() {
                    val.push('\n');
                }
                val.push_str(nt);
            } else {
                break;
            }
        }
        for item in val.split([',', '\n']) {
            let trimmed = item.trim();
            if !trimmed.is_empty() {
                plugins.push(trimmed.to_string());
            }
        }
    }
    plugins
}

fn discover_coverage_run_plugins(root: &Path) -> Vec<String> {
    let covrc = root.join(".coveragerc");
    if covrc.is_file()
        && let Ok(txt) = std::fs::read_to_string(&covrc)
    {
        return parse_ini_cov_run_plugins(&txt, &["run", "coverage:run"]);
    }
    for ini_name in ["setup.cfg", "tox.ini"] {
        let p = root.join(ini_name);
        if p.is_file()
            && let Ok(txt) = std::fs::read_to_string(&p)
        {
            let has_cov = txt.lines().any(|line| {
                let t = line.trim();
                t.strip_prefix('[')
                    .and_then(|s| s.strip_suffix(']'))
                    .is_some_and(|hdr| hdr.trim().to_ascii_lowercase().starts_with("coverage:"))
            });
            if has_cov {
                return parse_ini_cov_run_plugins(&txt, &["coverage:run"]);
            }
        }
    }
    let pyproject = root.join("pyproject.toml");
    if pyproject.is_file()
        && let Ok(txt) = std::fs::read_to_string(&pyproject)
        && let Ok(doc) = toml::from_str::<toml::Value>(&txt)
        && let Some(val) = doc
            .get("tool")
            .and_then(|t| t.get("coverage"))
            .and_then(|c| c.get("run"))
            .and_then(|r| r.get("plugins"))
    {
        if let Some(arr) = val.as_array() {
            return arr
                .iter()
                .filter_map(toml::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .collect();
        }
        if let Some(s) = val.as_str() {
            return s
                .split([',', '\n'])
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(ToOwned::to_owned)
                .collect();
        }
    }
    Vec::new()
}

fn probe_python_and_pytest_versions(
    root: &Path,
    python: Option<&Path>,
) -> (String, Option<String>, Option<String>) {
    let py = crate::daemon::resolve_python(root, python);
    let py_str = py.to_string_lossy().into_owned();
    let mut cmd = std::process::Command::new(&py);
    crate::daemon::configure_python_child_env(&mut cmd, &py);
    let out = cmd
        .args([
            "-c",
            "import sys\nprint(sys.version.split()[0])\ntry:\n import pytest\n print(pytest.__version__)\nexcept Exception:\n print('')",
        ])
        .output();
    let Ok(out) = out else {
        return (py_str, None, None);
    };
    if !out.status.success() {
        return (py_str, None, None);
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut lines = stdout.lines().map(str::trim);
    let py_ver = lines.next().filter(|s| !s.is_empty()).map(str::to_string);
    let pt_ver = lines.next().filter(|s| !s.is_empty()).map(str::to_string);
    (py_str, py_ver, pt_ver)
}

fn classify_plugin_compat(name: &str, entry_point: &str) -> PluginCompatClass {
    if crate::prefetch::is_denylisted_pytest11(name, entry_point) {
        return PluginCompatClass::NativeReplaced;
    }
    let variants = crate::prefetch::plugin_key_variants(name, entry_point);
    if variants
        .iter()
        .any(|v| PROCESS_ISOLATED_PYTEST11.contains(&v.as_str()))
    {
        PluginCompatClass::ProcessIsolated
    } else {
        PluginCompatClass::Loaded
    }
}

pub fn run_doctor_compat(root: &Path, python: Option<&Path>) -> Result<DoctorCompatReport> {
    let (python_path, python_version, pytest_version) =
        probe_python_and_pytest_versions(root, python);
    let (discovered, sp_resolved) = crate::prefetch::discover_pytest11_plugins(root, python);
    let plugins: Vec<PluginCompatEntry> = discovered
        .into_iter()
        .map(|p| {
            let status = classify_plugin_compat(&p.name, &p.entry_point);
            PluginCompatEntry {
                name: p.name,
                entry_point: p.entry_point,
                source: p.source,
                status,
            }
        })
        .collect();

    let ast_rep = run_doctor_with_python(root, python)?;
    let settings = crate::pytest_config::resolve_active_settings(root, None, &[], python, &[]);
    let mut warnings = Vec::new();
    let cov_cfg = match crate::cov_config::resolve_cov_config(root, None, &[], None) {
        Ok(c) => c,
        Err(e) => {
            warnings.push(format!("coverage config parse error: {e}"));
            crate::cov_config::ResolvedCovConfig::default()
        }
    };
    if python_version.is_none() {
        warnings.push("failed to execute resolved Python interpreter".to_string());
    }
    if pytest_version.is_none() {
        warnings.push("pytest is not importable in the resolved Python environment".to_string());
    }
    if !sp_resolved {
        warnings.push(
            "non-venv site-packages detected; static test pruning will stay conservative"
                .to_string(),
        );
    }
    if settings
        .addopts_tokens
        .iter()
        .any(|t| t == "--cov-context" || t.starts_with("--cov-context="))
    {
        warnings
            .push("addopts includes --cov-context which delegates to pytest passthrough".into());
    }

    let custom_runtest_hooks = find_custom_conftest_runtest_hooks(root);
    for hook in &custom_runtest_hooks {
        warnings.push(format!(
            "custom conftest.py runtest hook `{hook}` disables direct-call fast path"
        ));
    }

    let unsupported_cov_plugins: Vec<String> = discover_coverage_run_plugins(root)
        .into_iter()
        .filter(|p| {
            let trimmed = p.trim();
            !trimmed.eq_ignore_ascii_case("covdefaults")
                && !trimmed.eq_ignore_ascii_case("coverage_conditional_plugin")
        })
        .collect();
    let has_pytest_cov = if unsupported_cov_plugins.is_empty() {
        true
    } else {
        crate::cov_config::python_has_pytest_cov(root, python)
    };
    if !unsupported_cov_plugins.is_empty() {
        if has_pytest_cov {
            warnings.push(format!(
                "unsupported [tool.coverage.run] coverage plugin(s) ({}); native coverage will not run them (use pytest-cov passthrough)",
                unsupported_cov_plugins.join(", ")
            ));
        } else {
            warnings.push(format!(
                "unsupported [tool.coverage.run] coverage plugin(s) ({}) require `pytest-cov`, which is not installed",
                unsupported_cov_plugins.join(", ")
            ));
        }
    }

    let has_isolated_plugin = plugins
        .iter()
        .any(|p| p.status == PluginCompatClass::ProcessIsolated);
    let recommended_backend = if has_isolated_plugin
        || !ast_rep.os_process_mutations.is_empty()
        || !ast_rep.single_phase_c_extensions.is_empty()
    {
        "fork".to_string()
    } else {
        "subinterp".to_string()
    };
    let migration_safe = python_version.is_some()
        && pytest_version.is_some()
        && settings.invalid_explicit_config.is_none()
        && (unsupported_cov_plugins.is_empty() || has_pytest_cov);

    Ok(DoctorCompatReport {
        python_path,
        python_version,
        pytest_version,
        plugins,
        single_phase_c_extensions: ast_rep.single_phase_c_extensions,
        custom_runtest_hooks,
        unsupported_cov_plugins,
        active_config_path: settings
            .active_config_path
            .map(|p| p.to_string_lossy().into_owned()),
        active_addopts: settings.addopts_tokens,
        coverage_config: CovCompatInfo {
            sources: cov_cfg.sources,
            omit: cov_cfg.omit,
            branch_enabled: cov_cfg.branch_enabled,
            fail_under: cov_cfg.fail_under,
            exclude_patterns_count: cov_cfg.exclude_patterns.len(),
        },
        recommended_backend,
        migration_safe,
        warnings,
    })
}

pub fn print_doctor_compat(rep: &DoctorCompatReport, json_out: bool) {
    if json_out {
        if let Ok(text) = serde_json::to_string_pretty(rep) {
            println!("{text}");
        }
        return;
    }
    println!(
        "ryjin doctor --compat: python={} pytest={} migration_safe={}",
        rep.python_version.as_deref().unwrap_or("unknown"),
        rep.pytest_version.as_deref().unwrap_or("missing"),
        rep.migration_safe
    );
    println!("  python path:               {}", rep.python_path);
    println!("  recommended backend:       {}", rep.recommended_backend);
    println!(
        "  active config:             {}",
        rep.active_config_path.as_deref().unwrap_or("(none)")
    );
    println!("  active addopts:            {:?}", rep.active_addopts);
    println!(
        "  coverage config:           branch={}, sources={:?}, omit={:?}, fail_under={:?}",
        rep.coverage_config.branch_enabled,
        rep.coverage_config.sources,
        rep.coverage_config.omit,
        rep.coverage_config.fail_under
    );
    println!(
        "  single-phase C-extensions: {}",
        rep.single_phase_c_extensions.len()
    );
    if !rep.custom_runtest_hooks.is_empty() {
        println!(
            "  custom runtest hooks:      {}",
            rep.custom_runtest_hooks.join(", ")
        );
    }
    if !rep.unsupported_cov_plugins.is_empty() {
        println!(
            "  unsupported cov plugins:   {}",
            rep.unsupported_cov_plugins.join(", ")
        );
    }
    println!("  discovered pytest11:       {}", rep.plugins.len());
    for p in &rep.plugins {
        let label = match p.status {
            PluginCompatClass::NativeReplaced => "native_replaced",
            PluginCompatClass::Loaded => "loaded",
            PluginCompatClass::ProcessIsolated => "tier_b_isolated",
        };
        println!(
            "    [{label}] {} = {} ({})",
            p.name, p.entry_point, p.source
        );
    }
    for w in &rep.warnings {
        println!("  warning: {w}");
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PlanShard {
    pub shard_index: usize,
    pub total_weight_ms: f64,
    pub files: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlanReport {
    pub backend: String,
    pub workers: usize,
    pub shard: Option<(usize, usize)>,
    pub total_test_files: usize,
    pub surviving_test_files: usize,
    pub kleene_pruned_files: usize,
    pub zero_assert_files: usize,
    pub stateful_order_locked_files: usize,
    pub shards: Vec<PlanShard>,
}

fn load_duration_weights(root: &Path) -> BTreeMap<String, f64> {
    let p = root.join(".ryjin_cache").join("durations_v1.json");
    std::fs::read(p)
        .ok()
        .and_then(|b| serde_json::from_slice::<BTreeMap<String, f64>>(&b).ok())
        .unwrap_or_default()
}

pub fn build_plan_report(root: &Path, cfg: &RunConfig) -> Result<PlanReport> {
    let audit = if cfg.pyargs {
        crate::pure_opt::PruneAuditSummary::default()
    } else {
        audit_and_prune_test_files_with_ignores(
            root,
            &cfg.paths,
            &cfg.ignores,
            cfg.keyword.as_deref(),
            cfg.markexpr.as_deref(),
        )
    };
    let path_bufs: Vec<std::path::PathBuf> = audit
        .surviving_test_files
        .iter()
        .map(std::path::PathBuf::from)
        .collect();
    let collected = if cfg.pyargs {
        None
    } else {
        Some(collect_suite(root, &path_bufs, cfg.keyword.as_deref())?)
    };
    let durations = load_duration_weights(root);

    let shard_count = cfg.shard.map(|(_, n)| n).unwrap_or(1).max(1);
    let mut weighted_files: Vec<(f64, String)> = audit
        .surviving_test_files
        .iter()
        .map(|rel| {
            let static_cases = collected
                .as_ref()
                .and_then(|c| c.files.iter().find(|f| &f.rel_path == rel))
                .map(|f| f.tests.iter().map(|t| t.static_cases).sum::<usize>())
                .unwrap_or(1)
                .max(1) as f64;
            let weight = durations.get(rel).copied().unwrap_or(static_cases * 10.0);
            (weight, rel.clone())
        })
        .collect();
    weighted_files.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    let mut heap: BinaryHeap<Reverse<(u64, usize)>> = BinaryHeap::new();
    let mut buckets: Vec<PlanShard> = (1..=shard_count)
        .map(|idx| {
            heap.push(Reverse((0, idx - 1)));
            PlanShard {
                shard_index: idx,
                total_weight_ms: 0.0,
                files: Vec::new(),
            }
        })
        .collect();

    for (weight, rel) in weighted_files {
        if let Some(Reverse((load_us, bidx))) = heap.pop() {
            let add_us = (weight * 1000.0).max(1.0) as u64;
            buckets[bidx].total_weight_ms += weight;
            buckets[bidx].files.push(rel);
            heap.push(Reverse((load_us + add_us, bidx)));
        }
    }
    for b in &mut buckets {
        b.files.sort();
    }

    let backend = if cfg.backend == "spawn" {
        "spawn".to_string()
    } else if cfg.backend == "fork" || audit.requires_process_isolation {
        "fork".to_string()
    } else if cfg.backend == "subinterp" || cfg.subinterp {
        "subinterp".to_string()
    } else {
        "auto (subinterp on 3.14+, fork/spawn on 3.11-3.13)".to_string()
    };

    Ok(PlanReport {
        backend,
        workers: crate::runner::compute_io_worker_scaling(cfg, &audit, None).0,
        shard: cfg.shard,
        total_test_files: audit.total_test_files,
        surviving_test_files: audit.surviving_test_files.len(),
        kleene_pruned_files: audit.pruned_by_kleene,
        zero_assert_files: audit.zero_assert_files.len(),
        stateful_order_locked_files: audit.stateful_order_locked_files.len(),
        shards: buckets,
    })
}

pub fn print_plan_report(rep: &PlanReport) {
    println!(
        "ryjin plan: backend={}, workers={}, tests={}/{} (pruned={}, zero_assert={}, order_locked={})",
        rep.backend,
        rep.workers,
        rep.surviving_test_files,
        rep.total_test_files,
        rep.kleene_pruned_files,
        rep.zero_assert_files,
        rep.stateful_order_locked_files
    );
    if let Some((m, n)) = rep.shard {
        println!("  active shard: {m}/{n}");
    }
    for s in &rep.shards {
        println!(
            "  shard {}: {} file(s), est {:.1} ms",
            s.shard_index,
            s.files.len(),
            s.total_weight_ms
        );
    }
}
