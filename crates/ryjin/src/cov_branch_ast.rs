//! AST-based branch decision-point discovery and arc evaluation for Python files.

use super::{ExcludeMatcher, LineExcludeTable, default_partial_branch_patterns};
use heki_ast::raw_ast::{ExceptHandler, Expr, Number, Pattern, Stmt, UnaryOp};
use heki_ast::{LineIndex, Ranged};
use rustc_hash::FxHashSet;
use serde::Serialize;
use std::borrow::Cow;

#[derive(Debug, Clone, Serialize)]
pub struct FileBranchCoverage {
    pub rel_path: String,
    pub total_branches: usize,
    pub covered_branches: usize,
    pub partial_branches: usize,
    pub executed_branches: Vec<(u32, i32)>,
    pub missing_branches: Vec<(u32, i32)>,
}

enum BranchTarget {
    InRange {
        start_line: u32,
        end_line: u32,
        expected_line: i32,
    },
    OutsideRange {
        excl_start: u32,
        excl_end: u32,
        expected_line: i32,
    },
}

struct DecisionPoint {
    decision_line: u32,
    from_start: u32,
    from_end: u32,
    targets: Vec<BranchTarget>,
    excused: bool,
}

fn is_constant_bool(expr: &Expr) -> Option<bool> {
    match expr {
        Expr::BooleanLiteral(b) => Some(b.value),
        Expr::NumberLiteral(n) => match &n.value {
            Number::Int(i) => i.as_u64().map(|v| v != 0),
            _ => None,
        },
        Expr::UnaryOp(u) if u.op == UnaryOp::Not => is_constant_bool(&u.operand).map(|b| !b),
        _ => None,
    }
}

fn is_irrefutable_pattern(pattern: &Pattern) -> bool {
    match pattern {
        Pattern::MatchAs(p) => match &p.pattern {
            None => true,
            Some(inner) => is_irrefutable_pattern(inner),
        },
        Pattern::MatchOr(p) => p.patterns.iter().any(is_irrefutable_pattern),
        _ => false,
    }
}

fn is_irrefutable_match_case(case: &heki_ast::raw_ast::MatchCase) -> bool {
    case.guard.is_none() && is_irrefutable_pattern(&case.pattern)
}

struct BranchCtx<'a> {
    parsed: Option<&'a heki_ast::ParsedModule>,
    line_idx: &'a LineIndex,
    exclude_table: &'a LineExcludeTable,
    no_branch_table: &'a LineExcludeTable,
    dead_tc_lines: &'a FxHashSet<u32>,
    parenthesized_ann_elided: bool,
    in_function: bool,
    out: Vec<DecisionPoint>,
}

