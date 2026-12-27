//! Coverage line exclusion pattern matching (`exclude_lines` / `exclude_also`)
//! and AST branch decision-point analysis using a linear-time Thompson NFA regex engine.

use heki_ast::LineIndex;

/// Default `coverage.py`-compatible exclusion patterns applied unless replaced by `exclude_lines`.
pub const DEFAULT_EXCLUDE_PATTERNS: &[&str] = &[
    r"(?i)pragma: no\s*cover",
    r"if (?:typing\.|t\.)?TYPE_CHECKING:",
    r"@(?:typing\.|t\.)?overload",
    r"^\s*\.\.\.\s*$",
    r#"if __name__ == ['"]__main__['"]:"#,
];

pub const DEFAULT_PARTIAL_BRANCH_PATTERNS: &[&str] = &[
    r"(?i)pragma: no\s*branch",
    r"^\s*while (?:True|1|False|0)\s*:",
];

pub fn default_partial_branch_patterns() -> Vec<String> {
    DEFAULT_PARTIAL_BRANCH_PATTERNS
        .iter()
        .map(|s| (*s).to_string())
        .collect()
}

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

    pub fn is_excluded_with_scratch(&self, line: &str, scratch: &mut RegexScratch) -> bool {
        self.patterns
            .iter()
            .any(|re| re.is_match_with_scratch(line, scratch))
    }

    pub fn is_excluded(&self, line: &str) -> bool {
        let mut scratch = RegexScratch::new();
        self.is_excluded_with_scratch(line, &mut scratch)
    }
}

#[derive(Debug, Default, Clone)]
pub struct RegexScratch {
    chars: Vec<char>,
    curr: Vec<usize>,
    next: Vec<usize>,
    seen: Vec<usize>,
    stack: Vec<usize>,
    epoch: usize,
}

impl RegexScratch {
    pub fn new() -> Self {
        Self::default()
    }
}

#[derive(Debug, Clone)]
pub struct LineExcludeTable {
    prefix_counts: Vec<u32>,
    max_line: u32,
}

impl LineExcludeTable {
    pub fn build(line_idx: &LineIndex, source: &str, matcher: &ExcludeMatcher) -> Self {
        if matcher.is_empty() {
            return Self {
                prefix_counts: Vec::new(),
                max_line: 0,
            };
        }
        let max_line = line_idx.line(u32::try_from(source.len()).unwrap_or(u32::MAX));
        let mut prefix_counts = Vec::with_capacity(max_line as usize + 1);
        prefix_counts.push(0);
        let mut scratch = RegexScratch::new();
        let mut count = 0u32;
        for ln in 1..=max_line {
            if line_idx
                .line_text(source, ln)
                .is_some_and(|t| matcher.is_excluded_with_scratch(t, &mut scratch))
            {
                count += 1;
            }
            prefix_counts.push(count);
        }
        Self {
            prefix_counts,
            max_line,
        }
    }

