//! Coverage line exclusion pattern matching (`exclude_lines` / `exclude_also`)
//! and AST branch decision-point analysis using a linear-time Thompson NFA regex engine.

use heki_ast::raw_ast::{ExceptHandler, Expr, Pattern, Stmt};
use heki_ast::{LineIndex, Ranged};
use rustc_hash::FxHashSet;
use serde::Serialize;

/// Default `coverage.py`-compatible exclusion patterns applied unless replaced by `exclude_lines`.
pub const DEFAULT_EXCLUDE_PATTERNS: &[&str] = &[
    r"(?i)pragma: no\s*cover",
    r"if (?:typing\.|t\.)?TYPE_CHECKING:",
    r"@(?:typing\.|t\.)?overload",
    r"raise NotImplementedError",
    r"^\s*\.\.\.\s*$",
    r#"if __name__ == ['"]__main__['"]:"#,
];

pub fn default_exclude_patterns() -> Vec<String> {
    DEFAULT_EXCLUDE_PATTERNS
        .iter()
        .map(|s| (*s).to_string())
        .collect()
}

#[derive(Debug, Clone)]
pub struct ExcludeMatcher {
    patterns: Vec<CompiledRegex>,
}

impl Default for ExcludeMatcher {
    fn default() -> Self {
        Self::new(&default_exclude_patterns())
    }
}

impl ExcludeMatcher {
    pub fn new(raw_patterns: &[String]) -> Self {
        let mut patterns = Vec::with_capacity(raw_patterns.len());
        for raw in raw_patterns {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(compiled) = CompiledRegex::compile(trimmed) {
                patterns.push(compiled);
            }
        }
        Self { patterns }
    }

    pub fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }

    pub fn is_excluded(&self, line: &str) -> bool {
        self.patterns.iter().any(|re| re.is_match(line))
    }
}

#[derive(Debug, Clone)]
enum CharAtom {
    Lit(char),
    Range(char, char),
    Digit(bool),
    Space(bool),
    Word(bool),
}

impl CharAtom {
    fn matches(&self, ch: char, case_insensitive: bool) -> bool {
        match *self {
            Self::Lit(c) => {
                if case_insensitive {
                    ch.eq_ignore_ascii_case(&c)
                } else {
                    ch == c
                }
            }
            Self::Range(lo, hi) => {
                if case_insensitive {
                    let c = ch.to_ascii_lowercase();
                    c >= lo.to_ascii_lowercase() && c <= hi.to_ascii_lowercase()
                } else {
                    ch >= lo && ch <= hi
                }
            }
            Self::Digit(neg) => ch.is_ascii_digit() != neg,
            Self::Space(neg) => ch.is_whitespace() != neg,
            Self::Word(neg) => (ch.is_ascii_alphanumeric() || ch == '_') != neg,
        }
    }
}

#[derive(Debug, Clone)]
enum CharMatcher {
    Any,
    Atom {
        atom: CharAtom,
        case_insensitive: bool,
    },
    Bracket {
        atoms: Vec<CharAtom>,
        negated: bool,
        case_insensitive: bool,
    },
}

impl CharMatcher {
    fn matches(&self, ch: char) -> bool {
        match self {
            Self::Any => ch != '\n',
            Self::Atom {
                atom,
                case_insensitive,
            } => atom.matches(ch, *case_insensitive),
            Self::Bracket {
                atoms,
                negated,
                case_insensitive,
            } => atoms.iter().any(|a| a.matches(ch, *case_insensitive)) != *negated,
        }
    }
}

#[derive(Debug, Clone)]
enum Ast {
    Empty,
    AnchorStart,
    AnchorEnd,
    WordBoundary(bool),
    Char(CharMatcher),
    Concat(Vec<Ast>),
    Alt(Vec<Ast>),
    Repeat {
        inner: Box<Ast>,
        min: usize,
        max: Option<usize>,
    },
}

struct RegexParser {
    chars: Vec<char>,
    pos: usize,
    case_insensitive: bool,
}

