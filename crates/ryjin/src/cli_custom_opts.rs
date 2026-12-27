//! Static AST discovery of custom `pytest_addoption` flags in first-party `conftest.py`
//! and `pytest_plugins` modules so suites stay on native parallel execution instead of
//! falling back to single-process pytest passthrough.

use heki_ast::raw_ast::{Expr, Stmt};
use heki_ast::{parse_module, read_source};
use heki_env::project_layout::{detect_project_source_roots, resolve_module_paths};
use heki_env::pytest_settings::Disk;
use ignore::WalkBuilder;
use rustc_hash::{FxHashMap, FxHashSet};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CustomOptArity {
    Flag,
    OneValue,
    OptionalValue,
    ZeroOrMore,
    OneOrMore,
    Exact(usize),
}

#[derive(Debug, Clone, Default)]
pub struct CustomPytestOptions {
    opts: FxHashMap<String, CustomOptArity>,
}

impl CustomPytestOptions {
    pub fn is_empty(&self) -> bool {
        self.opts.is_empty()
    }

    pub fn get(&self, name: &str) -> Option<CustomOptArity> {
        self.opts.get(name).copied()
    }

    /// Try to consume `raw[*i]` (and any associated value tokens) as a discovered
    /// custom pytest option, appending the original tokens to `extra_cli_args`.
    /// When returning `true`, `*i` points to the last consumed token (caller advances by 1).
    pub fn try_consume_arg(
        &self,
        raw: &[String],
        i: &mut usize,
        extra_cli_args: &mut Vec<String>,
    ) -> bool {
        let arg = raw[*i].as_str();
        if !arg.starts_with('-') || arg == "-" || arg == "--" {
            return false;
        }
        if let Some((flag, _val)) = arg.split_once('=') {
            if let Some(arity) = self.opts.get(flag)
                && !matches!(arity, CustomOptArity::Flag)
            {
                extra_cli_args.push(arg.to_string());
                return true;
            }
            return false;
        }
        if let Some(&arity) = self.opts.get(arg) {
            return self.consume_exact(arity, arg, raw, i, extra_cli_args);
        }
        // Short flag with attached value, e.g. `-Pfoo`.
        if arg.len() > 2
            && !arg.starts_with("--")
            && let Some(short) = arg.get(..2)
            && short.is_ascii()
            && let Some(&arity) = self.opts.get(short)
            && matches!(
                arity,
                CustomOptArity::OneValue | CustomOptArity::OptionalValue
            )
        {
            extra_cli_args.push(arg.to_string());
            return true;
        }
        false
    }

    fn consume_exact(
        &self,
        arity: CustomOptArity,
        arg: &str,
        raw: &[String],
        i: &mut usize,
        extra_cli_args: &mut Vec<String>,
    ) -> bool {
        match arity {
            CustomOptArity::Flag => {
                extra_cli_args.push(arg.to_string());
                true
            }
            CustomOptArity::OneValue => {
                if *i + 1 >= raw.len() {
                    return false;
                }
                extra_cli_args.push(arg.to_string());
                *i += 1;
                extra_cli_args.push(raw[*i].clone());
                true
            }
            CustomOptArity::OptionalValue => {
                extra_cli_args.push(arg.to_string());
                if *i + 1 < raw.len() && !raw[*i + 1].starts_with('-') {
                    *i += 1;
                    extra_cli_args.push(raw[*i].clone());
                }
                true
            }
            CustomOptArity::ZeroOrMore => {
                extra_cli_args.push(arg.to_string());
                while *i + 1 < raw.len() && !raw[*i + 1].starts_with('-') {
                    *i += 1;
                    extra_cli_args.push(raw[*i].clone());
                }
                true
            }
            CustomOptArity::OneOrMore => {
                if *i + 1 >= raw.len() || raw[*i + 1].starts_with('-') {
                    return false;
                }
                extra_cli_args.push(arg.to_string());
                while *i + 1 < raw.len() && !raw[*i + 1].starts_with('-') {
                    *i += 1;
                    extra_cli_args.push(raw[*i].clone());
                }
                true
            }
            CustomOptArity::Exact(n) => {
                if *i + n >= raw.len() {
                    return false;
                }
                extra_cli_args.push(arg.to_string());
                for _ in 0..n {
                    *i += 1;
                    extra_cli_args.push(raw[*i].clone());
                }
                true
            }
        }
    }
}

