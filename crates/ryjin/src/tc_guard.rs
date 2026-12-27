//! Soundness check proving top-level `TYPE_CHECKING` guards cannot be mutated or shadowed.

use heki_ast::Ranged;
use heki_ast::raw_ast::visitor::{self, Visitor};
use heki_ast::raw_ast::{Expr, Stmt};
use rustc_hash::FxHashSet;

pub(super) fn is_type_checking_guard_proven_dead(stmts: &[Stmt]) -> bool {
    let mut tc_names: FxHashSet<String> = FxHashSet::default();
    let mut typing_mods: FxHashSet<String> = FxHashSet::default();
    let mut allowed_ranges: FxHashSet<(u32, u32)> = FxHashSet::default();
    for stmt in stmts {
        let span = (stmt.range().start().to_u32(), stmt.range().end().to_u32());
        match stmt {
            Stmt::Import(im) => {
                for a in &im.names {
                    if matches!(a.name.as_str(), "typing" | "typing_extensions") {
                        let bound = a.asname.as_ref().unwrap_or(&a.name).to_string();
                        if !typing_mods.insert(bound) {
                            return false;
                        }
                        allowed_ranges.insert(span);
                    }
                }
            }
            Stmt::ImportFrom(im)
                if im.level == 0
                    && matches!(im.module.as_deref(), Some("typing" | "typing_extensions")) =>
            {
                for a in &im.names {
                    if a.name.as_str() == "TYPE_CHECKING" {
                        let bound = a.asname.as_ref().unwrap_or(&a.name).to_string();
                        if !tc_names.insert(bound) {
                            return false;
                        }
                        allowed_ranges.insert(span);
                    }
                }
            }
            _ => {}
        }
    }
    if tc_names.is_empty() && typing_mods.is_empty() {
        return false;
    }
    struct MutationCheck {
        tc_names: FxHashSet<String>,
        typing_mods: FxHashSet<String>,
        allowed_ranges: FxHashSet<(u32, u32)>,
        invalid: bool,
    }
    impl MutationCheck {
        fn check_target(&mut self, expr: &Expr) {
            match expr {
                Expr::Name(n)
                    if self.tc_names.contains(n.id.as_str())
                        || self.typing_mods.contains(n.id.as_str()) =>
                {
                    self.invalid = true;
                }
                Expr::Attribute(a)
                    if a.attr.as_str() == "TYPE_CHECKING"
                        && matches!(a.value.as_ref(), Expr::Name(n) if self.typing_mods.contains(n.id.as_str())) =>
                {
                    self.invalid = true;
                }
                Expr::Tuple(t) => t.elts.iter().for_each(|e| self.check_target(e)),
                Expr::List(l) => l.elts.iter().for_each(|e| self.check_target(e)),
                Expr::Starred(s) => self.check_target(&s.value),
                _ => {}
            }
        }
    }
    impl<'a> Visitor<'a> for MutationCheck {
        fn visit_stmt(&mut self, stmt: &'a Stmt) {
            if self.invalid {
                return;
            }
            let span = (stmt.range().start().to_u32(), stmt.range().end().to_u32());
            match stmt {
                Stmt::Import(im) if !self.allowed_ranges.contains(&span) => {
                    for a in &im.names {
                        let b = a
                            .asname
                            .as_ref()
                            .map(|n| n.as_str())
                            .unwrap_or_else(|| a.name.split('.').next().unwrap_or(""));
                        if self.tc_names.contains(b) || self.typing_mods.contains(b) {
                            self.invalid = true;
                        }
                    }
                }
                Stmt::ImportFrom(im) if !self.allowed_ranges.contains(&span) => {
                    for a in &im.names {
                        let b = a.asname.as_ref().unwrap_or(&a.name).as_str();
                        if b == "*" || self.tc_names.contains(b) || self.typing_mods.contains(b) {
                            self.invalid = true;
                        }
                    }
                }
                Stmt::FunctionDef(f)
                    if self.tc_names.contains(f.name.as_str())
                        || self.typing_mods.contains(f.name.as_str()) =>
                {
                    self.invalid = true;
                }
                Stmt::ClassDef(c)
                    if self.tc_names.contains(c.name.as_str())
                        || self.typing_mods.contains(c.name.as_str()) =>
                {
                    self.invalid = true;
                }
                Stmt::Assign(a) => a.targets.iter().for_each(|t| self.check_target(t)),
                Stmt::AnnAssign(a) if a.value.is_some() => self.check_target(&a.target),
                Stmt::AugAssign(a) => self.check_target(&a.target),
                Stmt::Delete(d) => d.targets.iter().for_each(|t| self.check_target(t)),
                Stmt::For(f) => self.check_target(&f.target),
                Stmt::With(w) => {
                    for item in &w.items {
                        if let Some(ref ov) = item.optional_vars {
                            self.check_target(ov);
                        }
                    }
                }
                _ => {}
            }
            if !self.invalid {
                visitor::walk_stmt(self, stmt);
            }
        }
        fn visit_expr(&mut self, expr: &'a Expr) {
            if self.invalid {
                return;
            }
            match expr {
                Expr::Attribute(a)
                    if matches!(a.value.as_ref(), Expr::Name(n) if self.typing_mods.contains(n.id.as_str())) =>
                {
                    return;
                }
                Expr::Name(n) if self.typing_mods.contains(n.id.as_str()) => {
                    self.invalid = true;
                    return;
                }
                Expr::Named(n) => self.check_target(&n.target),
                Expr::Call(c)
                    if matches!(
                        c.func.as_ref(),
                        Expr::Name(n) if matches!(n.id.as_str(), "setattr" | "delattr")
                    ) && c.arguments.args.first().is_some_and(|arg| {
                        matches!(arg, Expr::Name(n) if self.typing_mods.contains(n.id.as_str()))
                    }) =>
                {
                    self.invalid = true;
                }
                _ => {}
            }
            if !self.invalid {
                visitor::walk_expr(self, expr);
            }
        }
    }
    let mut chk = MutationCheck {
        tc_names,
        typing_mods,
        allowed_ranges,
        invalid: false,
    };
    for s in stmts {
        chk.visit_stmt(s);
        if chk.invalid {
            return false;
        }
    }
    true
}