impl RegexParser {
    fn new(pattern: &str) -> Self {
        Self {
            chars: pattern.chars().collect(),
            pos: 0,
            case_insensitive: false,
        }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn next(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += 1;
        Some(ch)
    }

    fn parse_alt(&mut self) -> Option<Ast> {
        let mut branches = vec![self.parse_concat()?];
        while self.peek() == Some('|') {
            self.pos += 1;
            branches.push(self.parse_concat()?);
        }
        if branches.len() == 1 {
            branches.pop()
        } else {
            Some(Ast::Alt(branches))
        }
    }

    fn parse_concat(&mut self) -> Option<Ast> {
        let mut items = Vec::new();
        while let Some(ch) = self.peek() {
            if matches!(ch, ')' | '|') {
                break;
            }
            if let Some(atom) = self.parse_quantified()? {
                items.push(atom);
            }
        }
        match items.len() {
            0 => Some(Ast::Empty),
            1 => items.pop(),
            _ => Some(Ast::Concat(items)),
        }
    }

    fn parse_quantified(&mut self) -> Option<Option<Ast>> {
        let Some(mut node) = self.parse_primary()? else {
            return Some(None);
        };
        while let Some(ch) = self.peek() {
            match ch {
                '*' => {
                    self.pos += 1;
                    if self.peek() == Some('?') {
                        self.pos += 1;
                    }
                    node = Ast::Repeat {
                        inner: Box::new(node),
                        min: 0,
                        max: None,
                    };
                }
                '+' => {
                    self.pos += 1;
                    if self.peek() == Some('?') {
                        self.pos += 1;
                    }
                    node = Ast::Repeat {
                        inner: Box::new(node),
                        min: 1,
                        max: None,
                    };
                }
                '?' => {
                    self.pos += 1;
                    if self.peek() == Some('?') {
                        self.pos += 1;
                    }
                    node = Ast::Repeat {
                        inner: Box::new(node),
                        min: 0,
                        max: Some(1),
                    };
                }
                '{' => {
                    let saved = self.pos;
                    if let Some((min, max)) = self.try_parse_brace_quantifier() {
                        if self.peek() == Some('?') {
                            self.pos += 1;
                        }
                        node = Ast::Repeat {
                            inner: Box::new(node),
                            min,
                            max,
                        };
                    } else {
                        self.pos = saved;
                        break;
                    }
                }
                _ => break,
            }
        }
        Some(Some(node))
    }

    fn try_parse_brace_quantifier(&mut self) -> Option<(usize, Option<usize>)> {
        if self.next()? != '{' {
            return None;
        }
        let min = self.parse_usize()?;
        match self.next()? {
            '}' => Some((min, Some(min))),
            ',' => {
                if self.peek() == Some('}') {
                    self.pos += 1;
                    Some((min, None))
                } else {
                    let max = self.parse_usize()?;
                    if self.next()? == '}' && max >= min {
                        Some((min, Some(max)))
                    } else {
                        None
                    }
                }
            }
            _ => None,
        }
    }

    fn parse_usize(&mut self) -> Option<usize> {
        let start = self.pos;
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.pos += 1;
        }
        if self.pos == start {
            return None;
        }
        let s: String = self.chars[start..self.pos].iter().collect();
        s.parse().ok()
    }

    fn parse_primary(&mut self) -> Option<Option<Ast>> {
        let ch = self.next()?;
        match ch {
            '^' => Some(Some(Ast::AnchorStart)),
            '$' => Some(Some(Ast::AnchorEnd)),
            '.' => Some(Some(Ast::Char(CharMatcher::Any))),
            '(' => self.parse_group(),
            '[' => Some(Some(self.parse_bracket()?)),
            '\\' => Some(Some(self.parse_escape()?)),
            _ => Some(Some(Ast::Char(CharMatcher::Atom {
                atom: CharAtom::Lit(ch),
                case_insensitive: self.case_insensitive,
            }))),
        }
    }

