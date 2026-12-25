//! What stands at the top level of the module body or of a function body: in no `if`, `try`,
//! `match`, loop, or `with` statement there, in no class body, and after no statement that may
//! return from the body.

use heki_ast::Span;
use heki_ast::raw_ast::{self as ast, Expr, Stmt};

/// The statements of a module at the top level of a body ([`crate::SemanticModel::top_level`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TopLevel {
    /// The imports at the top level of the module body or of a function body, by the spans
    /// [`crate::ModuleImport`] and [`crate::StarImport`] have, sorted.
    imports: Vec<Span>,
    /// The names the statements at the top level of the module body bind.
    names: Vec<String>,
}

impl TopLevel {
    pub(crate) fn of(suite: &[Stmt]) -> Self {
        let mut names = Vec::new();
        (suite.iter()).for_each(|stmt| unconditional_bindings(stmt, &mut names));
        let mut imports = Vec::new();
        note_imports(suite, true, &mut imports);
        imports.sort_unstable_by_key(|span| span.start);
        Self {
            imports,
            names: names.into_iter().map(str::to_owned).collect(),
        }
    }

    /// Whether the import with this span stands at the top level of its body.
    pub fn holds_import(&self, span: Span) -> bool {
        (self
            .imports
            .binary_search_by_key(&span.start, |import| import.start))
        .is_ok()
    }

    /// The names the statements at the top level of the module body bind.
    pub fn names(&self) -> &[String] {
        &self.names
    }
}

/// Add the spans of the imports of `suite` that stand at the top level of the body they are in,
/// `top` telling whether the statements of `suite` do, before any statement that may return from
/// it. Returns whether `suite` may return from the body it is in.
fn note_imports(suite: &[Stmt], mut top: bool, out: &mut Vec<Span>) -> bool {
    let mut returns = false;
    for stmt in suite {
        let leaves = match stmt {
            Stmt::Import(import) if top => {
                out.extend(import.names.iter().map(|alias| Span::from(alias.range)));
                false
            }
            Stmt::ImportFrom(import) if top => {
                out.extend(import.names.iter().map(|alias| match alias.name.as_str() {
                    "*" => Span::from(import.range),
                    _ => Span::from(alias.range),
                }));
                false
            }
            Stmt::Return(_) => true,
            // Nothing after it in the suite runs.
            Stmt::Raise(_) => {
                top = false;
                false
            }
            Stmt::FunctionDef(function) => {
                note_imports(&function.body, true, out);
                false
            }
            Stmt::ClassDef(class) => nested([&*class.body], out),
            Stmt::For(each) => nested([&*each.body, &*each.orelse], out),
            Stmt::While(each) => nested([&*each.body, &*each.orelse], out),
            Stmt::With(with) => nested([&*with.body], out),
            Stmt::If(branch) => {
                let clauses = branch.elif_else_clauses.iter().map(|clause| &*clause.body);
                nested(std::iter::once(&*branch.body).chain(clauses), out)
            }
            Stmt::Match(choice) => nested(choice.cases.iter().map(|case| &*case.body), out),
            Stmt::Try(tried) => {
                let handlers = (tried.handlers.iter())
                    .map(|ast::ExceptHandler::ExceptHandler(handler)| &*handler.body);
                let own = [&*tried.body, &*tried.orelse, &*tried.finalbody];
                nested(own.into_iter().chain(handlers), out)
            }
            _ => false,
        };
        returns |= leaves;
        top &= !leaves;
    }
    returns
}

/// [`note_imports`] of the suites of one statement, which stand at no top level.
fn nested<'s>(suites: impl IntoIterator<Item = &'s [Stmt]>, out: &mut Vec<Span>) -> bool {
    (suites.into_iter()).fold(false, |returns, suite| {
        note_imports(suite, false, out) | returns
    })
}

/// The names a module-body statement always binds when it runs (not those of its nested
/// suites, which may not run).
pub(crate) fn unconditional_bindings<'s>(stmt: &'s Stmt, out: &mut Vec<&'s str>) {
    fn targets<'s>(e: &'s Expr, out: &mut Vec<&'s str>) {
        match e {
            Expr::Name(n) => out.push(n.id.as_str()),
            Expr::Tuple(t) => t.elts.iter().for_each(|e| targets(e, out)),
            Expr::List(l) => l.elts.iter().for_each(|e| targets(e, out)),
            Expr::Starred(st) => targets(&st.value, out),
            _ => {}
        }
    }
    match stmt {
        Stmt::FunctionDef(f) => out.push(f.name.as_str()),
        Stmt::ClassDef(c) => out.push(c.name.as_str()),
        Stmt::Assign(a) => a.targets.iter().for_each(|t| targets(t, out)),
        Stmt::AnnAssign(a) if a.value.is_some() => targets(&a.target, out),
        Stmt::AugAssign(a) => targets(&a.target, out),
        Stmt::TypeAlias(t) => targets(&t.name, out),
        Stmt::Delete(d) => d.targets.iter().for_each(|t| targets(t, out)),
        Stmt::Import(i) => out.extend(i.names.iter().map(|a| {
            a.asname
                .as_ref()
                .map_or_else(|| a.name.split('.').next().unwrap_or(""), |n| n.as_str())
        })),
        Stmt::ImportFrom(i) => out.extend(
            i.names
                .iter()
                .map(|a| a.asname.as_ref().unwrap_or(&a.name).as_str()),
        ),
        _ => {}
    }
}