const SKIP_DIRS: &[&str] = &[
    ".git",
    ".venv",
    "venv",
    "env",
    "node_modules",
    "__pycache__",
    ".ryjin_cache",
    ".pytest_cache",
    "target",
    "build",
    "dist",
    ".tox",
    ".nox",
    ".mypy_cache",
    ".ruff_cache",
    ".eggs",
    "site-packages",
];

fn should_skip_dir(name: &str, norecurse: &globset::GlobSet) -> bool {
    SKIP_DIRS.contains(&name) || norecurse.is_match(name)
}

fn build_norecurse_set(root: &Path, explicit_cfg: Option<&Path>) -> globset::GlobSet {
    let settings = heki_env::pytest_settings::resolve_pytest_settings(root, explicit_cfg);
    let mut builder = globset::GlobSetBuilder::new();
    for pat in settings.norecursedirs().unwrap_or_default() {
        if let Ok(g) = globset::Glob::new(&pat) {
            builder.add(g);
        }
    }
    builder
        .build()
        .unwrap_or_else(|_| globset::GlobSet::empty())
}

pub fn discover_custom_pytest_options(
    root: &Path,
    explicit_cfg: Option<&Path>,
) -> CustomPytestOptions {
    let settings = heki_env::pytest_settings::resolve_pytest_settings(root, explicit_cfg);
    let allow_namespaces = settings.consider_namespace_packages().unwrap_or(true);
    let mut source_roots = detect_project_source_roots(root);
    for entry in settings.pythonpath() {
        let clean = entry.trim().trim_matches('/').to_string();
        if !clean.is_empty() && clean != "." && !source_roots.contains(&clean) {
            source_roots.push(clean);
        }
    }
    let norecurse = build_norecurse_set(root, explicit_cfg);
    let mut queue: Vec<PathBuf> = Vec::new();
    let mut walker = WalkBuilder::new(root);
    walker
        .standard_filters(false)
        .hidden(false)
        .filter_entry(move |entry| {
            if entry.depth() == 0 {
                return true;
            }
            if entry.file_type().is_some_and(|ft| ft.is_dir()) {
                let name = entry.file_name().to_string_lossy();
                return !should_skip_dir(&name, &norecurse);
            }
            true
        });
    for entry in walker.build().flatten() {
        if entry.file_type().is_some_and(|ft| ft.is_file()) && entry.file_name() == "conftest.py" {
            queue.push(entry.into_path());
        }
    }
    queue.sort();

    let mut visited: FxHashSet<PathBuf> = FxHashSet::default();
    let mut out = CustomPytestOptions::default();
    while let Some(path) = queue.pop() {
        let key = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        if !visited.insert(key) {
            continue;
        }
        let Ok(src) = read_source(&path) else {
            continue;
        };
        let Ok(parsed) = parse_module(&src) else {
            continue;
        };
        let plugin_refs = extract_pytest_plugins(parsed.suite());
        scan_stmts_for_addoption(parsed.suite(), &mut out.opts);
        let parent = path.parent().unwrap_or(root);
        let imp_rel = path
            .strip_prefix(root)
            .ok()
            .map(|p| p.to_string_lossy().replace('\\', "/"));
        for mod_name in plugin_refs {
            if let Some(mod_path) = resolve_local_plugin_module(
                root,
                parent,
                imp_rel.as_deref(),
                &source_roots,
                allow_namespaces,
                &mod_name,
            ) {
                queue.push(mod_path);
            }
        }
    }
    out
}

fn resolve_local_plugin_module(
    root: &Path,
    conftest_dir: &Path,
    importer_rel: Option<&str>,
    source_roots: &[String],
    allow_namespaces: bool,
    mod_name: &str,
) -> Option<PathBuf> {
    let trimmed = mod_name.trim();
    if trimmed.is_empty() || trimmed.starts_with('.') {
        return None;
    }
    if let Some(rel) = resolve_module_paths(
        root,
        trimmed,
        source_roots,
        importer_rel,
        allow_namespaces,
        &Disk,
    )
    .into_iter()
    .last()
    {
        let resolved = root.join(rel);
        if resolved.is_file() {
            return Some(resolved);
        }
    }
    let rel_parts: Vec<&str> = trimmed.split('.').collect();
    for base in [conftest_dir, root, &root.join("src"), &root.join("tests")] {
        let mut p = base.to_path_buf();
        for part in &rel_parts {
            p.push(part);
        }
        let file_cand = p.with_extension("py");
        if file_cand.is_file() {
            return Some(file_cand);
        }
        let init_cand = p.join("__init__.py");
        if init_cand.is_file() {
            return Some(init_cand);
        }
    }
    None
}