    fn parse_group(&mut self) -> Option<Option<Ast>> {
        let saved_ci = self.case_insensitive;
        if self.peek() == Some('?') {
            self.pos += 1;
            match self.peek() {
                Some(':') => {
                    self.pos += 1;
                }
                Some('P') => {
                    self.pos += 1;
                    if self.peek() == Some('<') {
                        self.pos += 1;
                        while self.peek().is_some_and(|c| c != '>') {
                            self.pos += 1;
                        }
                        if self.next() != Some('>') {
                            return None;
                        }
                    }
                }
                Some('i' | 'm' | 's' | 'a' | '-') => {
                    let mut neg = false;
                    while let Some(fc) = self.peek() {
                        match fc {
                            '-' => {
                                neg = true;
                                self.pos += 1;
                            }
                            'i' => {
                                self.case_insensitive = !neg;
                                self.pos += 1;
                            }
                            'm' | 's' | 'a' | 'u' => {
                                self.pos += 1;
                            }
                            ')' => {
                                self.pos += 1;
                                return Some(None);
                            }
                            ':' => {
                                self.pos += 1;
                                break;
                            }
                            _ => return None,
                        }
                    }
                }
                _ => return None,
            }
        }
        let inner = self.parse_alt()?;
        if self.next() != Some(')') {
            return None;
        }
        self.case_insensitive = saved_ci;
        Some(Some(inner))
    }

    fn parse_escape(&mut self) -> Option<Ast> {
        let esc = self.next()?;
        match esc {
            'b' => Some(Ast::WordBoundary(false)),
            'B' => Some(Ast::WordBoundary(true)),
            'A' => Some(Ast::AnchorStart),
            'Z' | 'z' => Some(Ast::AnchorEnd),
            'd' => Some(Ast::Char(CharMatcher::Atom {
                atom: CharAtom::Digit(false),
                case_insensitive: false,
            })),
            'D' => Some(Ast::Char(CharMatcher::Atom {
                atom: CharAtom::Digit(true),
                case_insensitive: false,
            })),
            's' => Some(Ast::Char(CharMatcher::Atom {
                atom: CharAtom::Space(false),
                case_insensitive: false,
            })),
            'S' => Some(Ast::Char(CharMatcher::Atom {
                atom: CharAtom::Space(true),
                case_insensitive: false,
            })),
            'w' => Some(Ast::Char(CharMatcher::Atom {
                atom: CharAtom::Word(false),
                case_insensitive: false,
            })),
            'W' => Some(Ast::Char(CharMatcher::Atom {
                atom: CharAtom::Word(true),
                case_insensitive: false,
            })),
            't' => Some(Ast::Char(CharMatcher::Atom {
                atom: CharAtom::Lit('\t'),
                case_insensitive: false,
            })),
            'n' => Some(Ast::Char(CharMatcher::Atom {
                atom: CharAtom::Lit('\n'),
                case_insensitive: false,
            })),
            'r' => Some(Ast::Char(CharMatcher::Atom {
                atom: CharAtom::Lit('\r'),
                case_insensitive: false,
            })),
            other => Some(Ast::Char(CharMatcher::Atom {
                atom: CharAtom::Lit(other),
                case_insensitive: self.case_insensitive,
            })),
        }
    }

    fn parse_bracket(&mut self) -> Option<Ast> {
        let negated = if self.peek() == Some('^') {
            self.pos += 1;
            true
        } else {
            false
        };
        let mut atoms = Vec::new();
        let mut first = true;
        while let Some(ch) = self.next() {
            if ch == ']' && !first {
                return Some(Ast::Char(CharMatcher::Bracket {
                    atoms,
                    negated,
                    case_insensitive: self.case_insensitive,
                }));
            }
            first = false;
            let atom = if ch == '\\' {
                match self.next()? {
                    'd' => CharAtom::Digit(false),
                    'D' => CharAtom::Digit(true),
                    's' => CharAtom::Space(false),
                    'S' => CharAtom::Space(true),
                    'w' => CharAtom::Word(false),
                    'W' => CharAtom::Word(true),
                    't' => CharAtom::Lit('\t'),
                    'n' => CharAtom::Lit('\n'),
                    'r' => CharAtom::Lit('\r'),
                    other => CharAtom::Lit(other),
                }
            } else {
                CharAtom::Lit(ch)
            };
            if let CharAtom::Lit(lo) = atom
                && self.peek() == Some('-')
                && self.chars.get(self.pos + 1).is_some_and(|&c| c != ']')
            {
                self.pos += 1;
                let hi_raw = self.next()?;
                let hi = if hi_raw == '\\' { self.next()? } else { hi_raw };
                atoms.push(CharAtom::Range(lo, hi));
            } else {
                atoms.push(atom);
            }
        }
        None
    }
}