    pub fn is_range_excluded(&self, start_line: u32, end_line: u32) -> bool {
        if self.max_line == 0 {
            return false;
        }
        let lo = start_line.max(1);
        let hi = end_line.min(self.max_line);
        if lo > hi {
            return false;
        }
        self.prefix_counts[hi as usize] > self.prefix_counts[(lo - 1) as usize]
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
struct RequiredLiteral {
    bytes: Vec<u8>,
    case_insensitive: bool,
}

impl RequiredLiteral {
    fn contained_in(&self, haystack: &[u8]) -> bool {
        let needle = self.bytes.as_slice();
        let n = needle.len();
        if n == 0 {
            return true;
        }
        if haystack.len() < n {
            return false;
        }
        let last_start = haystack.len() - n;
        if self.case_insensitive {
            let first = needle[0];
            let first_upper = first.to_ascii_uppercase();
            let mut i = 0;
            while i <= last_start {
                let b = haystack[i];
                if (b == first || b == first_upper)
                    && haystack[i..i + n].eq_ignore_ascii_case(needle)
                {
                    return true;
                }
                i += 1;
            }
            false
        } else {
            let first = needle[0];
            let mut i = 0;
            while i <= last_start {
                if haystack[i] == first && &haystack[i..i + n] == needle {
                    return true;
                }
                i += 1;
            }
            false
        }
    }
}

fn update_best_literal(best: &mut Option<RequiredLiteral>, cand: RequiredLiteral) {
    if cand.bytes.is_empty() {
        return;
    }
    let replace = match best {
        None => true,
        Some(cur) => {
            cand.bytes.len() > cur.bytes.len()
                || (cand.bytes.len() == cur.bytes.len()
                    && !cand.case_insensitive
                    && cur.case_insensitive)
        }
    };
    if replace {
        *best = Some(cand);
    }
}

fn flush_literal_run(
    cur_bytes: &mut Vec<u8>,
    cur_ci: &mut Option<bool>,
    best: &mut Option<RequiredLiteral>,
) {
    if !cur_bytes.is_empty()
        && let Some(case_insensitive) = cur_ci.take()
    {
        update_best_literal(
            best,
            RequiredLiteral {
                bytes: std::mem::take(cur_bytes),
                case_insensitive,
            },
        );
    } else {
        cur_bytes.clear();
        *cur_ci = None;
    }
}

fn extract_from_concat(
    items: &[Ast],
    cur_bytes: &mut Vec<u8>,
    cur_ci: &mut Option<bool>,
    best: &mut Option<RequiredLiteral>,
) {
    for item in items {
        match item {
            Ast::Char(CharMatcher::Atom {
                atom: CharAtom::Lit(c),
                case_insensitive,
            }) if c.is_ascii() => {
                let b = *c as u8;
                match *cur_ci {
                    None => {
                        *cur_ci = Some(*case_insensitive);
                        cur_bytes.push(if *case_insensitive {
                            b.to_ascii_lowercase()
                        } else {
                            b
                        });
                    }
                    Some(ci) if ci == *case_insensitive => {
                        cur_bytes.push(if ci { b.to_ascii_lowercase() } else { b });
                    }
                    Some(_) => {
                        // Mixing case-sensitive and case-insensitive adjacent literals stays a
                        // sound necessary condition when normalized to ASCII case-insensitive.
                        for prev in cur_bytes.iter_mut() {
                            prev.make_ascii_lowercase();
                        }
                        *cur_ci = Some(true);
                        cur_bytes.push(b.to_ascii_lowercase());
                    }
                }
            }
            Ast::Empty => {}
            Ast::Concat(sub) => {
                extract_from_concat(sub, cur_bytes, cur_ci, best);
            }
            other => {
                flush_literal_run(cur_bytes, cur_ci, best);
                if let Some(cand) = extract_required_literal(other) {
                    update_best_literal(best, cand);
                }
            }
        }
    }
}

fn extract_required_literal(ast: &Ast) -> Option<RequiredLiteral> {
    match ast {
        Ast::Char(CharMatcher::Atom {
            atom: CharAtom::Lit(c),
            case_insensitive,
        }) if c.is_ascii() => {
            let b = *c as u8;
            Some(RequiredLiteral {
                bytes: vec![if *case_insensitive {
                    b.to_ascii_lowercase()
                } else {
                    b
                }],
                case_insensitive: *case_insensitive,
            })
        }
        Ast::Concat(items) => {
            let mut cur_bytes = Vec::new();
            let mut cur_ci = None;
            let mut best = None;
            extract_from_concat(items, &mut cur_bytes, &mut cur_ci, &mut best);
            flush_literal_run(&mut cur_bytes, &mut cur_ci, &mut best);
            best
        }
        Ast::Repeat { inner, min, .. } if *min >= 1 => extract_required_literal(inner),
        Ast::Empty
        | Ast::AnchorStart
        | Ast::AnchorEnd
        | Ast::WordBoundary(_)
        | Ast::Char(_)
        | Ast::Alt(_)
        | Ast::Repeat { .. } => None,
    }
}

#[derive(Debug, Clone)]
pub struct CompiledRegex {
    insts: Vec<Inst>,
    required_literal: Option<RequiredLiteral>,
}

const MAX_REPEAT_UNROLL: usize = 64;

impl CompiledRegex {
    pub fn compile(pattern: &str) -> Option<Self> {
        let mut parser = RegexParser::new(pattern);
        let ast = parser.parse_alt()?;
        if parser.pos != parser.chars.len() {
            return None;
        }
        let required_literal = extract_required_literal(&ast);
        let mut insts = Vec::new();
        emit_ast(&ast, &mut insts)?;
        insts.push(Inst::Match);
        Some(Self {
            insts,
            required_literal,
        })
    }

    pub fn is_match_with_scratch(&self, text: &str, scratch: &mut RegexScratch) -> bool {
        if let Some(ref req) = self.required_literal
            && !req.contained_in(text.as_bytes())
        {
            return false;
        }
        scratch.chars.clear();
        scratch.chars.extend(text.chars());
        let n_insts = self.insts.len();
        if scratch.seen.len() < n_insts {
            scratch.seen.resize(n_insts, 0);
        }
        scratch.curr.clear();
        scratch.next.clear();

        for pos in 0..=scratch.chars.len() {
            let epoch = next_epoch(scratch);
            add_state(
                &self.insts,
                0,
                &scratch.chars,
                pos,
                &mut scratch.seen,
                epoch,
                &mut scratch.stack,
                &mut scratch.curr,
            );
            let mut idx = 0;
            while idx < scratch.curr.len() {
                let pc = scratch.curr[idx];
                idx += 1;
                if matches!(self.insts[pc], Inst::Match) {
                    return true;
                }
                if pos < scratch.chars.len()
                    && let Inst::Char(ref matcher) = self.insts[pc]
                    && matcher.matches(scratch.chars[pos])
                {
                    scratch.next.push(pc + 1);
                }
            }
            scratch.curr.clear();
            if pos < scratch.chars.len() {
                let epoch = next_epoch(scratch);
                for &pc in &scratch.next {
                    add_state(
                        &self.insts,
                        pc,
                        &scratch.chars,
                        pos + 1,
                        &mut scratch.seen,
                        epoch,
                        &mut scratch.stack,
                        &mut scratch.curr,
                    );
                }
                scratch.next.clear();
            }
        }
        false
    }

    pub fn is_match(&self, text: &str) -> bool {
        let mut scratch = RegexScratch::new();
        self.is_match_with_scratch(text, &mut scratch)
    }
}

#[inline]
fn next_epoch(scratch: &mut RegexScratch) -> usize {
    if scratch.epoch == usize::MAX {
        scratch.seen.fill(0);
        scratch.epoch = 0;
    }
    scratch.epoch += 1;
    scratch.epoch
}

fn is_word_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

fn at_word_boundary(chars: &[char], pos: usize) -> bool {
    let left = pos > 0 && is_word_char(chars[pos - 1]);
    let right = pos < chars.len() && is_word_char(chars[pos]);
    left != right
}

#[allow(clippy::too_many_arguments)]
fn add_state(
    insts: &[Inst],
    start_pc: usize,
    chars: &[char],
    pos: usize,
    seen: &mut [usize],
    epoch: usize,
    stack: &mut Vec<usize>,
    out: &mut Vec<usize>,
) {
    stack.clear();
    stack.push(start_pc);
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

#[allow(dead_code)]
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
    let mut scratch = RegexScratch::new();
    (start_line..=end_line).any(|ln| {
        line_idx
            .line_text(source, ln)
            .is_some_and(|t| matcher.is_excluded_with_scratch(t, &mut scratch))
    })
}

#[path = "cov_branch_ast.rs"]
mod cov_branch_ast;
pub use cov_branch_ast::*;

#[cfg(test)]
#[path = "cov_exclude_tests.rs"]
mod tests;