impl BranchCtx<'_> {
    fn emits_no_bytecode(&self, stmt: &Stmt) -> bool {
        match stmt {
            Stmt::Global(_) | Stmt::Nonlocal(_) => true,
            Stmt::AnnAssign(ann) => {
                ann.value.is_none()
                    && ann.target.is_name_expr()
                    && (self.in_function || (!ann.simple && self.parenthesized_ann_elided))
            }
            _ => false,
        }
    }

    fn body_span(&self, stmts: &[Stmt]) -> Option<(u32, u32)> {
        let first = stmts.iter().find(|s| !self.emits_no_bytecode(s))?;
        let last = stmts.iter().rev().find(|s| !self.emits_no_bytecode(s))?;
        let s = self.line_idx.line(first.range().start().to_u32());
        let end_off = last
            .range()
            .end()
            .to_u32()
            .saturating_sub(1)
            .max(last.range().start().to_u32());
        let e = self.line_idx.line(end_off);
        Some((s, e.max(s)))
    }

    fn excluded(&self, s: u32, e: u32) -> bool {
        (!self.dead_tc_lines.is_empty() && (s..=e).all(|ln| self.dead_tc_lines.contains(&ln)))
            || self.exclude_table.is_range_excluded(s, e)
    }

    fn no_branch(&self, s: u32, e: u32) -> bool {
        self.no_branch_table.is_range_excluded(s, e)
    }

    fn hdr_end(&self, first: Option<&Stmt>, start: u32, end: u32) -> u32 {
        first
            .map(|b| {
                self.line_idx
                    .line(b.range().start().to_u32())
                    .saturating_sub(1)
            })
            .unwrap_or(end)
            .max(start)
    }

    fn node_hdr_lines<'n>(
        &self,
        node: impl Into<heki_ast::raw_ast::AnyNodeRef<'n>>,
        first_body: Option<&Stmt>,
        start: u32,
        end: u32,
    ) -> (u32, u32) {
        if let Some(p) = self.parsed
            && let Some((hs, he)) = p.clause_header_lines(node, self.line_idx)
        {
            return (hs, he.max(hs));
        }
        (start, self.hdr_end(first_body, start, end))
    }

    fn else_hdr_excluded(&self, stmt: &Stmt) -> bool {
        self.parsed
            .and_then(|p| p.else_header_lines(stmt, self.line_idx))
            .is_some_and(|(es, ee)| self.excluded(es, ee))
    }

    fn stmt_entry_target(&self, stmt: &Stmt) -> Option<i32> {
        if self.emits_no_bytecode(stmt) {
            return None;
        }
        let start_line = self.line_idx.line(stmt.range().start().to_u32());
        let end_line = self.line_idx.line(stmt.range().end().to_u32());
        match stmt {
            Stmt::If(i) => {
                let (hs, hdr_end) = self.node_hdr_lines(stmt, i.body.first(), start_line, end_line);
                if !self.excluded(hs, hdr_end) {
                    return Some(start_line as i32);
                }
                for cl in &i.elif_else_clauses {
                    let cs = self.line_idx.line(cl.range().start().to_u32());
                    let ce = self.line_idx.line(cl.range().end().to_u32());
                    let (_, ch) = self.node_hdr_lines(cl, cl.body.first(), cs, ce);
                    if self.excluded(cs, ch) {
                        continue;
                    }
                    if cl.test.is_some() {
                        return Some(cs as i32);
                    }
                    if let Some((es, _)) = self.body_span(&cl.body) {
                        return Some(es as i32);
                    }
                }
                None
            }
            Stmt::FunctionDef(f) => {
                let dec = f
                    .decorator_list
                    .first()
                    .map(|d| {
                        self.line_idx
                            .line(d.range().start().to_u32())
                            .min(start_line)
                    })
                    .unwrap_or(start_line);
                let (_, he) = self.node_hdr_lines(stmt, f.body.first(), start_line, end_line);
                (!self.excluded(dec, he)).then_some(dec as i32)
            }
            Stmt::ClassDef(c) => {
                let dec = c
                    .decorator_list
                    .first()
                    .map(|d| {
                        self.line_idx
                            .line(d.range().start().to_u32())
                            .min(start_line)
                    })
                    .unwrap_or(start_line);
                let (_, he) = self.node_hdr_lines(stmt, c.body.first(), start_line, end_line);
                (!self.excluded(dec, he)).then_some(dec as i32)
            }
            Stmt::For(f) => {
                let (hs, he) = self.node_hdr_lines(stmt, f.body.first(), start_line, end_line);
                (!self.excluded(hs, he)).then_some(start_line as i32)
            }
            Stmt::While(w) => {
                let (hs, he) = self.node_hdr_lines(stmt, w.body.first(), start_line, end_line);
                (!self.excluded(hs, he)).then_some(start_line as i32)
            }
            Stmt::With(w) => {
                let (hs, he) = self.node_hdr_lines(stmt, w.body.first(), start_line, end_line);
                (!self.excluded(hs, he)).then_some(start_line as i32)
            }
            Stmt::Try(t) => {
                let (hs, he) = self.node_hdr_lines(stmt, t.body.first(), start_line, end_line);
                (!self.excluded(hs, he)).then_some(start_line as i32)
            }
            Stmt::Match(m) => {
                let hdr_end = if let Some(p) = self.parsed
                    && let Some((_, he)) = p.clause_header_lines(stmt, self.line_idx)
                {
                    he.max(start_line)
                } else {
                    m.cases
                        .first()
                        .map(|c| {
                            self.line_idx
                                .line(c.range().start().to_u32())
                                .saturating_sub(1)
                        })
                        .unwrap_or(end_line)
                        .max(start_line)
                };
                (!self.excluded(start_line, hdr_end)).then_some(start_line as i32)
            }
            _ => (!self.excluded(start_line, end_line)).then_some(start_line as i32),
        }
    }

    fn first_suite_target(&self, stmts: &[Stmt], fallback: i32) -> i32 {
        stmts
            .iter()
            .find_map(|stmt| self.stmt_entry_target(stmt))
            .unwrap_or(fallback)
    }

    fn suite_next_targets(&self, stmts: &[Stmt], fallback: i32) -> Vec<i32> {
        let needs_targets = stmts.iter().any(|s| {
            matches!(
                s,
                Stmt::If(_)
                    | Stmt::For(_)
                    | Stmt::While(_)
                    | Stmt::With(_)
                    | Stmt::Try(_)
                    | Stmt::Match(_)
            )
        });
        if !needs_targets {
            return Vec::new();
        }
        let mut out = vec![fallback; stmts.len()];
        let mut running = fallback;
        for idx in (0..stmts.len()).rev() {
            out[idx] = running;
            if let Some(entry) = self.stmt_entry_target(&stmts[idx]) {
                running = entry;
            }
        }
        out
    }

    fn clause_false_target(
        &self,
        clause: &heki_ast::raw_ast::ElifElseClause,
    ) -> Option<Option<BranchTarget>> {
        let cs = self.line_idx.line(clause.range().start().to_u32());
        let ce = self.line_idx.line(clause.range().end().to_u32());
        let (_, ch) = self.node_hdr_lines(clause, clause.body.first(), cs, ce);
        if self.excluded(cs, ch) {
            return None;
        }
        let target = if clause.test.is_some() {
            BranchTarget::InRange {
                start_line: cs,
                end_line: ch.max(cs),
                expected_line: cs as i32,
            }
        } else if let Some((es, ee)) = self.body_span(&clause.body) {
            BranchTarget::InRange {
                start_line: cs.min(es),
                end_line: ee,
                expected_line: es as i32,
            }
        } else {
            return Some(None);
        };
        Some(Some(target))
    }

    fn push_if(
        &mut self,
        decision_line: u32,
        hdr_end: u32,
        body: &[Stmt],
        next_clause: Option<&heki_ast::raw_ast::ElifElseClause>,
        next_expected: i32,
        excused: bool,
    ) {
        let false_tgt = match next_clause {
            Some(cl) => match self.clause_false_target(cl) {
                Some(ft) => ft,
                None => return,
            },
            None => None,
        };
        let targets = match (self.body_span(body), false_tgt) {
            (Some((bs, be)), Some(ft)) => vec![
                BranchTarget::InRange {
                    start_line: bs,
                    end_line: be,
                    expected_line: bs as i32,
                },
                ft,
            ],
            (Some((bs, be)), None) => vec![
                BranchTarget::InRange {
                    start_line: bs,
                    end_line: be,
                    expected_line: bs as i32,
                },
                BranchTarget::OutsideRange {
                    excl_start: bs,
                    excl_end: be,
                    expected_line: next_expected,
                },
            ],
            (
                None,
                Some(
                    ft @ BranchTarget::InRange {
                        start_line: fs,
                        end_line: fe,
                        expected_line: fexp,
                    },
                ),
            ) if fexp != next_expected => vec![
                BranchTarget::OutsideRange {
                    excl_start: fs,
                    excl_end: fe,
                    expected_line: next_expected,
                },
                ft,
            ],
            _ => return,
        };
        self.out.push(DecisionPoint {
            decision_line,
            from_start: decision_line,
            from_end: hdr_end,
            targets,
            excused,
        });
    }

    fn push_loop(
        &mut self,
        start_line: u32,
        hdr_end: u32,
        body: &[Stmt],
        orelse: &[Stmt],
        next_expected: i32,
        excused: bool,
    ) {
        let Some((bs, be)) = self.body_span(body) else {
            return;
        };
        let exit_target = if let Some((os, oe)) = self.body_span(orelse) {
            BranchTarget::InRange {
                start_line: os,
                end_line: oe,
                expected_line: os as i32,
            }
        } else {
            BranchTarget::OutsideRange {
                excl_start: bs,
                excl_end: be,
                expected_line: next_expected,
            }
        };
        self.out.push(DecisionPoint {
            decision_line: start_line,
            from_start: start_line,
            from_end: hdr_end,
            targets: vec![
                BranchTarget::InRange {
                    start_line: bs,
                    end_line: be,
                    expected_line: bs as i32,
                },
                exit_target,
            ],
            excused,
        });
    }

    fn collect(&mut self, stmts: &[Stmt], enclosing_fallthrough: i32) {
        let next_targets = self.suite_next_targets(stmts, enclosing_fallthrough);
        for (idx, stmt) in stmts.iter().enumerate() {
            if self.emits_no_bytecode(stmt) {
                continue;
            }
            let start_line = self.line_idx.line(stmt.range().start().to_u32());
            let end_line = self.line_idx.line(stmt.range().end().to_u32());
            let next_expected = next_targets
                .get(idx)
                .copied()
                .unwrap_or(enclosing_fallthrough);

            match stmt {
                Stmt::FunctionDef(f) => {
                    let dec = f
                        .decorator_list
                        .first()
                        .map(|d| {
                            self.line_idx
                                .line(d.range().start().to_u32())
                                .min(start_line)
                        })
                        .unwrap_or(start_line);
                    let (_, he) = self.node_hdr_lines(stmt, f.body.first(), start_line, end_line);
                    if !self.excluded(dec, he) {
                        let prev_in_fn = self.in_function;
                        self.in_function = true;
                        self.collect(&f.body, -(dec as i32));
                        self.in_function = prev_in_fn;
                    }
                }
                Stmt::ClassDef(c) => {
                    let dec = c
                        .decorator_list
                        .first()
                        .map(|d| {
                            self.line_idx
                                .line(d.range().start().to_u32())
                                .min(start_line)
                        })
                        .unwrap_or(start_line);
                    let (_, he) = self.node_hdr_lines(stmt, c.body.first(), start_line, end_line);
                    if !self.excluded(dec, he) {
                        let prev_in_fn = self.in_function;
                        self.in_function = false;
                        self.collect(&c.body, -(dec as i32));
                        self.in_function = prev_in_fn;
                    }
                }
                Stmt::If(i) => {
                    let (_, hdr_end) =
                        self.node_hdr_lines(stmt, i.body.first(), start_line, end_line);
                    let const_test = is_constant_bool(&i.test);
                    if !self.excluded(start_line, hdr_end) {
                        if const_test.is_none() {
                            self.push_if(
                                start_line,
                                hdr_end,
                                &i.body,
                                i.elif_else_clauses.first(),
                                next_expected,
                                self.no_branch(start_line, hdr_end),
                            );
                        }
                        if const_test != Some(false) {
                            self.collect(&i.body, next_expected);
                        }
                    }
                    // Still visit non-excluded `elif`/`else` clauses when the leading `if` is excluded.
                    for (ci, cl) in i.elif_else_clauses.iter().enumerate() {
                        let cs = self.line_idx.line(cl.range().start().to_u32());
                        let ce = self.line_idx.line(cl.range().end().to_u32());
                        let (_, ch) = self.node_hdr_lines(cl, cl.body.first(), cs, ce);
                        if self.excluded(cs, ch) {
                            continue;
                        }
                        let cl_const = cl.test.as_ref().and_then(is_constant_bool);
                        if cl.test.is_some() && cl_const.is_none() {
                            self.push_if(
                                cs,
                                ch,
                                &cl.body,
                                i.elif_else_clauses.get(ci + 1),
                                next_expected,
                                self.no_branch(cs, ch),
                            );
                        }
                        if cl_const != Some(false) {
                            self.collect(&cl.body, next_expected);
                        }
                    }
                }
                Stmt::For(f) => {
                    let (_, hdr_end) =
                        self.node_hdr_lines(stmt, f.body.first(), start_line, end_line);
                    if !self.excluded(start_line, hdr_end) {
                        let else_excl = self.else_hdr_excluded(stmt);
                        let orelse = if else_excl { &[][..] } else { &f.orelse };
                        self.push_loop(
                            start_line,
                            hdr_end,
                            &f.body,
                            orelse,
                            next_expected,
                            self.no_branch(start_line, hdr_end),
                        );
                        self.collect(&f.body, start_line as i32);
                        if !else_excl {
                            self.collect(&f.orelse, next_expected);
                        }
                    }
                }
                Stmt::While(w) => {
                    let (_, hdr_end) =
                        self.node_hdr_lines(stmt, w.body.first(), start_line, end_line);
                    if !self.excluded(start_line, hdr_end) {
                        let else_excl = self.else_hdr_excluded(stmt);
                        let orelse = if else_excl { &[][..] } else { &w.orelse };
                        let const_test = is_constant_bool(&w.test);
                        if const_test.is_none() {
                            self.push_loop(
                                start_line,
                                hdr_end,
                                &w.body,
                                orelse,
                                next_expected,
                                self.no_branch(start_line, hdr_end),
                            );
                        }
                        if const_test != Some(false) {
                            self.collect(&w.body, start_line as i32);
                        }
                        if !else_excl {
                            self.collect(&w.orelse, next_expected);
                        }
                    }
                }
                Stmt::With(w) => {
                    let (_, he) = self.node_hdr_lines(stmt, w.body.first(), start_line, end_line);
                    if !self.excluded(start_line, he) {
                        self.collect(&w.body, next_expected);
                    }
                }
                Stmt::Try(t) => {
                    let (_, he) = self.node_hdr_lines(stmt, t.body.first(), start_line, end_line);
                    if self.excluded(start_line, he) {
                        continue;
                    }
                    let final_excl = self
                        .parsed
                        .and_then(|p| p.finally_header_lines(stmt, self.line_idx))
                        .is_some_and(|(fs, fe)| self.excluded(fs, fe));
                    let else_excl = self.else_hdr_excluded(stmt);
                    let final_tgt = if final_excl {
                        next_expected
                    } else {
                        self.first_suite_target(&t.finalbody, next_expected)
                    };
                    let body_tgt = if else_excl {
                        final_tgt
                    } else {
                        self.first_suite_target(&t.orelse, final_tgt)
                    };
                    self.collect(&t.body, body_tgt);
                    for h in &t.handlers {
                        let ExceptHandler::ExceptHandler(eh) = h;
                        let hs = self.line_idx.line(eh.range().start().to_u32());
                        let he = self.line_idx.line(eh.range().end().to_u32());
                        let (_, h_end) = self.node_hdr_lines(h, eh.body.first(), hs, he);
                        if !self.excluded(hs, h_end) {
                            self.collect(&eh.body, final_tgt);
                        }
                    }
                    if !else_excl {
                        self.collect(&t.orelse, final_tgt);
                    }
                    if !final_excl {
                        self.collect(&t.finalbody, next_expected);
                    }
                }
                Stmt::Match(m) => {
                    let hdr_end = if let Some(p) = self.parsed
                        && let Some((_, he)) = p.clause_header_lines(stmt, self.line_idx)
                    {
                        he.max(start_line)
                    } else {
                        m.cases
                            .first()
                            .map(|c| {
                                self.line_idx
                                    .line(c.range().start().to_u32())
                                    .saturating_sub(1)
                            })
                            .unwrap_or(end_line)
                            .max(start_line)
                    };
                    if self.excluded(start_line, hdr_end) {
                        continue;
                    }
                    let skip_match_br = self.no_branch(start_line, hdr_end);
                    for (ci, case) in m.cases.iter().enumerate() {
                        let cs = self.line_idx.line(case.range().start().to_u32());
                        let ce = self.line_idx.line(case.range().end().to_u32());
                        let (_, ch) = self.node_hdr_lines(case, case.body.first(), cs, ce);
                        if self.excluded(cs, ch) {
                            continue;
                        }
                        if !is_irrefutable_match_case(case) {
                            let excused = skip_match_br || self.no_branch(cs, ch);
                            let mut next_excluded = false;
                            let next_case_tgt = if let Some(next_case) = m.cases.get(ci + 1) {
                                let ncs = self.line_idx.line(next_case.range().start().to_u32());
                                let nce = self.line_idx.line(next_case.range().end().to_u32());
                                let (_, nch) = self.node_hdr_lines(
                                    next_case,
                                    next_case.body.first(),
                                    ncs,
                                    nce,
                                );
                                if self.excluded(ncs, nch) {
                                    next_excluded = true;
                                    None
                                } else {
                                    let end = if is_irrefutable_match_case(next_case) {
                                        self.body_span(&next_case.body)
                                            .map_or(nce.max(nch), |(_, nbe)| nbe.max(nch))
                                    } else {
                                        nch.max(ncs)
                                    };
                                    Some(BranchTarget::InRange {
                                        start_line: ncs,
                                        end_line: end,
                                        expected_line: ncs as i32,
                                    })
                                }
                            } else {
                                None
                            };
                            let targets = if next_excluded {
                                Vec::new()
                            } else {
                                match (self.body_span(&case.body), next_case_tgt) {
                                    (Some((bs, be)), Some(nt)) => vec![
                                        BranchTarget::InRange {
                                            start_line: bs,
                                            end_line: be,
                                            expected_line: bs as i32,
                                        },
                                        nt,
                                    ],
                                    (Some((bs, be)), None) => vec![
                                        BranchTarget::InRange {
                                            start_line: bs,
                                            end_line: be,
                                            expected_line: bs as i32,
                                        },
                                        BranchTarget::OutsideRange {
                                            excl_start: bs,
                                            excl_end: be,
                                            expected_line: next_expected,
                                        },
                                    ],
                                    (
                                        None,
                                        Some(
                                            nt @ BranchTarget::InRange {
                                                start_line: ns,
                                                end_line: ne,
                                                expected_line: nexp,
                                            },
                                        ),
                                    ) if nexp != next_expected => vec![
                                        BranchTarget::OutsideRange {
                                            excl_start: ns,
                                            excl_end: ne,
                                            expected_line: next_expected,
                                        },
                                        nt,
                                    ],
                                    _ => Vec::new(),
                                }
                            };
                            if targets.len() >= 2 {
                                self.out.push(DecisionPoint {
                                    decision_line: cs,
                                    from_start: cs,
                                    from_end: ch,
                                    targets,
                                    excused,
                                });
                            }
                        }
                        self.collect(&case.body, next_expected);
                    }
                }
                _ => {}
            }
        }
    }
}