#[derive(Debug, Clone)]
enum Inst {
    Char(CharMatcher),
    AnchorStart,
    AnchorEnd,
    WordBoundary(bool),
    Split(usize, usize),
    Jump(usize),
    Match,
}

#[derive(Debug, Clone)]
pub struct CompiledRegex {
    insts: Vec<Inst>,
}

const MAX_REPEAT_UNROLL: usize = 64;

impl CompiledRegex {
    pub fn compile(pattern: &str) -> Option<Self> {
        let mut parser = RegexParser::new(pattern);
        let ast = parser.parse_alt()?;
        if parser.pos != parser.chars.len() {
            return None;
        }
        let mut insts = Vec::new();
        emit_ast(&ast, &mut insts)?;
        insts.push(Inst::Match);
        Some(Self { insts })
    }

    pub fn is_match(&self, text: &str) -> bool {
        let chars: Vec<char> = text.chars().collect();
        let n_insts = self.insts.len();
        let mut curr = Vec::with_capacity(n_insts);
        let mut next = Vec::with_capacity(n_insts);
        let mut seen = vec![0usize; n_insts];
        let mut epoch = 0usize;

        for pos in 0..=chars.len() {
            epoch += 1;
            add_state(&self.insts, 0, &chars, pos, &mut seen, epoch, &mut curr);
            let mut idx = 0;
            while idx < curr.len() {
                let pc = curr[idx];
                idx += 1;
                if matches!(self.insts[pc], Inst::Match) {
                    return true;
                }
                if pos < chars.len()
                    && let Inst::Char(ref matcher) = self.insts[pc]
                    && matcher.matches(chars[pos])
                {
                    next.push(pc + 1);
                }
            }
            curr.clear();
            if pos < chars.len() {
                epoch += 1;
                for &pc in &next {
                    add_state(
                        &self.insts,
                        pc,
                        &chars,
                        pos + 1,
                        &mut seen,
                        epoch,
                        &mut curr,
                    );
                }
                next.clear();
            }
        }
        false
    }
}

fn is_word_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

fn at_word_boundary(chars: &[char], pos: usize) -> bool {
    let left = pos > 0 && is_word_char(chars[pos - 1]);
    let right = pos < chars.len() && is_word_char(chars[pos]);
    left != right
}

fn add_state(
    insts: &[Inst],
    start_pc: usize,
    chars: &[char],
    pos: usize,
    seen: &mut [usize],
    epoch: usize,
    out: &mut Vec<usize>,
) {
    let mut stack = vec![start_pc];
    while let Some(pc) = stack.pop() {
        if pc >= insts.len() || seen[pc] == epoch {
            continue;
        }
        seen[pc] = epoch;
        match insts[pc] {
            Inst::Jump(t) => stack.push(t),
            Inst::Split(a, b) => {
                stack.push(b);
                stack.push(a);
            }
            Inst::AnchorStart => {
                if pos == 0 {
                    stack.push(pc + 1);
                }
            }
            Inst::AnchorEnd => {
                if pos == chars.len() {
                    stack.push(pc + 1);
                }
            }
            Inst::WordBoundary(neg) => {
                if at_word_boundary(chars, pos) != neg {
                    stack.push(pc + 1);
                }
            }
            Inst::Char(_) | Inst::Match => out.push(pc),
        }
    }
}

