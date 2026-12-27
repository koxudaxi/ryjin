//! AST-based branch decision-point discovery and arc evaluation for Python files.

use super::{ExcludeMatcher, LineExcludeTable, default_partial_branch_patterns};
use heki_ast::raw_ast::{ExceptHandler, Expr, Pattern, Stmt};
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
}

fn stmt_body_span(stmts: &[Stmt], line_idx: &LineIndex) -> Option<(u32, u32)> {
    let first = stmts.first()?;
    let last = stmts.last()?;
    let s = line_idx.line(first.range().start().to_u32());
    let e = line_idx.line(last.range().end().to_u32());
    Some((s, e.max(s)))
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
    line_idx: &'a LineIndex,
    exclude_table: &'a LineExcludeTable,
    no_branch_table: &'a LineExcludeTable,
    dead_tc_lines: &'a FxHashSet<u32>,
    out: Vec<DecisionPoint>,
}

impl BranchCtx<'_> {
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

    fn next_stmt_target(&self, rest: &[Stmt], fallback: i32) -> i32 {
        for stmt in rest {
            let start_line = self.line_idx.line(stmt.range().start().to_u32());
            let end_line = self.line_idx.line(stmt.range().end().to_u32());
            match stmt {
                Stmt::If(i) => {
                    let hdr_end = self.hdr_end(i.body.first(), start_line, end_line);
                    if !self.excluded(start_line, hdr_end) {
                        return start_line as i32;
                    }
                    for cl in &i.elif_else_clauses {
                        let cs = self.line_idx.line(cl.range().start().to_u32());
                        let ce = self.line_idx.line(cl.range().end().to_u32());
                        let ch = self.hdr_end(cl.body.first(), cs, ce);
                        if self.excluded(cs, ch) {
                            continue;
                        }
                        if cl.test.is_some() {
                            return cs as i32;
                        }
                        if let Some((es, _)) = stmt_body_span(&cl.body, self.line_idx) {
                            return es as i32;
                        }
                    }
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
                    if !self.excluded(dec, self.hdr_end(f.body.first(), start_line, end_line)) {
                        return dec as i32;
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
                    if !self.excluded(dec, self.hdr_end(c.body.first(), start_line, end_line)) {
                        return dec as i32;
                    }
                }
                Stmt::For(f) => {
                    if !self.excluded(
                        start_line,
                        self.hdr_end(f.body.first(), start_line, end_line),
                    ) {
                        return start_line as i32;
                    }
                }
                Stmt::While(w) => {
                    if !self.excluded(
                        start_line,
                        self.hdr_end(w.body.first(), start_line, end_line),
                    ) {
                        return start_line as i32;
                    }
                }
                Stmt::With(w) => {
                    if !self.excluded(
                        start_line,
                        self.hdr_end(w.body.first(), start_line, end_line),
                    ) {
                        return start_line as i32;
                    }
                }
                Stmt::Try(t) => {
                    if !self.excluded(
                        start_line,
                        self.hdr_end(t.body.first(), start_line, end_line),
                    ) {
                        return start_line as i32;
                    }
                }
                Stmt::Match(m) => {
                    let hdr_end = m
                        .cases
                        .first()
                        .map(|c| {
                            self.line_idx
                                .line(c.range().start().to_u32())
                                .saturating_sub(1)
                        })
                        .unwrap_or(end_line)
                        .max(start_line);
                    if !self.excluded(start_line, hdr_end) {
                        return start_line as i32;
                    }
                }
                _ => {
                    if !self.excluded(start_line, end_line) {
                        return start_line as i32;
                    }
                }
            }
        }
        fallback
    }

    fn clause_false_target(
        &self,
        clause: &heki_ast::raw_ast::ElifElseClause,
    ) -> Option<BranchTarget> {
        let cs = self.line_idx.line(clause.range().start().to_u32());
        let ce = self.line_idx.line(clause.range().end().to_u32());
        let ch = self.hdr_end(clause.body.first(), cs, ce);
        if self.excluded(cs, ch) {
            return None;
        }
        let (fs, fe, exp) = if clause.test.is_some() {
            (cs, ch.max(cs), cs as i32)
        } else if let Some((es, ee)) = stmt_body_span(&clause.body, self.line_idx) {
            (cs.min(es), ee, es as i32)
        } else {
            (cs, ce, cs as i32)
        };
        Some(BranchTarget::InRange {
            start_line: fs,
            end_line: fe,
            expected_line: exp,
        })
    }

    fn push_if(
        &mut self,
        decision_line: u32,
        hdr_end: u32,
        body: &[Stmt],
        next_clause: Option<&heki_ast::raw_ast::ElifElseClause>,
        next_expected: i32,
    ) {
        let Some((bs, be)) = stmt_body_span(body, self.line_idx) else {
            return;
        };
        let mut targets = vec![BranchTarget::InRange {
            start_line: bs,
            end_line: be,
            expected_line: bs as i32,
        }];
        if let Some(cl) = next_clause {
            if let Some(ft) = self.clause_false_target(cl) {
                targets.push(ft);
            }
        } else {
            targets.push(BranchTarget::OutsideRange {
                excl_start: bs,
                excl_end: be,
                expected_line: next_expected,
            });
        }
        if targets.len() >= 2 {
            self.out.push(DecisionPoint {
                decision_line,
                from_start: decision_line,
                from_end: hdr_end,
                targets,
            });
        }
    }

    fn push_loop(
        &mut self,
        start_line: u32,
        hdr_end: u32,
        body: &[Stmt],
        orelse: &[Stmt],
        next_expected: i32,
    ) {
        let Some((bs, be)) = stmt_body_span(body, self.line_idx) else {
            return;
        };
        let exit_target = if let Some((os, oe)) = stmt_body_span(orelse, self.line_idx) {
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
        });
    }

    fn collect(&mut self, stmts: &[Stmt], enclosing_fallthrough: i32) {
        for (idx, stmt) in stmts.iter().enumerate() {
            let start_line = self.line_idx.line(stmt.range().start().to_u32());
            let end_line = self.line_idx.line(stmt.range().end().to_u32());
            let next_expected = self.next_stmt_target(&stmts[idx + 1..], enclosing_fallthrough);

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
                    if !self.excluded(dec, self.hdr_end(f.body.first(), start_line, end_line)) {
                        self.collect(&f.body, -(dec as i32));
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
                    if !self.excluded(dec, self.hdr_end(c.body.first(), start_line, end_line)) {
                        self.collect(&c.body, -(dec as i32));
                    }
                }
                Stmt::If(i) => {
                    let hdr_end = self.hdr_end(i.body.first(), start_line, end_line);
                    if !self.excluded(start_line, hdr_end) {
                        if !self.no_branch(start_line, hdr_end) {
                            self.push_if(
                                start_line,
                                hdr_end,
                                &i.body,
                                i.elif_else_clauses.first(),
                                next_expected,
                            );
                        }
                        self.collect(&i.body, next_expected);
                    }
                    // Still visit non-excluded `elif`/`else` clauses when the leading `if` is excluded.
                    for (ci, cl) in i.elif_else_clauses.iter().enumerate() {
                        let cs = self.line_idx.line(cl.range().start().to_u32());
                        let ce = self.line_idx.line(cl.range().end().to_u32());
                        let ch = self.hdr_end(cl.body.first(), cs, ce);
                        if self.excluded(cs, ch) {
                            continue;
                        }
                        if cl.test.is_some() && !self.no_branch(cs, ch) {
                            self.push_if(
                                cs,
                                ch,
                                &cl.body,
                                i.elif_else_clauses.get(ci + 1),
                                next_expected,
                            );
                        }
                        self.collect(&cl.body, next_expected);
                    }
                }
                Stmt::For(f) => {
                    let hdr_end = self.hdr_end(f.body.first(), start_line, end_line);
                    if !self.excluded(start_line, hdr_end) {
                        if !self.no_branch(start_line, hdr_end) {
                            self.push_loop(start_line, hdr_end, &f.body, &f.orelse, next_expected);
                        }
                        self.collect(&f.body, start_line as i32);
                        self.collect(&f.orelse, next_expected);
                    }
                }
                Stmt::While(w) => {
                    let hdr_end = self.hdr_end(w.body.first(), start_line, end_line);
                    if !self.excluded(start_line, hdr_end) {
                        if !self.no_branch(start_line, hdr_end)
                            && !matches!(&*w.test, Expr::BooleanLiteral(b) if b.value)
                        {
                            self.push_loop(start_line, hdr_end, &w.body, &w.orelse, next_expected);
                        }
                        self.collect(&w.body, start_line as i32);
                        self.collect(&w.orelse, next_expected);
                    }
                }
                Stmt::With(w) => {
                    if !self.excluded(
                        start_line,
                        self.hdr_end(w.body.first(), start_line, end_line),
                    ) {
                        self.collect(&w.body, next_expected);
                    }
                }
                Stmt::Try(t) => {
                    if self.excluded(
                        start_line,
                        self.hdr_end(t.body.first(), start_line, end_line),
                    ) {
                        continue;
                    }
                    let final_tgt = self.next_stmt_target(&t.finalbody, next_expected);
                    let body_tgt = self.next_stmt_target(&t.orelse, final_tgt);
                    self.collect(&t.body, body_tgt);
                    for h in &t.handlers {
                        let ExceptHandler::ExceptHandler(eh) = h;
                        let hs = self.line_idx.line(eh.range().start().to_u32());
                        let he = self.line_idx.line(eh.range().end().to_u32());
                        if !self.excluded(hs, self.hdr_end(eh.body.first(), hs, he)) {
                            self.collect(&eh.body, final_tgt);
                        }
                    }
                    self.collect(&t.orelse, final_tgt);
                    self.collect(&t.finalbody, next_expected);
                }
                Stmt::Match(m) => {
                    let hdr_end = m
                        .cases
                        .first()
                        .map(|c| {
                            self.line_idx
                                .line(c.range().start().to_u32())
                                .saturating_sub(1)
                        })
                        .unwrap_or(end_line)
                        .max(start_line);
                    if self.excluded(start_line, hdr_end) {
                        continue;
                    }
                    let skip_match_br = self.no_branch(start_line, hdr_end);
                    for (ci, case) in m.cases.iter().enumerate() {
                        let cs = self.line_idx.line(case.range().start().to_u32());
                        let ce = self.line_idx.line(case.range().end().to_u32());
                        let ch = self.hdr_end(case.body.first(), cs, ce);
                        if self.excluded(cs, ch) {
                            continue;
                        }
                        if !skip_match_br
                            && !self.no_branch(cs, ch)
                            && !is_irrefutable_match_case(case)
                            && let Some((bs, be)) = stmt_body_span(&case.body, self.line_idx)
                        {
                            let mut targets = vec![BranchTarget::InRange {
                                start_line: bs,
                                end_line: be,
                                expected_line: bs as i32,
                            }];
                            if let Some(next_case) = m.cases.get(ci + 1) {
                                let ncs = self.line_idx.line(next_case.range().start().to_u32());
                                let nce = self.line_idx.line(next_case.range().end().to_u32());
                                let nch = self.hdr_end(next_case.body.first(), ncs, nce);
                                if !self.excluded(ncs, nch) {
                                    let end = if is_irrefutable_match_case(next_case) {
                                        stmt_body_span(&next_case.body, self.line_idx)
                                            .map_or(nce, |(_, nbe)| nbe.max(nch))
                                    } else {
                                        nch.max(ncs)
                                    };
                                    targets.push(BranchTarget::InRange {
                                        start_line: ncs,
                                        end_line: end,
                                        expected_line: ncs as i32,
                                    });
                                }
                            } else {
                                targets.push(BranchTarget::OutsideRange {
                                    excl_start: bs,
                                    excl_end: be,
                                    expected_line: next_expected,
                                });
                            }
                            if targets.len() >= 2 {
                                self.out.push(DecisionPoint {
                                    decision_line: cs,
                                    from_start: cs,
                                    from_end: ch,
                                    targets,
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
pub fn evaluate_file_branches_with_tables(
    rel_path: String,
    stmts: &[Stmt],
    line_idx: &LineIndex,
    exclude_table: &LineExcludeTable,
    no_branch_table: &LineExcludeTable,
    dead_tc_lines: &FxHashSet<u32>,
    observed_arcs: &[(u32, i32)],
) -> FileBranchCoverage {
    let mut ctx = BranchCtx {
        line_idx,
        exclude_table,
        no_branch_table,
        dead_tc_lines,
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
                covered_branches += 1;
                executed_branches.push((pt.decision_line, expected));
            } else {
                missing_branches.push((pt.decision_line, expected));
            }
        }
        if pt_covered > 0 && pt_covered < pt_total {
            partial_branches += 1;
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