pub fn evaluate_file_branches(
    rel_path: String,
    stmts: &[Stmt],
    line_idx: &LineIndex,
    source: &str,
    matcher: &ExcludeMatcher,
    observed_arcs: &[(u32, i32)],
) -> FileBranchCoverage {
    let empty = FxHashSet::default();
    evaluate_file_branches_with_dead_lines(
        rel_path,
        stmts,
        line_idx,
        source,
        matcher,
        &empty,
        observed_arcs,
    )
}

pub fn evaluate_file_branches_with_dead_lines(
    rel_path: String,
    stmts: &[Stmt],
    line_idx: &LineIndex,
    source: &str,
    matcher: &ExcludeMatcher,
    dead_tc_lines: &FxHashSet<u32>,
    observed_arcs: &[(u32, i32)],
) -> FileBranchCoverage {
    let partial = ExcludeMatcher::new(&default_partial_branch_patterns());
    evaluate_file_branches_with_dead_lines_and_partial(
        rel_path,
        stmts,
        line_idx,
        source,
        matcher,
        &partial,
        dead_tc_lines,
        observed_arcs,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn evaluate_file_branches_with_dead_lines_and_partial(
    rel_path: String,
    stmts: &[Stmt],
    line_idx: &LineIndex,
    source: &str,
    matcher: &ExcludeMatcher,
    no_branch_matcher: &ExcludeMatcher,
    dead_tc_lines: &FxHashSet<u32>,
    observed_arcs: &[(u32, i32)],
) -> FileBranchCoverage {
    let exclude_table = LineExcludeTable::build(line_idx, source, matcher);
    let no_branch_table = LineExcludeTable::build(line_idx, source, no_branch_matcher);
    evaluate_file_branches_with_tables(
        rel_path,
        stmts,
        line_idx,
        &exclude_table,
        &no_branch_table,
        dead_tc_lines,
        observed_arcs,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn evaluate_parsed_file_branches_with_tables(
    rel_path: String,
    parsed: &heki_ast::ParsedModule,
    line_idx: &LineIndex,
    exclude_table: &LineExcludeTable,
    no_branch_table: &LineExcludeTable,
    dead_tc_lines: &FxHashSet<u32>,
    parenthesized_ann_elided: bool,
    observed_arcs: &[(u32, i32)],
) -> FileBranchCoverage {
    evaluate_branches_inner(
        rel_path,
        Some(parsed),
        parsed.suite(),
        line_idx,
        exclude_table,
        no_branch_table,
        dead_tc_lines,
        parenthesized_ann_elided,
        observed_arcs,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn evaluate_file_branches_with_tables(
    rel_path: String,
    stmts: &[Stmt],
    line_idx: &LineIndex,
    exclude_table: &LineExcludeTable,
    no_branch_table: &LineExcludeTable,
    dead_tc_lines: &FxHashSet<u32>,
    observed_arcs: &[(u32, i32)],
) -> FileBranchCoverage {
    let parenthesized_ann_elided = crate::coverage::has_future_annotations(stmts);
    evaluate_branches_inner(
        rel_path,
        None,
        stmts,
        line_idx,
        exclude_table,
        no_branch_table,
        dead_tc_lines,
        parenthesized_ann_elided,
        observed_arcs,
    )
}

#[allow(clippy::too_many_arguments)]
fn evaluate_branches_inner(
    rel_path: String,
    parsed: Option<&heki_ast::ParsedModule>,
    stmts: &[Stmt],
    line_idx: &LineIndex,
    exclude_table: &LineExcludeTable,
    no_branch_table: &LineExcludeTable,
    dead_tc_lines: &FxHashSet<u32>,
    parenthesized_ann_elided: bool,
    observed_arcs: &[(u32, i32)],
) -> FileBranchCoverage {
    let mut ctx = BranchCtx {
        parsed,
        line_idx,
        exclude_table,
        no_branch_table,
        dead_tc_lines,
        parenthesized_ann_elided,
        in_function: false,
        out: Vec::new(),
    };
    ctx.collect(stmts, -1);
    let points = ctx.out;

    let sorted_arcs: Cow<'_, [(u32, i32)]> = if observed_arcs.is_sorted() {
        Cow::Borrowed(observed_arcs)
    } else {
        let mut v = observed_arcs.to_vec();
        v.sort_unstable();
        v.dedup();
        Cow::Owned(v)
    };
    let arcs = sorted_arcs.as_ref();

    let mut total_branches = 0usize;
    let mut covered_branches = 0usize;
    let mut partial_branches = 0usize;
    let mut executed_branches = Vec::new();
    let mut missing_branches = Vec::new();

    for pt in points {
        let mut pt_covered = 0usize;
        let pt_total = pt.targets.len();
        total_branches += pt_total;

        let start_idx = arcs.partition_point(|&(from, _)| from < pt.from_start);
        let mut end_idx = start_idx;
        while end_idx < arcs.len() && arcs[end_idx].0 <= pt.from_end {
            end_idx += 1;
        }
        let window = &arcs[start_idx..end_idx];

        for target in &pt.targets {
            let hit = window.iter().any(|&(_, to)| match *target {
                BranchTarget::InRange {
                    start_line,
                    end_line,
                    ..
                } => to >= start_line as i32 && to <= end_line as i32,
                BranchTarget::OutsideRange {
                    excl_start,
                    excl_end,
                    expected_line,
                } => {
                    let inside_header = to >= pt.from_start as i32 && to <= pt.from_end as i32;
                    !inside_header
                        && if expected_line < 0 {
                            if to < 0 {
                                to == expected_line
                                    || (pt.from_start > 1 && (-to) < pt.from_start as i32)
                            } else {
                                to < excl_start as i32 || to > excl_end as i32
                            }
                        } else {
                            to > 0 && (to < excl_start as i32 || to > excl_end as i32)
                        }
                }
            });
            let expected = match *target {
                BranchTarget::InRange { expected_line, .. }
                | BranchTarget::OutsideRange { expected_line, .. } => expected_line,
            };
            if hit {
                pt_covered += 1;
                executed_branches.push((pt.decision_line, expected));
            } else if !pt.excused {
                missing_branches.push((pt.decision_line, expected));
            }
        }
        if pt.excused {
            covered_branches += pt_total;
        } else {
            covered_branches += pt_covered;
            if pt_covered > 0 && pt_covered < pt_total {
                partial_branches += 1;
            }
        }
    }

    executed_branches.sort_unstable();
    executed_branches.dedup();
    missing_branches.sort_unstable();
    missing_branches.dedup();
    FileBranchCoverage {
        rel_path,
        total_branches,
        covered_branches,
        partial_branches,
        executed_branches,
        missing_branches,
    }
}