fn emit_ast(ast: &Ast, out: &mut Vec<Inst>) -> Option<()> {
    match ast {
        Ast::Empty => {}
        Ast::AnchorStart => out.push(Inst::AnchorStart),
        Ast::AnchorEnd => out.push(Inst::AnchorEnd),
        Ast::WordBoundary(neg) => out.push(Inst::WordBoundary(*neg)),
        Ast::Char(m) => out.push(Inst::Char(m.clone())),
        Ast::Concat(items) => {
            for item in items {
                emit_ast(item, out)?;
            }
        }
        Ast::Alt(branches) => {
            let mut end_jumps = Vec::with_capacity(branches.len());
            for (idx, branch) in branches.iter().enumerate() {
                let is_last = idx + 1 == branches.len();
                if is_last {
                    emit_ast(branch, out)?;
                } else {
                    let split_pos = out.len();
                    out.push(Inst::Split(split_pos + 1, 0));
                    emit_ast(branch, out)?;
                    let jmp_pos = out.len();
                    out.push(Inst::Jump(0));
                    end_jumps.push(jmp_pos);
                    let next_branch = out.len();
                    out[split_pos] = Inst::Split(split_pos + 1, next_branch);
                }
            }
            let end_pc = out.len();
            for j in end_jumps {
                out[j] = Inst::Jump(end_pc);
            }
        }
        Ast::Repeat { inner, min, max } => {
            if *min > MAX_REPEAT_UNROLL || max.is_some_and(|m| m > MAX_REPEAT_UNROLL) {
                return None;
            }
            for _ in 0..*min {
                emit_ast(inner, out)?;
            }
            match max {
                None => {
                    let split_pos = out.len();
                    out.push(Inst::Split(split_pos + 1, 0));
                    emit_ast(inner, out)?;
                    out.push(Inst::Jump(split_pos));
                    let after = out.len();
                    out[split_pos] = Inst::Split(split_pos + 1, after);
                }
                Some(hi) => {
                    for _ in *min..*hi {
                        let split_pos = out.len();
                        out.push(Inst::Split(split_pos + 1, 0));
                        emit_ast(inner, out)?;
                        let after = out.len();
                        out[split_pos] = Inst::Split(split_pos + 1, after);
                    }
                }
            }
        }
    }
    Some(())
}

#[derive(Debug, Clone, Serialize)]
pub struct FileBranchCoverage {
    pub rel_path: String,
    pub total_branches: usize,
    pub covered_branches: usize,
    pub partial_branches: usize,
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

pub(crate) fn range_is_excluded(
    line_idx: &LineIndex,
    source: &str,
    start_line: u32,
    end_line: u32,
    matcher: &ExcludeMatcher,
) -> bool {
    if matcher.is_empty() {
        return false;
    }
    (start_line..=end_line).any(|ln| {
        line_idx
            .line_text(source, ln)
            .is_some_and(|t| matcher.is_excluded(t))
    })
}

fn stmt_body_span(stmts: &[Stmt], line_idx: &LineIndex) -> Option<(u32, u32)> {
    let first = stmts.first()?;
    let last = stmts.last()?;
    let s = line_idx.line(first.range().start().to_u32());
    let e = line_idx.line(last.range().end().to_u32());
    Some((s, e.max(s)))
}

fn is_irrefutable_match_case(case: &heki_ast::raw_ast::MatchCase) -> bool {
    case.guard.is_none() && matches!(&case.pattern, Pattern::MatchAs(p) if p.pattern.is_none())
}

struct BranchCtx<'a> {
    line_idx: &'a LineIndex,
    source: &'a str,
    matcher: &'a ExcludeMatcher,
    dead_tc_lines: &'a FxHashSet<u32>,
    out: Vec<DecisionPoint>,
}