fn extract_string_list(expr: &Expr) -> Vec<String> {
    match expr {
        Expr::StringLiteral(s) => vec![s.value.to_str().to_string()],
        Expr::List(l) => l.elts.iter().filter_map(expr_as_str).collect(),
        Expr::Tuple(t) => t.elts.iter().filter_map(expr_as_str).collect(),
        _ => Vec::new(),
    }
}

fn expr_as_str(expr: &Expr) -> Option<String> {
    match expr {
        Expr::StringLiteral(s) => Some(s.value.to_str().to_string()),
        _ => None,
    }
}

fn extract_pytest_plugins(stmts: &[Stmt]) -> Vec<String> {
    let mut out = Vec::new();
    for stmt in stmts {
        match stmt {
            Stmt::Assign(a) => {
                if a.targets
                    .iter()
                    .any(|t| matches!(t, Expr::Name(n) if n.id.as_str() == "pytest_plugins"))
                {
                    out.extend(extract_string_list(&a.value));
                }
            }
            Stmt::AnnAssign(a) => {
                if matches!(a.target.as_ref(), Expr::Name(n) if n.id.as_str() == "pytest_plugins")
                    && let Some(val) = a.value.as_ref()
                {
                    out.extend(extract_string_list(val));
                }
            }
            _ => {}
        }
    }
    out
}

fn scan_stmts_for_addoption(stmts: &[Stmt], out: &mut FxHashMap<String, CustomOptArity>) {
    for stmt in stmts {
        match stmt {
            Stmt::FunctionDef(f) => scan_stmts_for_addoption(&f.body, out),
            Stmt::ClassDef(c) => scan_stmts_for_addoption(&c.body, out),
            Stmt::If(s) => {
                scan_stmts_for_addoption(&s.body, out);
                for clause in &s.elif_else_clauses {
                    scan_stmts_for_addoption(&clause.body, out);
                }
            }
            Stmt::For(s) => {
                scan_stmts_for_addoption(&s.body, out);
                scan_stmts_for_addoption(&s.orelse, out);
            }
            Stmt::While(s) => {
                scan_stmts_for_addoption(&s.body, out);
                scan_stmts_for_addoption(&s.orelse, out);
            }
            Stmt::With(s) => scan_stmts_for_addoption(&s.body, out),
            Stmt::Try(s) => {
                scan_stmts_for_addoption(&s.body, out);
                for h in &s.handlers {
                    let heki_ast::raw_ast::ExceptHandler::ExceptHandler(eh) = h;
                    scan_stmts_for_addoption(&eh.body, out);
                }
                scan_stmts_for_addoption(&s.orelse, out);
                scan_stmts_for_addoption(&s.finalbody, out);
            }
            Stmt::Expr(e) => scan_expr_for_addoption(&e.value, out),
            Stmt::Assign(a) => scan_expr_for_addoption(&a.value, out),
            _ => {}
        }
    }
}

fn scan_expr_for_addoption(expr: &Expr, out: &mut FxHashMap<String, CustomOptArity>) {
    if let Expr::Call(call) = expr {
        if let Expr::Attribute(attr) = call.func.as_ref()
            && matches!(
                attr.attr.as_str(),
                "addoption" | "addargument" | "add_option" | "add_argument"
            )
        {
            record_option_call(call, out);
        }
        scan_expr_for_addoption(&call.func, out);
        for arg in &call.arguments.args {
            scan_expr_for_addoption(arg, out);
        }
        for kw in &call.arguments.keywords {
            scan_expr_for_addoption(&kw.value, out);
        }
    }
}

fn is_boolean_optional_action(expr: &Expr) -> bool {
    match expr {
        Expr::Name(n) => n.id.as_str() == "BooleanOptionalAction",
        Expr::Attribute(a) => a.attr.as_str() == "BooleanOptionalAction",
        _ => false,
    }
}

