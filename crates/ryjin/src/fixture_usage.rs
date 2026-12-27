//! Unified pytest fixture definition and usage extraction (`@pytest.fixture(name=...)`,
//! parameters excluding non-`indirect` parametrize args, `usefixtures`, `pytestmark`,
//! literal `request.getfixturevalue`, and `pytest_plugins` / hook detection).

use heki_ast::raw_ast::visitor::{self, Visitor};
use heki_ast::raw_ast::{Decorator, Expr, Stmt, StmtClassDef, StmtFunctionDef};
use heki_ast::{LineIndex, ParsedModule, Ranged};
use rustc_hash::FxHashSet;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixtureDefMeta {
    pub name: String,
    pub func_name: String,
    pub scope: String,
    pub autouse: bool,
    pub line: u32,
    pub requested_fixtures: BTreeSet<String>,
    pub has_dynamic_getfixturevalue: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FileFixtureUsage {
    pub fixture_defs: Vec<FixtureDefMeta>,
    pub module_usefixtures: BTreeSet<String>,
    pub requested_fixtures: BTreeSet<String>,
    pub has_dynamic_getfixturevalue: bool,
    #[serde(default)]
    pub has_dynamic_fixture_def: bool,
    pub pytest_plugins: BTreeSet<String>,
    pub has_dynamic_pytest_plugins: bool,
    pub has_pytest_hooks: bool,
}

fn callee_tail(func: &Expr) -> Option<&str> {
    match func {
        Expr::Name(n) => Some(n.id.as_str()),
        Expr::Attribute(a) => Some(a.attr.as_str()),
        _ => None,
    }
}

fn parse_argnames_expr(expr: &Expr) -> Vec<String> {
    match expr {
        Expr::StringLiteral(s) => s
            .value
            .to_str()
            .split(',')
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(ToOwned::to_owned)
            .collect(),
        Expr::List(l) => l
            .elts
            .iter()
            .filter_map(|e| match e {
                Expr::StringLiteral(s) => Some(s.value.to_str().trim().to_string()),
                _ => None,
            })
            .filter(|s| !s.is_empty())
            .collect(),
        Expr::Tuple(t) => t
            .elts
            .iter()
            .filter_map(|e| match e {
                Expr::StringLiteral(s) => Some(s.value.to_str().trim().to_string()),
                _ => None,
            })
            .filter(|s| !s.is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

fn collect_non_indirect_parametrize_args(decorators: &[Decorator]) -> BTreeSet<String> {
    let mut non_indirect = BTreeSet::new();
    for dec in decorators {
        let Expr::Call(call) = &dec.expression else {
            continue;
        };
        if callee_tail(&call.func) != Some("parametrize") {
            continue;
        }
        let Some(argnames_expr) = call.arguments.args.first().or_else(|| {
            call.arguments
                .keywords
                .iter()
                .find(|kw| kw.arg.as_deref() == Some("argnames"))
                .map(|kw| &kw.value)
        }) else {
            continue;
        };
        let names = parse_argnames_expr(argnames_expr);
        let indirect_expr = call
            .arguments
            .keywords
            .iter()
            .find(|kw| kw.arg.as_deref() == Some("indirect"))
            .map(|kw| &kw.value)
            .or_else(|| call.arguments.args.get(2));
        match indirect_expr {
            None => non_indirect.extend(names),
            Some(Expr::BooleanLiteral(b)) if !b.value => non_indirect.extend(names),
            Some(Expr::BooleanLiteral(_)) => {}
            Some(Expr::StringLiteral(s)) => {
                let ind = s.value.to_str().trim();
                for n in names {
                    if n != ind {
                        non_indirect.insert(n);
                    }
                }
            }
            Some(Expr::List(l)) if l.elts.iter().all(|e| matches!(e, Expr::StringLiteral(_))) => {
                let ind: FxHashSet<&str> = l
                    .elts
                    .iter()
                    .filter_map(|e| match e {
                        Expr::StringLiteral(s) => Some(s.value.to_str().trim()),
                        _ => None,
                    })
                    .collect();
                for n in names {
                    if !ind.contains(n.as_str()) {
                        non_indirect.insert(n);
                    }
                }
            }
            Some(Expr::Tuple(t)) if t.elts.iter().all(|e| matches!(e, Expr::StringLiteral(_))) => {
                let ind: FxHashSet<&str> = t
                    .elts
                    .iter()
                    .filter_map(|e| match e {
                        Expr::StringLiteral(s) => Some(s.value.to_str().trim()),
                        _ => None,
                    })
                    .collect();
                for n in names {
                    if !ind.contains(n.as_str()) {
                        non_indirect.insert(n);
                    }
                }
            }
            Some(_) => {}
        }
    }
    non_indirect
}

fn collect_usefixtures_from_expr(expr: &Expr, out: &mut BTreeSet<String>) {
    match expr {
        Expr::Call(c) if callee_tail(&c.func) == Some("usefixtures") => {
            for a in &c.arguments.args {
                if let Expr::StringLiteral(s) = a {
                    let name = s.value.to_str().trim();
                    if !name.is_empty() {
                        out.insert(name.to_string());
                    }
                }
            }
        }
        Expr::List(l) => l
            .elts
            .iter()
            .for_each(|e| collect_usefixtures_from_expr(e, out)),
        Expr::Tuple(t) => t
            .elts
            .iter()
            .for_each(|e| collect_usefixtures_from_expr(e, out)),
        _ => {}
    }
}

fn scan_getfixturevalue_in_stmts(stmts: &[Stmt]) -> (BTreeSet<String>, bool) {
    struct GfvVisitor {
        literals: BTreeSet<String>,
        has_dynamic: bool,
    }
    impl<'a> Visitor<'a> for GfvVisitor {
        fn visit_expr(&mut self, expr: &'a Expr) {
            if let Expr::Call(call) = expr
                && let Expr::Attribute(attr) = &*call.func
                && attr.attr.as_str() == "getfixturevalue"
            {
                if let Some(Expr::StringLiteral(sl)) = call.arguments.args.first()
                    && call.arguments.args.len() == 1
                    && call.arguments.keywords.is_empty()
                {
                    let name = sl.value.to_str().trim();
                    if !name.is_empty() {
                        self.literals.insert(name.to_string());
                    }
                } else {
                    self.has_dynamic = true;
                }
            }
            visitor::walk_expr(self, expr);
        }
    }
    let mut v = GfvVisitor {
        literals: BTreeSet::new(),
        has_dynamic: false,
    };
    for s in stmts {
        v.visit_stmt(s);
    }
    (v.literals, v.has_dynamic)
}

pub fn extract_fixture_def_meta(
    f: &StmtFunctionDef,
    line_idx: &LineIndex,
) -> Option<FixtureDefMeta> {
    for dec in &f.decorator_list {
        let meta = match &dec.expression {
            e if callee_tail(e) == Some("fixture") => {
                Some((f.name.to_string(), "function".to_string(), false))
            }
            Expr::Call(call) if callee_tail(&call.func) == Some("fixture") => {
                let mut name = f.name.to_string();
                let mut scope = "function".to_string();
                let mut autouse = false;
                if let Some(Expr::StringLiteral(s)) = call.arguments.find_argument_value("scope", 0)
                {
                    scope = s.value.to_str().to_string();
                }
                if let Some(autouse_expr) = call.arguments.find_argument_value("autouse", 2) {
                    autouse = match autouse_expr {
                        Expr::BooleanLiteral(b) => b.value,
                        _ => true,
                    };
                }
                if let Some(Expr::StringLiteral(s)) = call.arguments.find_argument_value("name", 4)
                {
                    let n = s.value.to_str().trim();
                    if !n.is_empty() {
                        name = n.to_string();
                    }
                }
                Some((name, scope, autouse))
            }
            _ => None,
        };
        if let Some((name, scope, autouse)) = meta {
            let mut requested = BTreeSet::new();
            let ps = &f.parameters;
            for p in ps.posonlyargs.iter().chain(&ps.args).chain(&ps.kwonlyargs) {
                let pname = p.parameter.name.as_str();
                if p.default.is_none() && pname != "self" && pname != "cls" {
                    requested.insert(pname.to_string());
                }
            }
            let (gfv_lits, has_dyn) = scan_getfixturevalue_in_stmts(&f.body);
            requested.extend(gfv_lits);
            return Some(FixtureDefMeta {
                name,
                func_name: f.name.to_string(),
                scope,
                autouse,
                line: line_idx.line(f.range().start().to_u32()),
                requested_fixtures: requested,
                has_dynamic_getfixturevalue: has_dyn,
            });
        }
    }
    None
}

fn collect_fn_fixture_requests(
    f: &StmtFunctionDef,
    is_method: bool,
    extra_decorators: &[Decorator],
    out_req: &mut BTreeSet<String>,
    out_dyn: &mut bool,
) {
    let mut all_decs = Vec::with_capacity(extra_decorators.len() + f.decorator_list.len());
    all_decs.extend(extra_decorators.iter().cloned());
    all_decs.extend(f.decorator_list.iter().cloned());
    let non_indirect = collect_non_indirect_parametrize_args(&all_decs);
    let ps = &f.parameters;
    for p in ps.posonlyargs.iter().chain(&ps.args).chain(&ps.kwonlyargs) {
        let pname = p.parameter.name.as_str();
        if p.default.is_none()
            && !(is_method && matches!(pname, "self" | "cls"))
            && !non_indirect.contains(pname)
        {
            out_req.insert(pname.to_string());
        }
    }
    for dec in &all_decs {
        collect_usefixtures_from_expr(&dec.expression, out_req);
    }
    let (gfv_lits, has_dyn) = scan_getfixturevalue_in_stmts(&f.body);
    out_req.extend(gfv_lits);
    *out_dyn |= has_dyn;
}

fn collect_pytest_plugins_expr(expr: &Expr, out: &mut BTreeSet<String>, dyn_flag: &mut bool) {
    match expr {
        Expr::StringLiteral(s) => {
            let m = s.value.to_str().trim();
            if !m.is_empty() {
                out.insert(m.to_string());
            }
        }
        Expr::List(l) => {
            for e in &l.elts {
                if let Expr::StringLiteral(s) = e {
                    let m = s.value.to_str().trim();
                    if !m.is_empty() {
                        out.insert(m.to_string());
                    }
                } else {
                    *dyn_flag = true;
                }
            }
        }
        Expr::Tuple(t) => {
            for e in &t.elts {
                if let Expr::StringLiteral(s) = e {
                    let m = s.value.to_str().trim();
                    if !m.is_empty() {
                        out.insert(m.to_string());
                    }
                } else {
                    *dyn_flag = true;
                }
            }
        }
        _ => *dyn_flag = true,
    }
}

fn has_dynamic_fixture_decorator(f: &StmtFunctionDef) -> bool {
    for dec in &f.decorator_list {
        if let Expr::Call(call) = &dec.expression
            && callee_tail(&call.func) == Some("fixture")
        {
            if let Some(pos0) = call.arguments.args.first()
                && !matches!(pos0, Expr::StringLiteral(_))
            {
                return true;
            }
            if let Some(pos2) = call.arguments.args.get(2)
                && !matches!(pos2, Expr::BooleanLiteral(_))
            {
                return true;
            }
            if let Some(pos4) = call.arguments.args.get(4)
                && !matches!(pos4, Expr::StringLiteral(_))
            {
                return true;
            }
            for kw in &call.arguments.keywords {
                match (kw.arg.as_deref(), &kw.value) {
                    (None, _) => return true,
                    (Some("name"), Expr::StringLiteral(_))
                    | (Some("scope"), Expr::StringLiteral(_))
                    | (Some("autouse"), Expr::BooleanLiteral(_)) => {}
                    (Some("name" | "scope" | "autouse"), _) => return true,
                    _ => {}
                }
            }
        }
    }
    false
}

fn scan_class_fixtures(
    cls: &StmtClassDef,
    line_idx: &LineIndex,
    inherited_decs: &[Decorator],
    inherited_usefixtures: &BTreeSet<String>,
    usage: &mut FileFixtureUsage,
) {
    let mut combined = inherited_decs.to_vec();
    combined.extend(cls.decorator_list.iter().cloned());
    let mut class_usefixtures = inherited_usefixtures.clone();
    for stmt in &cls.body {
        match stmt {
            Stmt::Assign(a) => {
                if a.targets
                    .iter()
                    .any(|t| matches!(t, Expr::Name(n) if n.id.as_str() == "pytestmark"))
                {
                    collect_usefixtures_from_expr(&a.value, &mut class_usefixtures);
                }
            }
            Stmt::AnnAssign(a) => {
                if matches!(a.target.as_ref(), Expr::Name(n) if n.id.as_str() == "pytestmark")
                    && let Some(ref v) = a.value
                {
                    collect_usefixtures_from_expr(v, &mut class_usefixtures);
                }
            }
            _ => {}
        }
    }
    let mut saw_test = false;
    for stmt in &cls.body {
        match stmt {
            Stmt::FunctionDef(f) => {
                if let Some(meta) = extract_fixture_def_meta(f, line_idx) {
                    usage.has_dynamic_fixture_def |= has_dynamic_fixture_decorator(f);
                    usage
                        .requested_fixtures
                        .extend(meta.requested_fixtures.iter().cloned());
                    usage.has_dynamic_getfixturevalue |= meta.has_dynamic_getfixturevalue;
                    usage.fixture_defs.push(meta);
                } else if f.name.as_str().starts_with("test") {
                    saw_test = true;
                    collect_fn_fixture_requests(
                        f,
                        true,
                        &combined,
                        &mut usage.requested_fixtures,
                        &mut usage.has_dynamic_getfixturevalue,
                    );
                }
            }
            Stmt::ClassDef(inner) => {
                scan_class_fixtures(inner, line_idx, &combined, &class_usefixtures, usage);
            }
            _ => {}
        }
    }
    if saw_test || !class_usefixtures.is_empty() {
        usage.requested_fixtures.extend(class_usefixtures);
    }
}

pub fn extract_file_fixture_usage(parsed: &ParsedModule, line_idx: &LineIndex) -> FileFixtureUsage {
    let mut usage = FileFixtureUsage::default();
    for stmt in parsed.suite() {
        match stmt {
            Stmt::Assign(a) => {
                for t in &a.targets {
                    if let Expr::Name(n) = t {
                        if n.id.as_str() == "pytestmark" {
                            collect_usefixtures_from_expr(&a.value, &mut usage.module_usefixtures);
                        } else if n.id.as_str() == "pytest_plugins" {
                            collect_pytest_plugins_expr(
                                &a.value,
                                &mut usage.pytest_plugins,
                                &mut usage.has_dynamic_pytest_plugins,
                            );
                        }
                    }
                }
            }
            Stmt::AnnAssign(a) => {
                if let Expr::Name(n) = a.target.as_ref()
                    && let Some(ref v) = a.value
                {
                    if n.id.as_str() == "pytestmark" {
                        collect_usefixtures_from_expr(v, &mut usage.module_usefixtures);
                    } else if n.id.as_str() == "pytest_plugins" {
                        collect_pytest_plugins_expr(
                            v,
                            &mut usage.pytest_plugins,
                            &mut usage.has_dynamic_pytest_plugins,
                        );
                    }
                }
            }
            Stmt::FunctionDef(f) => {
                if f.name.as_str().starts_with("pytest_") {
                    usage.has_pytest_hooks = true;
                }
                if let Some(meta) = extract_fixture_def_meta(f, line_idx) {
                    usage.has_dynamic_fixture_def |= has_dynamic_fixture_decorator(f);
                    usage
                        .requested_fixtures
                        .extend(meta.requested_fixtures.iter().cloned());
                    usage.has_dynamic_getfixturevalue |= meta.has_dynamic_getfixturevalue;
                    usage.fixture_defs.push(meta);
                } else if f.name.as_str().starts_with("test") {
                    collect_fn_fixture_requests(
                        f,
                        false,
                        &[],
                        &mut usage.requested_fixtures,
                        &mut usage.has_dynamic_getfixturevalue,
                    );
                }
            }
            Stmt::ClassDef(cls) => {
                scan_class_fixtures(cls, line_idx, &[], &BTreeSet::new(), &mut usage);
            }
            _ => {}
        }
    }
    usage
        .requested_fixtures
        .extend(usage.module_usefixtures.iter().cloned());
    usage
}

/// Helper to build a deterministic per-fixture hash map for `conftest.py` comparison.
pub fn conftest_fixture_fps(
    parsed: &ParsedModule,
    src: &str,
    line_idx: &LineIndex,
) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for stmt in parsed.suite() {
        if let Stmt::FunctionDef(f) = stmt
            && let Some(meta) = extract_fixture_def_meta(f, line_idx)
        {
            let start = f.range().start().to_usize().min(src.len());
            let end = f.range().end().to_usize().min(src.len());
            let snippet = &src[start..end];
            let fp = blake3::hash(
                format!("{}|{}|{}|{}", meta.name, meta.scope, meta.autouse, snippet).as_bytes(),
            )
            .to_hex()
            .to_string();
            out.insert(meta.name, fp);
        }
    }
    out
}