impl BranchCtx<'_> {
    fn excluded(&self, s: u32, e: u32) -> bool {
        (!self.dead_tc_lines.is_empty() && (s..=e).all(|ln| self.dead_tc_lines.contains(&ln)))
            || range_is_excluded(self.line_idx, self.source, s, e, self.matcher)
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

    fn collect(&mut self, stmts: &[Stmt]) {
        for (idx, stmt) in stmts.iter().enumerate() {
            let start_line = self.line_idx.line(stmt.range().start().to_u32());
            let end_line = self.line_idx.line(stmt.range().end().to_u32());
            let next_expected: i32 = stmts
                .get(idx + 1)
                .map(|n| self.line_idx.line(n.range().start().to_u32()) as i32)
                .unwrap_or(-1);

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
                        self.collect(&f.body);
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
                        self.collect(&c.body);
                    }
                }
                Stmt::If(i) => {
                    let hdr_end = self.hdr_end(i.body.first(), start_line, end_line);
                    let is_tc = matches!(&*i.test, Expr::Name(n) if n.id.as_str() == "TYPE_CHECKING")
                        || matches!(&*i.test, Expr::Attribute(a) if a.attr.as_str() == "TYPE_CHECKING");
                    if self.excluded(start_line, hdr_end) {
                        if is_tc {
                            for cl in &i.elif_else_clauses {
                                self.collect(&cl.body);
                            }
                        }
                        continue;
                    }
                    self.push_if(
                        start_line,
                        hdr_end,
                        &i.body,
                        i.elif_else_clauses.first(),
                        next_expected,
                    );
                    self.collect(&i.body);
                    for (ci, cl) in i.elif_else_clauses.iter().enumerate() {
                        let cs = self.line_idx.line(cl.range().start().to_u32());
                        let ce = self.line_idx.line(cl.range().end().to_u32());
                        let ch = self.hdr_end(cl.body.first(), cs, ce);
                        if self.excluded(cs, ch) {
                            continue;
                        }
                        if cl.test.is_some() {
                            self.push_if(
                                cs,
                                ch,
                                &cl.body,
                                i.elif_else_clauses.get(ci + 1),
                                next_expected,
                            );
                        }
                        self.collect(&cl.body);
                    }
                }
                Stmt::For(f) => {
                    let hdr_end = self.hdr_end(f.body.first(), start_line, end_line);
                    if !self.excluded(start_line, hdr_end) {
                        self.push_loop(start_line, hdr_end, &f.body, &f.orelse, next_expected);
                        self.collect(&f.body);
                        self.collect(&f.orelse);
                    }
                }
                Stmt::While(w) => {
                    let hdr_end = self.hdr_end(w.body.first(), start_line, end_line);
                    if !self.excluded(start_line, hdr_end) {
                        if !matches!(&*w.test, Expr::BooleanLiteral(b) if b.value) {
                            self.push_loop(start_line, hdr_end, &w.body, &w.orelse, next_expected);
                        }
                        self.collect(&w.body);
                        self.collect(&w.orelse);
                    }
                }
                Stmt::With(w) => {
                    if !self.excluded(
                        start_line,
                        self.hdr_end(w.body.first(), start_line, end_line),
                    ) {
                        self.collect(&w.body);
                    }
                }
                Stmt::Try(t) => {
                    if self.excluded(
                        start_line,
                        self.hdr_end(t.body.first(), start_line, end_line),
                    ) {
                        continue;
                    }
                    self.collect(&t.body);
                    for h in &t.handlers {
                        let ExceptHandler::ExceptHandler(eh) = h;
                        let hs = self.line_idx.line(eh.range().start().to_u32());
                        let he = self.line_idx.line(eh.range().end().to_u32());
                        if !self.excluded(hs, self.hdr_end(eh.body.first(), hs, he)) {
                            self.collect(&eh.body);
                        }
                    }
                    self.collect(&t.orelse);
                    self.collect(&t.finalbody);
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
                    let mut targets = Vec::new();
                    let mut has_wildcard = false;
                    for case in &m.cases {
                        let cs = self.line_idx.line(case.range().start().to_u32());
                        let ce = self.line_idx.line(case.range().end().to_u32());
                        if self.excluded(cs, self.hdr_end(case.body.first(), cs, ce)) {
                            continue;
                        }
                        if is_irrefutable_match_case(case) {
                            has_wildcard = true;
                        }
                        if let Some((bs, be)) = stmt_body_span(&case.body, self.line_idx) {
                            targets.push(BranchTarget::InRange {
                                start_line: bs,
                                end_line: be,
                                expected_line: bs as i32,
                            });
                        }
                        self.collect(&case.body);
                    }
                    if !has_wildcard && !targets.is_empty() {
                        targets.push(BranchTarget::OutsideRange {
                            excl_start: start_line,
                            excl_end: end_line,
                            expected_line: next_expected,
                        });
                    }
                    if targets.len() >= 2 {
                        self.out.push(DecisionPoint {
                            decision_line: start_line,
                            from_start: start_line,
                            from_end: end_line,
                            targets,
                        });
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
    let mut ctx = BranchCtx {
        line_idx,
        source,
        matcher,
        dead_tc_lines,
        out: Vec::new(),
    };
    ctx.collect(stmts);
    let points = ctx.out;

    let arc_set: FxHashSet<(u32, i32)> = observed_arcs.iter().copied().collect();
    let mut total_branches = 0usize;
    let mut covered_branches = 0usize;
    let mut partial_branches = 0usize;
    let mut missing_branches = Vec::new();

    for pt in points {
        let mut pt_covered = 0usize;
        let pt_total = pt.targets.len();
        total_branches += pt_total;
        for target in &pt.targets {
            let hit = arc_set.iter().any(|&(from, to)| {
                from >= pt.from_start
                    && from <= pt.from_end
                    && match *target {
                        BranchTarget::InRange {
                            start_line,
                            end_line,
                            ..
                        } => to >= start_line as i32 && to <= end_line as i32,
                        BranchTarget::OutsideRange {
                            excl_start,
                            excl_end,
                            ..
                        } => {
                            let inside_header =
                                to >= pt.from_start as i32 && to <= pt.from_end as i32;
                            !inside_header
                                && (to < 0 || to < excl_start as i32 || to > excl_end as i32)
                        }
                    }
            });
            if hit {
                pt_covered += 1;
                covered_branches += 1;
            } else {
                let expected = match *target {
                    BranchTarget::InRange { expected_line, .. }
                    | BranchTarget::OutsideRange { expected_line, .. } => expected_line,
                };
                missing_branches.push((pt.decision_line, expected));
            }
        }
        if pt_covered > 0 && pt_covered < pt_total {
            partial_branches += 1;
        }
    }

    missing_branches.sort_unstable();
    missing_branches.dedup();
    FileBranchCoverage {
        rel_path,
        total_branches,
        covered_branches,
        partial_branches,
        missing_branches,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_exclude_matcher_handles_standard_coverage_patterns() {
        let m = ExcludeMatcher::default();
        assert!(m.is_excluded("    x = 1  # pragma: no cover"));
        assert!(m.is_excluded("    x = 1  # pragma: NO COVER"));
        assert!(m.is_excluded("    x = 1  # pragma: nocover"));
        assert!(m.is_excluded("if TYPE_CHECKING:"));
        assert!(m.is_excluded("if typing.TYPE_CHECKING:"));
        assert!(m.is_excluded("if t.TYPE_CHECKING:"));
        assert!(m.is_excluded("@overload"));
        assert!(m.is_excluded("@typing.overload"));
        assert!(m.is_excluded("@t.overload"));
        assert!(m.is_excluded("    raise NotImplementedError('todo')"));
        assert!(m.is_excluded("    ...   "));
        assert!(m.is_excluded(r#"if __name__ == "__main__":"#));
        assert!(m.is_excluded("if __name__ == '__main__':"));
        assert!(!m.is_excluded("    return x + 1"));
        assert!(!m.is_excluded("def foo(): ..."));
    }

    #[test]
    fn custom_regex_features_work() {
        let m = ExcludeMatcher::new(&[
            r"def __repr__".into(),
            r"class .*\bProtocol\):".into(),
            r"(?i)debug_only\d{1,3}".into(),
            r"if [^0] == 1:".into(),
        ]);
        assert!(m.is_excluded("    def __repr__(self) -> str:"));
        assert!(m.is_excluded("class Foo(typing.Protocol):"));
        assert!(!m.is_excluded("class Foo(MyProtocol):"));
        assert!(m.is_excluded("if DEBUG_ONLY42:"));
        assert!(m.is_excluded("if 2 == 1:"));
        assert!(!m.is_excluded("if 0 == 1:"));
    }

    #[test]
    fn multiline_if_internal_header_arc_does_not_cover_false_branch() {
        let src = "def f(x):\n    if (\n        x > 0\n        and x < 3\n    ):\n        return 1\n    return 2\n";
        let parsed = heki_ast::parse_module(src).unwrap();
        let li = LineIndex::from_source(src);
        let matcher = ExcludeMatcher::default();
        let cov = evaluate_file_branches(
            "m.py".into(),
            parsed.suite(),
            &li,
            src,
            &matcher,
            &[(3, 4), (4, 6)],
        );
        assert_eq!(cov.total_branches, 2);
        assert_eq!(cov.covered_branches, 1);
        assert_eq!(cov.partial_branches, 1);
        assert_eq!(cov.missing_branches, vec![(2, 7)]);
    }
}