fn record_option_call(
    call: &heki_ast::raw_ast::ExprCall,
    out: &mut FxHashMap<String, CustomOptArity>,
) {
    let mut names: Vec<String> = Vec::new();
    for arg in &call.arguments.args {
        if let Some(s) = expr_as_str(arg)
            && s.starts_with('-')
        {
            names.push(s);
        } else {
            break;
        }
    }
    if names.is_empty() {
        return;
    }

    let mut action_str: Option<String> = None;
    let mut bool_opt = false;
    let mut nargs_override: Option<CustomOptArity> = None;
    for kw in &call.arguments.keywords {
        let Some(kname) = kw.arg.as_ref().map(|id| id.as_str()) else {
            continue;
        };
        if kname == "action" {
            if is_boolean_optional_action(&kw.value) {
                bool_opt = true;
            } else {
                action_str = expr_as_str(&kw.value);
            }
        } else if kname == "nargs" {
            if let Some(ns) = expr_as_str(&kw.value) {
                nargs_override = match ns.as_str() {
                    "?" => Some(CustomOptArity::OptionalValue),
                    "*" => Some(CustomOptArity::ZeroOrMore),
                    "+" => Some(CustomOptArity::OneOrMore),
                    _ => None,
                };
            } else if let Expr::NumberLiteral(num) = &kw.value
                && let heki_ast::raw_ast::Number::Int(iv) = &num.value
                && let Some(n) = iv.as_usize()
            {
                nargs_override = Some(if n == 0 {
                    CustomOptArity::Flag
                } else {
                    CustomOptArity::Exact(n)
                });
            }
        }
    }

    if bool_opt {
        for name in names {
            out.insert(name.clone(), CustomOptArity::Flag);
            if let Some(rest) = name.strip_prefix("--") {
                out.insert(format!("--no-{rest}"), CustomOptArity::Flag);
            }
        }
        return;
    }

    let arity = if let Some(ov) = nargs_override {
        ov
    } else {
        match action_str.as_deref() {
            Some("store_true" | "store_false" | "store_const" | "append_const" | "count") => {
                CustomOptArity::Flag
            }
            _ => CustomOptArity::OneValue,
        }
    };
    for name in names {
        out.insert(name, arity);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_addoption_and_pytest_plugins() {
        let dir = std::env::temp_dir().join(format!("ryjin_copt_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("tests")).unwrap();
        std::fs::write(
            dir.join("conftest.py"),
            r#"
import argparse
pytest_plugins = ["tests.opt_plugin"]

def _add_more(parser):
    parser.addoption("--skip-value-checks", action="store_true")
    parser.addoption("--color-mode", action=argparse.BooleanOptionalAction)

def pytest_addoption(parser):
    group = parser.getgroup("custom")
    group.addoption("--test-part", default=None)
    group.addoption("--pair", nargs=2)
    group.addoption("--opt-tag", nargs="?")
    _add_more(parser)
"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("tests/opt_plugin.py"),
            r#"
def pytest_addoption(parser):
    parser.addoption("--os-selection", default="all")
    parser.addoption("--tags", nargs="+")
"#,
        )
        .unwrap();

        let opts = discover_custom_pytest_options(&dir, None);
        assert_eq!(opts.get("--test-part"), Some(CustomOptArity::OneValue));
        assert_eq!(opts.get("--skip-value-checks"), Some(CustomOptArity::Flag));
        assert_eq!(opts.get("--color-mode"), Some(CustomOptArity::Flag));
        assert_eq!(opts.get("--no-color-mode"), Some(CustomOptArity::Flag));
        assert_eq!(opts.get("--pair"), Some(CustomOptArity::Exact(2)));
        assert_eq!(opts.get("--opt-tag"), Some(CustomOptArity::OptionalValue));
        assert_eq!(opts.get("--os-selection"), Some(CustomOptArity::OneValue));
        assert_eq!(opts.get("--tags"), Some(CustomOptArity::OneOrMore));

        let raw = vec![
            "--test-part=a@1/4".to_string(),
            "--skip-value-checks".to_string(),
            "--os-selection".to_string(),
            "linux".to_string(),
            "--pair".to_string(),
            "x".to_string(),
            "y".to_string(),
        ];
        let mut extra = Vec::new();
        let mut i = 0;
        while i < raw.len() {
            assert!(opts.try_consume_arg(&raw, &mut i, &mut extra));
            i += 1;
        }
        assert_eq!(extra, raw);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
