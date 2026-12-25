//! Isolated Python parser facade over `ruff_python_parser` / `ruff_python_ast`.
//!
//! Architecture Invariant:
//! No crate outside `heki_ast` may depend directly on `ruff_python_*`.
//! All downstream crates consume `heki_ast`'s stable span, AST, and PEP 810
//! lazy-import abstractions.

mod save;
mod source;
pub mod text;

use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::HashMap;
use thiserror::Error;

pub use save::{create_private, may_run, save, write_atomically};
pub use source::{
    SourceEncoding, SourceError, decode_source, encode_like, encode_source, read_source,
    source_encoding, write_source,
};

pub use ruff_python_ast as raw_ast;
pub use ruff_text_size::{Ranged, TextRange, TextSize};

/// Fast byte-offset -> 1-based `(line, column)` table for a Python source file.
///
/// Lines end at `\n`, `\r\n`, or a lone `\r`, as Python's tokenizer (universal newlines) and
/// the LSP specification count them.
#[derive(Debug, Clone)]
pub struct LineIndex {
    line_starts: Vec<u32>,
}

/// Whether the byte at `i` of `source` ends a line: a `\n`, or a `\r` no `\n` follows (the
/// `\r` of `\r\n` stays on its line). The next line starts at `i + 1`.
pub fn ends_line(source: &[u8], i: usize) -> bool {
    match source.get(i) {
        Some(b'\n') => true,
        Some(b'\r') => source.get(i + 1) != Some(&b'\n'),
        _ => false,
    }
}

/// The line break `source` uses (that of its first line; `\n` without one), for lines an
/// edit inserts.
pub fn line_break(source: &str) -> &'static str {
    let bytes = source.as_bytes();
    match (0..bytes.len()).find(|&i| ends_line(bytes, i)) {
        Some(i) if bytes[i] == b'\r' => "\r",
        Some(i) if i > 0 && bytes[i - 1] == b'\r' => "\r\n",
        _ => "\n",
    }
}

impl LineIndex {
    pub fn from_source(source: &str) -> Self {
        let bytes = source.as_bytes();
        let mut line_starts = vec![0u32];
        for idx in 0..bytes.len() {
            if ends_line(bytes, idx) {
                line_starts.push((idx + 1) as u32);
            }
        }
        Self { line_starts }
    }

    /// Byte offset where 1-based `line` starts (`None` past the last line).
    pub fn line_start(&self, line: u32) -> Option<u32> {
        self.line_starts
            .get(usize::try_from(line.checked_sub(1)?).ok()?)
            .copied()
    }

    /// The text of 1-based `line` of `source` without its line break.
    pub fn line_text<'s>(&self, source: &'s str, line: u32) -> Option<&'s str> {
        let start = self.line_start(line)? as usize;
        let end = self
            .line_start(line + 1)
            .map_or(source.len(), |next| next as usize);
        source
            .get(start..end)
            .map(|l| l.trim_end_matches(['\n', '\r']))
    }

    /// 1-based line number for a byte offset.
    pub fn line(&self, offset: u32) -> u32 {
        match self.line_starts.binary_search(&offset) {
            Ok(idx) => (idx + 1) as u32,
            Err(idx) => idx as u32,
        }
    }

    /// 1-based `(line, column)` pair (byte-based column) for a byte offset.
    pub fn line_col(&self, offset: u32) -> (u32, u32) {
        let line = self.line(offset);
        let start = self.line_starts[(line.saturating_sub(1)) as usize];
        (line, offset.saturating_sub(start) + 1)
    }
}

/// Byte-offset span in the original Python source file.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    schemars::JsonSchema,
)]
#[schemars(deny_unknown_fields)]
pub struct Span {
    /// The offset of the first byte.
    pub start: u32,
    /// The offset after the last byte.
    pub end: u32,
}

/// A span of the file at `path`: a position a fact or a report keeps in a file that may not be
/// its own. Places order by path first, so that an edit moving the positions of one file keeps
/// the order of places in different files.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Place {
    pub path: std::path::PathBuf,
    pub span: Span,
}

impl Place {
    pub fn new(path: impl Into<std::path::PathBuf>, span: Span) -> Self {
        Self {
            path: path.into(),
            span,
        }
    }
}

impl From<TextRange> for Span {
    fn from(range: TextRange) -> Self {
        Self {
            start: range.start().to_u32(),
            end: range.end().to_u32(),
        }
    }
}

#[derive(Debug, Clone, Error)]
#[error("python syntax error at {span:?}: {message}")]
pub struct ParseError {
    pub span: Span,
    pub message: String,
}

/// Summary of an import statement extracted from the parsed AST,
/// including Python 3.15 PEP 810 (`lazy import` / `lazy from ... import ...`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportRecord {
    pub module: Option<String>,
    pub names: Vec<(String, Option<String>)>,
    pub level: u32,
    pub is_from: bool,
    pub is_lazy: bool,
    pub span: Span,
}

pub struct ParsedModule {
    parsed: ruff_python_parser::Parsed<ruff_python_ast::ModModule>,
}

/// A node of the module body, or a part of a compound statement, that holds a comment
/// ([`ParsedModule::module_blocks`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModuleBlock {
    /// It holds the lines after the one its start is on, up to the one its end is on.
    pub span: Span,
    /// Python's `ast` has a node for the block: a statement, an expression, an `except` clause, a
    /// keyword argument, a comprehension, or a `case`. The other blocks are parts of a compound
    /// statement, and an `elif` opens an `if` nested in it that ends where it ends.
    pub node: bool,
    /// An offset on the last line a pylint range of a message about nodes reaches when it is
    /// opened in the block and in no block inside it: the end of a node, and for a part of a
    /// compound statement the end pylint takes for that part, above the comment when the range
    /// takes no line.
    pub reach: u32,
}

/// Dropping a tree as it is recurses once per level, past a thread's stack for a chain of
/// thousands of operators. The tree is taken apart instead: each statement, expression, and
/// pattern is detached from its parent, and dropped once its own children are detached, so
/// dropping a module takes the stack of one node whatever its depth.
impl Drop for ParsedModule {
    fn drop(&mut self) {
        use ruff_python_ast::visitor::transformer::{
            Transformer, walk_expr, walk_pattern, walk_stmt,
        };
        let empty =
            ruff_python_parser::parse_unchecked_source("", ruff_python_ast::PySourceType::Python);
        let mut module = std::mem::replace(&mut self.parsed, empty).into_syntax();
        let detached = Detached::default();
        for stmt in &mut module.body {
            detached.visit_stmt(stmt);
            while let Some(node) = detached.pop() {
                match node {
                    Node::Stmt(mut stmt) => walk_stmt(&detached, &mut stmt),
                    Node::Expr(mut expr) => walk_expr(&detached, &mut expr),
                    Node::Pattern(mut pattern) => walk_pattern(&detached, &mut pattern),
                }
            }
        }
    }
}

/// A node [`ParsedModule`]'s drop has detached from its parent.
enum Node {
    Stmt(ruff_python_ast::Stmt),
    Expr(ruff_python_ast::Expr),
    Pattern(ruff_python_ast::Pattern),
}

/// The nodes detached and not yet taken apart: walking a node moves each of its statements,
/// expressions, and patterns here and leaves a leaf in its place.
#[derive(Default)]
struct Detached(std::cell::RefCell<Vec<Node>>);

impl Detached {
    fn pop(&self) -> Option<Node> {
        self.0.borrow_mut().pop()
    }

    fn push(&self, node: Node) {
        self.0.borrow_mut().push(node);
    }
}

impl ruff_python_ast::visitor::transformer::Transformer for Detached {
    fn visit_stmt(&self, stmt: &mut ruff_python_ast::Stmt) {
        let leaf = ruff_python_ast::Stmt::Pass(ruff_python_ast::StmtPass {
            node_index: Default::default(),
            range: TextRange::default(),
        });
        self.push(Node::Stmt(std::mem::replace(stmt, leaf)));
    }

    fn visit_expr(&self, expr: &mut ruff_python_ast::Expr) {
        let leaf = ruff_python_ast::Expr::NoneLiteral(Default::default());
        self.push(Node::Expr(std::mem::replace(expr, leaf)));
    }

    fn visit_pattern(&self, pattern: &mut ruff_python_ast::Pattern) {
        let leaf =
            ruff_python_ast::Pattern::MatchSingleton(ruff_python_ast::PatternMatchSingleton {
                node_index: Default::default(),
                range: TextRange::default(),
                value: ruff_python_ast::Singleton::None,
            });
        self.push(Node::Pattern(std::mem::replace(pattern, leaf)));
    }
}

impl ParsedModule {
    pub fn suite(&self) -> &[ruff_python_ast::Stmt] {
        &self.parsed.syntax().body
    }

    /// Return all syntax errors encountered during recovery parsing.
    pub fn errors(&self) -> Vec<ParseError> {
        self.parsed
            .errors()
            .iter()
            .map(|err| ParseError {
                span: Span::from(err.location),
                message: err.error.to_string(),
            })
            .collect()
    }

    /// Byte spans of every `#` comment token. Taken from the tokenizer, so a `#` inside a
    /// string literal or f-string never appears here (inline suppression scanning).
    pub fn comment_spans(&self) -> Vec<Span> {
        self.parsed
            .tokens()
            .iter()
            .filter(|t| t.kind() == ruff_python_ast::token::TokenKind::Comment)
            .map(|t| Span::from(t.range()))
            .collect()
    }

    /// The blocks of the module body outside functions and classes that hold a comment of
    /// `source`, sorted by their start: each node spanning lines, and the parts of a compound
    /// statement where pylint ends a range of a message about nodes. A comprehension and a `case`
    /// have no position in Python's `ast`, and pylint looks at no node inside them, so they are
    /// one block each.
    ///
    /// The parts: an `if`, `elif`, or loop header with its body, and a `try` with its body, end
    /// with the body. After the body, an `else` ends with its last statement, and a `try` without
    /// one takes no line. When the `else` opens with a compound statement that can have one
    /// (`if`, `for`, `while`, `try`, `with`), pylint measures from that statement: a comment above
    /// it reaches the end of its body when it has an `else` (an `elif` is one), its end otherwise,
    /// and a comment below it takes no line. In a `finally`, a comment on the line right above
    /// the first statement (the line of a `def` or `class`) reaches that statement, one between
    /// its statements the end of the `finally`, and one higher up no line.
    pub fn module_blocks(&self, source: &str) -> Vec<ModuleBlock> {
        use ruff_python_ast::visitor::source_order::{SourceOrderVisitor, TraversalSignal};
        use ruff_python_ast::{AnyNodeRef, Stmt, StmtIf, StmtTry};

        struct Blocks<'s> {
            source: &'s [u8],
            /// The start of each comment, in order.
            comments: Vec<TextSize>,
            out: Vec<ModuleBlock>,
        }

        impl Blocks<'_> {
            fn push(&mut self, from: TextSize, to: TextSize, node: bool, reach: TextSize) {
                if from < to {
                    let span = Span::from(TextRange::new(from, to));
                    let reach = reach.to_u32();
                    self.out.push(ModuleBlock { span, node, reach });
                }
            }

            /// The start of the line holding byte `at`.
            fn line_start(&self, at: usize) -> usize {
                (0..at)
                    .rev()
                    .find(|&i| ends_line(self.source, i))
                    .map_or(0, |i| i + 1)
            }

            /// The part of a statement after its body, from `after` to `end`, outside the clauses
            /// of its own there: `orelse` ends it.
            fn after_body(&mut self, after: TextSize, end: TextSize, orelse: &[Stmt]) {
                let (Some(first), Some(last)) = (orelse.first(), orelse.last()) else {
                    self.push(after, end, false, after);
                    return;
                };
                let body_end = |body: &[Stmt], has_else: bool| {
                    body.last()
                        .filter(|_| has_else)
                        .map_or(first.end(), Ranged::end)
                };
                let reach = match first {
                    Stmt::If(s) => body_end(&s.body, !s.elif_else_clauses.is_empty()),
                    Stmt::For(s) => body_end(&s.body, !s.orelse.is_empty()),
                    Stmt::While(s) => body_end(&s.body, !s.orelse.is_empty()),
                    Stmt::Try(s) => body_end(&s.body, !s.orelse.is_empty()),
                    Stmt::With(_) => first.end(),
                    _ => {
                        self.push(after, end, false, last.end());
                        return;
                    }
                };
                self.push(after, first.start(), false, reach);
                self.push(first.end(), end, false, first.end());
            }

            fn if_parts(&mut self, s: &StmtIf) {
                let mut branch = (s.start(), s.body.last());
                let mut clauses = s.elif_else_clauses.iter().peekable();
                while let (opens, Some(last)) = branch {
                    self.push(opens, last.end(), false, last.end());
                    let Some(clause) = clauses.next() else { return };
                    if clause.test.is_none() {
                        self.after_body(last.end(), s.end(), &clause.body);
                        return;
                    }
                    // In Python's `ast`, an `elif` is an `if` opening the `else` of the branch
                    // above it, with an `else` of its own when a clause follows.
                    let reach = (clause.body.last())
                        .filter(|_| clauses.peek().is_some())
                        .map_or(s.end(), Ranged::end);
                    self.push(last.end(), clause.start(), false, reach);
                    branch = (clause.start(), clause.body.last());
                }
            }

            fn loop_parts(&mut self, range: TextRange, body: &[Stmt], orelse: &[Stmt]) {
                let Some(last) = body.last() else { return };
                self.push(range.start(), last.end(), false, last.end());
                self.after_body(last.end(), range.end(), orelse);
            }

            fn try_parts(&mut self, s: &StmtTry) {
                let Some(last) = s.body.last() else { return };
                self.push(s.start(), last.end(), false, last.end());
                self.after_body(last.end(), s.end(), &s.orelse);
                let (Some(first), Some(final_last)) = (s.finalbody.first(), s.finalbody.last())
                else {
                    return;
                };
                let keyword = match first {
                    Stmt::FunctionDef(f) => f.name.start(),
                    Stmt::ClassDef(c) => c.name.start(),
                    _ => first.start(),
                };
                // The line above the keyword's: from the line break ending the line above it to
                // its own.
                let below = self.line_start(keyword.to_usize());
                let above = self.line_start(below.saturating_sub(1));
                let at = |i: usize| TextSize::try_from(i).unwrap_or_default();
                let (from, to) = (above.saturating_sub(1), below.saturating_sub(1));
                self.push(at(from), at(to), false, first.end());
                self.push(first.start(), final_last.end(), false, final_last.end());
            }
        }

        impl<'a> SourceOrderVisitor<'a> for Blocks<'_> {
            fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
                let range = node.range();
                let after = self.comments.partition_point(|&c| c <= range.start());
                if self.comments.get(after).is_none_or(|&c| c >= range.end()) {
                    return TraversalSignal::Skip;
                }
                let one_block = match node {
                    // Its comments are judged in its own scope.
                    AnyNodeRef::StmtFunctionDef(_) | AnyNodeRef::StmtClassDef(_) => {
                        return TraversalSignal::Skip;
                    }
                    AnyNodeRef::Comprehension(_) | AnyNodeRef::MatchCase(_) => true,
                    AnyNodeRef::StmtIf(s) => {
                        self.if_parts(s);
                        false
                    }
                    AnyNodeRef::StmtFor(s) => {
                        self.loop_parts(s.range, &s.body, &s.orelse);
                        false
                    }
                    AnyNodeRef::StmtWhile(s) => {
                        self.loop_parts(s.range, &s.body, &s.orelse);
                        false
                    }
                    AnyNodeRef::StmtTry(s) => {
                        self.try_parts(s);
                        false
                    }
                    _ => false,
                };
                if one_block
                    || node.is_statement()
                    || node.is_expression()
                    || matches!(
                        node,
                        AnyNodeRef::ExceptHandlerExceptHandler(_) | AnyNodeRef::Keyword(_)
                    )
                {
                    self.push(range.start(), range.end(), true, range.end());
                }
                if one_block {
                    TraversalSignal::Skip
                } else {
                    TraversalSignal::Traverse
                }
            }
        }

        let comments = self
            .comment_spans()
            .iter()
            .map(|c| TextSize::new(c.start))
            .collect();
        let mut blocks = Blocks {
            source: source.as_bytes(),
            comments,
            out: Vec::new(),
        };
        blocks.visit_body(self.suite());
        let mut out = blocks.out;
        // A statement before a part with the same span, which it holds.
        out.sort_unstable_by_key(|b| (b.span.start, std::cmp::Reverse(b.span.end), !b.node));
        out
    }

    /// Whether a `#` comment inserted at byte `offset` of `source`, the end of a line before its
    /// line break, is a comment of that line and changes nothing else: the offset is inside no
    /// token (a string or f-string spanning lines would take the text in), and the line does not
    /// end with a `\` continuation, which the comment would swallow, so that the next line
    /// stops continuing this one.
    pub fn takes_comment_at(&self, source: &str, offset: u32) -> bool {
        let token_around = |starts_before: &dyn Fn(u32) -> bool, at: u32| {
            self.parsed
                .tokens()
                .iter()
                .any(|t| starts_before(t.start().to_u32()) && at < t.end().to_u32())
        };
        // A backslash inside a token (a comment, a string) continues nothing.
        let continued = offset.checked_sub(1).is_some_and(|before| {
            source.as_bytes().get(before as usize) == Some(&b'\\')
                && !token_around(&|start| start <= before, before)
        });
        !continued && !token_around(&|start| start < offset, offset)
    }

    /// Extract top-level import records (used to verify PEP 810 `is_lazy` support).
    pub fn top_level_imports(&self) -> Vec<ImportRecord> {
        let mut out = Vec::new();
        for stmt in self.suite() {
            match stmt {
                ruff_python_ast::Stmt::Import(imp) => {
                    out.push(ImportRecord {
                        module: None,
                        names: imp
                            .names
                            .iter()
                            .map(|a| (a.name.to_string(), a.asname.as_ref().map(|n| n.to_string())))
                            .collect(),
                        level: 0,
                        is_from: false,
                        is_lazy: imp.is_lazy,
                        span: Span::from(imp.range),
                    });
                }
                ruff_python_ast::Stmt::ImportFrom(imp) => {
                    out.push(ImportRecord {
                        module: imp.module.as_ref().map(|m| m.to_string()),
                        names: imp
                            .names
                            .iter()
                            .map(|a| (a.name.to_string(), a.asname.as_ref().map(|n| n.to_string())))
                            .collect(),
                        level: imp.level,
                        is_from: true,
                        is_lazy: imp.is_lazy,
                        span: Span::from(imp.range),
                    });
                }
                _ => {}
            }
        }
        out
    }
}

/// The replacement-field expressions of an f-string or a t-string, in evaluation order: each
/// field's expression, then the fields of its format specification (`f"{x:{width}}"`), which
/// may nest again. Any other expression has none.
pub fn interpolated_expressions(expr: &ruff_python_ast::Expr) -> Vec<&ruff_python_ast::Expr> {
    use ruff_python_ast::{Expr, FStringPartRef, InterpolatedStringElements};

    fn push<'a>(elements: &'a InterpolatedStringElements, out: &mut Vec<&'a Expr>) {
        for field in elements.interpolations() {
            out.push(&field.expression);
            if let Some(spec) = &field.format_spec {
                push(&spec.elements, out);
            }
        }
    }

    let mut out = Vec::new();
    if let Some(fs) = expr.as_f_string_expr() {
        for part in fs.value.iter() {
            if let FStringPartRef::FString(f) = part {
                push(&f.elements, &mut out);
            }
        }
    }
    if let Some(ts) = expr.as_t_string_expr() {
        for t in ts.value.iter() {
            push(&t.elements, &mut out);
        }
    }
    out
}

/// The text an f-string starts with: its literals before its first replacement field
/// (`ALTER TABLE ` of `f"ALTER TABLE {name} ADD {column}"`, implicitly concatenated literals
/// included), all of its text when it has none. `None` for any other expression.
pub fn fstring_head(expr: &ruff_python_ast::Expr) -> Option<String> {
    use ruff_python_ast::{FStringPartRef, InterpolatedStringElement};

    let fs = expr.as_f_string_expr()?;
    let mut head = String::new();
    for part in fs.value.iter() {
        match part {
            FStringPartRef::Literal(lit) => head.push_str(&lit.value),
            FStringPartRef::FString(f) => {
                for element in &f.elements {
                    match element {
                        InterpolatedStringElement::Literal(lit) => head.push_str(&lit.value),
                        InterpolatedStringElement::Interpolation(_) => return Some(head),
                    }
                }
            }
        }
    }
    Some(head)
}

/// The text an f-string ends with: its literals after its last replacement field (`_changed`
/// of `f"{name}_changed"`, implicitly concatenated literals included), all of its text when it
/// has none. `None` for any other expression.
pub fn fstring_tail(expr: &ruff_python_ast::Expr) -> Option<String> {
    use ruff_python_ast::{FStringPartRef, InterpolatedStringElement};

    let fs = expr.as_f_string_expr()?;
    let mut pieces: Vec<&str> = Vec::new();
    'parts: for part in fs.value.iter().rev() {
        match part {
            FStringPartRef::Literal(lit) => pieces.push(&lit.value),
            FStringPartRef::FString(f) => {
                for element in f.elements.iter().rev() {
                    match element {
                        InterpolatedStringElement::Literal(lit) => pieces.push(&lit.value),
                        InterpolatedStringElement::Interpolation(_) => break 'parts,
                    }
                }
            }
        }
    }
    Some(pieces.into_iter().rev().collect())
}

/// Parse Python source text with Python 3.15 syntax enabled (including PEP 810 `lazy import`).
pub fn parse_module(source: &str) -> Result<ParsedModule, Vec<ParseError>> {
    let options = ruff_python_parser::ParseOptions::from(ruff_python_ast::PySourceType::Python)
        .with_target_version(ruff_python_ast::PythonVersion::PY315);
    let parsed = ruff_python_parser::parse_unchecked(source, options)
        .try_into_module()
        .expect("Python source type always parses into ModModule");
    let wrapper = ParsedModule { parsed };
    let errs = wrapper.errors();
    if errs.is_empty() {
        Ok(wrapper)
    } else {
        Err(errs)
    }
}

/// Parse one expression (a string annotation's text), or `None` when it is no expression.
pub fn parse_expression(source: &str) -> Option<ruff_python_ast::Expr> {
    ruff_python_parser::parse_expression(source)
        .ok()
        .map(ruff_python_parser::Parsed::into_expr)
}

/// A call in a statement that passes a string literal as one keyword argument
/// ([`keyword_strings`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeywordString {
    /// The callee as a dotted name (`Field`, `pydantic.Field`).
    pub callee: String,
    /// The value of the literal, its parts joined (`r"a" "b"` is `ab`).
    pub value: String,
    /// Where the literal is, from the start of the statement text.
    pub at: Span,
}

/// Every call in the statement `text` whose callee is a dotted name and whose `keyword`
/// argument is a string literal (`tag: str = Field(pattern=r"^a")`, also inside an annotation:
/// `Annotated[str, StringConstraints(pattern="b")]`). An f-string or bytes is no string literal.
/// Text that is no statement gives none.
pub fn keyword_strings(text: &str, keyword: &str) -> Vec<KeywordString> {
    use ruff_python_ast::visitor::{Visitor, walk_expr};
    struct Finder<'k> {
        keyword: &'k str,
        found: Vec<KeywordString>,
    }
    impl<'a> Visitor<'a> for Finder<'_> {
        fn visit_expr(&mut self, expr: &'a ruff_python_ast::Expr) {
            if let ruff_python_ast::Expr::Call(call) = expr
                && let Some(callee) = dotted_name(&call.func)
            {
                let literal = (call.arguments.keywords.iter())
                    .filter(|k| k.arg.as_ref().is_some_and(|a| a.as_str() == self.keyword))
                    .find_map(|k| k.value.as_string_literal_expr());
                if let Some(literal) = literal {
                    self.found.push(KeywordString {
                        callee,
                        value: literal.value.to_str().to_owned(),
                        at: Span::from(literal.range),
                    });
                }
            }
            walk_expr(self, expr);
        }
    }
    let Ok(parsed) = parse_module(text) else {
        return Vec::new();
    };
    let mut finder = Finder {
        keyword,
        found: Vec::new(),
    };
    finder.visit_body(parsed.suite());
    finder.found
}

/// What a call passes for one parameter of what it calls ([`call_arguments`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Argument {
    /// Left out: the parameter takes its default.
    Absent,
    /// The literal `None`.
    None,
    /// A boolean literal.
    Bool(bool),
    /// An integer literal (`0`, `1_000`, `0x40`), `u64::MAX` for one past it.
    Int(u64),
    /// Any other expression (a name, `-1`, `size + 1`): only a run gives its value.
    Other,
}

/// How a decorator expression applies what its dotted name names ([`call_arguments`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Applied {
    /// As it is (`@cache`): no call passes anything.
    Directly,
    /// Called, with what the call passes for each asked parameter, in their order.
    Called(Vec<Argument>),
}

/// How the expression `text`, a dotted name or a call of one, applies what it names, with what
/// the call passes for each of `params`, the callee's parameters in their order, matched by
/// position and keyword in the parsed call (a comment or a line break inside it passes nothing).
/// An unpacked argument (`*args`, `**options`) may pass any parameter the call does not pass by
/// name or by position before it: [`Argument::Other`], unless the mapping is a name whose keys
/// `mapping_keys` gives: it passes those parameters alone. `None` for any other expression, and for
/// a call that passes more positional arguments than `params` holds, a keyword not among them,
/// or one parameter twice.
pub fn call_arguments(
    text: &str,
    params: &[&str],
    mapping_keys: &dyn Fn(&str) -> Option<Vec<String>>,
) -> Option<Applied> {
    use ruff_python_ast::Expr;
    let call = match parse_expression(text)? {
        Expr::Call(call) if dotted_name(&call.func).is_some() => call,
        other => return dotted_name(&other).map(|_| Applied::Directly),
    };
    let value = |e: &Expr| match e {
        Expr::NoneLiteral(_) => Argument::None,
        Expr::BooleanLiteral(b) => Argument::Bool(b.value),
        Expr::NumberLiteral(n) => (n.value.as_int()).map_or(Argument::Other, |i| {
            Argument::Int(i.as_u64().unwrap_or(u64::MAX))
        }),
        _ => Argument::Other,
    };
    let (args, keywords) = (&call.arguments.args, &call.arguments.keywords);
    let starred = args
        .iter()
        .position(Expr::is_starred_expr)
        .unwrap_or(args.len());
    let mut passed = vec![Argument::Absent; params.len()];
    for (at, arg) in args[..starred].iter().enumerate() {
        *passed.get_mut(at)? = value(arg);
    }
    for (name, arg) in keywords
        .iter()
        .filter_map(|k| Some((k.arg.as_ref()?, &k.value)))
    {
        let at = params.iter().position(|p| *p == name.as_str())?;
        *passed.get_mut(at).filter(|a| **a == Argument::Absent)? = value(arg);
    }
    let mut open = starred < args.len();
    for mapping in keywords.iter().filter(|k| k.arg.is_none()) {
        let keys = (mapping.value.as_name_expr()).and_then(|name| mapping_keys(name.id.as_str()));
        let Some(keys) = keys else {
            open = true;
            continue;
        };
        // A key the call passes by name too, or no parameter takes, changes nothing here: it is
        // an error at run time, and what the call passes by name stays.
        let open_keys = keys
            .iter()
            .filter_map(|k| params.iter().position(|p| p == k));
        for at in open_keys {
            if let Some(a) = passed.get_mut(at).filter(|a| **a == Argument::Absent) {
                *a = Argument::Other;
            }
        }
    }
    if open {
        let open = passed.iter_mut().filter(|a| **a == Argument::Absent);
        open.for_each(|a| *a = Argument::Other);
    }
    Some(Applied::Called(passed))
}

/// The dotted name an expression spells (`a`, `a.b.c`), or `None` for any other expression.
fn dotted_name(expr: &ruff_python_ast::Expr) -> Option<String> {
    match expr {
        ruff_python_ast::Expr::Name(n) => Some(n.id.to_string()),
        ruff_python_ast::Expr::Attribute(a) => {
            Some(format!("{}.{}", dotted_name(&a.value)?, a.attr.as_str()))
        }
        _ => None,
    }
}

/// A branch of a decorator expression ([`decorator_uses`]): its dotted name, whether it is
/// called, and its own source text.
pub type DecoratorUse = (String, bool, String);

/// What a decorator expression decorates with, by branch: a dotted name is itself (`@a.b`), a
/// call of one is what calling it returns (`@a.b(x)`), and a conditional expression is either
/// branch's (`@a() if c else b`), so it holds both. A branch of another kind (a lambda, a
/// subscript) is `None`. The text is read inside parentheses: the decorator's own may let it
/// span lines.
pub fn decorator_uses(text: &str) -> Vec<Option<DecoratorUse>> {
    use ruff_python_ast::Expr;
    fn uses(source: &str, expr: Option<&Expr>, out: &mut Vec<Option<DecoratorUse>>) {
        let written = |e: &Expr| {
            (source.get(usize::from(Ranged::start(e))..usize::from(Ranged::end(e))))
                .map(str::to_owned)
        };
        match expr {
            Some(Expr::If(i)) => {
                uses(source, Some(&i.body), out);
                uses(source, Some(&i.orelse), out);
            }
            Some(call @ Expr::Call(c)) => {
                let name = dotted_name(&c.func);
                out.push(
                    name.zip(written(call))
                        .map(|(name, text)| (name, true, text)),
                );
            }
            other => out.push(other.and_then(|e| Some((dotted_name(e)?, false, written(e)?)))),
        }
    }
    let source = format!("({text})");
    let mut out = Vec::new();
    uses(&source, parse_expression(&source).as_ref(), &mut out);
    out
}

/// How a fact read from a decorator takes a conditional one (`@a if c else b`), which decorates
/// with one branch on each path ([`decorator_uses`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Branches {
    /// The fact holds when it holds for every branch: one that makes a claim stronger (the
    /// function's result is cached, its body never runs).
    Every,
    /// The fact holds when it holds for any branch: one that leaves a claim open (the class is
    /// registered with an ABC, the first parameter may be no instance).
    Any,
}

impl Branches {
    /// Whether `holds` is true of the branches of the decorator `text` this rule takes, given
    /// each branch's dotted name, whether it is called, and its own text ([`decorator_uses`]):
    /// a branch of another kind holds nothing.
    pub fn hold(self, text: &str, mut holds: impl FnMut(&str, bool, &str) -> bool) -> bool {
        let mut holds = |branch: &Option<DecoratorUse>| {
            (branch.as_ref()).is_some_and(|(name, called, written)| holds(name, *called, written))
        };
        let uses = decorator_uses(text);
        match self {
            Self::Every => uses.iter().all(&mut holds),
            Self::Any => uses.iter().any(&mut holds),
        }
    }
}

/// Whether one of `decorators` (their source texts) decorates with a dotted name whose last
/// name is one of `names` (`staticmethod`, `abc.abstractmethod`), called or not, on the
/// branches of a conditional one that `branches` takes.
pub fn decorated_with(decorators: &[String], names: &[&str], branches: Branches) -> bool {
    let named = |name: &str| names.contains(&name.rsplit('.').next().unwrap_or(name));
    (decorators.iter())
        // A branch names none of `names` that the text does not hold.
        .filter(|d| names.iter().any(|n| d.contains(n)))
        .any(|d| branches.hold(d, |name, _, _| named(name)))
}

/// Whether the decorator text is a dotted name or a call of one: the only forms whose head,
/// the text before its first `(`, is what the decorator names.
pub fn decorator_is_plain(text: &str) -> bool {
    let dotted = |c: char| c.is_alphanumeric() || matches!(c, '_' | '.');
    text.trim().chars().all(dotted) || PLAIN_CALLS.with_borrow_mut(|known| known.is_plain(text))
}

thread_local! {
    /// The decorator texts this thread parsed for [`decorator_is_plain`].
    static PLAIN_CALLS: RefCell<PlainCalls> = RefCell::default();
}

/// Whether each of some decorator texts is plain ([`decorator_is_plain`]): each fact read from a
/// decorator asks, all those of a module together, and only a parse tells.
#[derive(Default)]
struct PlainCalls {
    by_text: HashMap<Box<str>, bool>,
    /// The bytes of the texts.
    bytes: usize,
}

impl PlainCalls {
    /// The bytes of text past which the answers are dropped: more than the decorators of a
    /// large test module have.
    const MAX_BYTES: usize = 64 * 1024;

    fn is_plain(&mut self, text: &str) -> bool {
        if let Some(plain) = self.by_text.get(text) {
            return *plain;
        }
        let plain = matches!(decorator_uses(text).as_slice(), [Some(_)]);
        if self.bytes + text.len() > Self::MAX_BYTES {
            *self = Self::default();
        }
        self.bytes += text.len();
        self.by_text.insert(text.into(), plain);
        plain
    }
}

/// The heads of the subscripts in the type expression `text` that hold, past their first
/// item, a value other than a string, `None`, or `...` (`Annotated` of `Annotated[list[str],
/// Field(max_length=3)]`, also nested), as dotted names, which only the module's names resolve.
/// Text that is no expression gives none.
pub fn subscripts_with_values(text: &str) -> Vec<String> {
    use ruff_python_ast::Expr;
    use ruff_python_ast::visitor::{Visitor, walk_expr};
    struct Finder(Vec<String>);
    impl<'a> Visitor<'a> for Finder {
        fn visit_expr(&mut self, expr: &'a Expr) {
            if let Expr::Subscript(s) = expr
                && let Expr::Tuple(t) = &*s.slice
                && (t.elts.iter().skip(1)).any(|e| {
                    !matches!(
                        e,
                        Expr::StringLiteral(_) | Expr::NoneLiteral(_) | Expr::EllipsisLiteral(_)
                    )
                })
                && let Some(head) = dotted_name(&s.value)
            {
                self.0.push(head);
            }
            walk_expr(self, expr);
        }
    }
    let Some(expr) = parse_expression(text) else {
        return Vec::new();
    };
    let mut finder = Finder(Vec::new());
    finder.visit_expr(&expr);
    finder.0
}

/// A call an annotated statement makes at a place that types what it binds, passing a length
/// cap or another asked keyword (`frozen`, [`len_cap_calls`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapCall {
    /// The callee as a dotted name (`Field`, `pydantic.conlist`).
    pub callee: String,
    /// The names the annotation subscripts on the way down to the call, outermost first
    /// (`["Optional", "Annotated"]` for `Optional[Annotated[list[str], Field(...)]]`).
    pub heads: Vec<String>,
    /// The value of the first keyword argument the call passes among the asked ones.
    pub cap: CapValue,
}

/// The value a [`CapCall`] passes as its cap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CapValue {
    /// An integer literal, `u32::MAX` for one past it.
    Int(u32),
    /// A name, which only its binding gives a value.
    Name(String),
    /// `True` or `False`.
    Bool(bool),
    /// Any other expression (`-1`, `3.0`, `limits.TAGS`, `cap()`).
    Other,
}

/// The calls of the annotated statement `text` that pass one of `keywords`, at the places that
/// type the value it binds: its value (`tags: list[str] = Field(max_length=3)`), its annotation,
/// the items of a subscript the annotation is, recursively (`Annotated[list[str],
/// Field(max_length=3)]`, `Optional[conlist(str, max_length=3)]`), and either side of a `| None`
/// union. Only a call whose callee is a dotted name counts. Text that is no annotated statement
/// gives none.
pub fn len_cap_calls(text: &str, keywords: &[&str]) -> Vec<CapCall> {
    use ruff_python_ast::{Expr, Number, Operator};
    fn walk(expr: &Expr, keywords: &[&str], heads: &mut Vec<String>, found: &mut Vec<CapCall>) {
        match expr {
            Expr::Call(call) => {
                let Some(callee) = dotted_name(&call.func) else {
                    return;
                };
                let given = (call.arguments.keywords.iter()).find(|k| {
                    k.arg
                        .as_ref()
                        .is_some_and(|a| keywords.contains(&a.as_str()))
                });
                if let Some(given) = given {
                    let cap = match &given.value {
                        Expr::NumberLiteral(n) => match &n.value {
                            Number::Int(i) => CapValue::Int(
                                (i.as_u64().and_then(|n| u32::try_from(n).ok()))
                                    .unwrap_or(u32::MAX),
                            ),
                            _ => CapValue::Other,
                        },
                        Expr::Name(n) => CapValue::Name(n.id.to_string()),
                        Expr::BooleanLiteral(b) => CapValue::Bool(b.value),
                        _ => CapValue::Other,
                    };
                    found.push(CapCall {
                        callee,
                        heads: heads.clone(),
                        cap,
                    });
                }
            }
            Expr::Subscript(s) => {
                let Some(head) = dotted_name(&s.value) else {
                    return;
                };
                heads.push(head);
                match &*s.slice {
                    Expr::Tuple(t) => (t.elts.iter()).for_each(|e| walk(e, keywords, heads, found)),
                    item => walk(item, keywords, heads, found),
                }
                heads.pop();
            }
            Expr::BinOp(b) if b.op == Operator::BitOr => {
                for (side, other) in [(&b.left, &b.right), (&b.right, &b.left)] {
                    if other.is_none_literal_expr() {
                        walk(side, keywords, heads, found);
                    }
                }
            }
            _ => {}
        }
    }
    let Some(stmt) = annotated_statement(text) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    walk(&stmt.annotation, keywords, &mut Vec::new(), &mut found);
    if let Some(value) = &stmt.value {
        walk(value, keywords, &mut Vec::new(), &mut found);
    }
    found
}

/// A base of a class statement that is a call of a dotted name making a named tuple
/// (`namedtuple("Point", "x y")`, [`tuple_bases`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TupleBase {
    /// The place of the base among the positional arguments of the class statement.
    pub index: usize,
    /// The callee as a dotted name, which only the module's names resolve.
    pub callee: String,
    /// The field names, in order, written out in the call.
    pub fields: Vec<String>,
}

/// The positional bases of the class statement `text` that call a dotted name with a type name
/// and the field names written out as one string (`"x y"`, `"x, y"`) or a list or tuple of
/// strings, and no `rename=` or `**` mapping. Which of them make a named tuple is for the
/// module's names to say. Text that is no class statement gives none.
pub fn tuple_bases(text: &str) -> Vec<TupleBase> {
    use ruff_python_ast::{Expr, Stmt};
    let Ok(parsed) = parse_module(text) else {
        return Vec::new();
    };
    let [Stmt::ClassDef(class)] = parsed.suite() else {
        return Vec::new();
    };
    let Some(arguments) = class.arguments.as_deref() else {
        return Vec::new();
    };
    let text_of = |e: &Expr| {
        e.as_string_literal_expr()
            .map(|s| s.value.to_str().to_owned())
    };
    let mut found = Vec::new();
    for (index, base) in arguments.args.iter().enumerate() {
        let Expr::Call(call) = base else {
            continue;
        };
        let [_, names] = call.arguments.args.as_ref() else {
            continue;
        };
        let keywords = &call.arguments.keywords;
        let plain = keywords
            .iter()
            .all(|k| k.arg.as_ref().is_some_and(|a| a.as_str() != "rename"));
        let fields: Option<Vec<String>> = match names {
            Expr::List(l) => l.elts.iter().map(text_of).collect(),
            Expr::Tuple(t) => t.elts.iter().map(text_of).collect(),
            names => text_of(names).map(|n| {
                (n.replace(',', " ").split_whitespace())
                    .map(str::to_owned)
                    .collect()
            }),
        };
        if let (true, Some(callee), Some(fields)) = (plain, dotted_name(&call.func), fields) {
            found.push(TupleBase {
                index,
                callee,
                fields,
            });
        }
    }
    found
}

/// The one annotated statement `text` holds.
fn annotated_statement(text: &str) -> Option<ruff_python_ast::StmtAnnAssign> {
    match parse_module(text).ok()?.suite() {
        [ruff_python_ast::Stmt::AnnAssign(stmt)] => Some(stmt.clone()),
        _ => None,
    }
}

/// Whether the annotated statement `text` binds a default that pydantic does not validate when
/// a construction leaves the field out: a value other than a call passing one of `keywords`
/// (`= ()`, `= load()`), or such a call passing `default=`, `default_factory=` or a first
/// positional argument other than `...`, without `validate_default=True`. A statement with no
/// value, and text that is no annotated statement, bind none.
pub fn unchecked_default(text: &str, keywords: &[&str]) -> bool {
    use ruff_python_ast::Expr;
    let Some(value) = annotated_statement(text).and_then(|stmt| stmt.value) else {
        return false;
    };
    let Expr::Call(call) = *value else {
        return true;
    };
    let keyword = |name: &str| {
        (call.arguments.keywords.iter())
            .find(|k| k.arg.as_ref().is_some_and(|a| a.as_str() == name))
    };
    if !keywords.iter().any(|k| keyword(k).is_some()) {
        return true;
    }
    let validated = keyword("validate_default")
        .is_some_and(|k| matches!(&k.value, Expr::BooleanLiteral(b) if b.value));
    let defaulted = keyword("default").is_some()
        || keyword("default_factory").is_some()
        || (call.arguments.args.first()).is_some_and(|a| !a.is_ellipsis_literal_expr());
    defaulted && !validated
}

/// The value of a string literal, or a boolean one as its text (`True`, `False`).
fn literal_text(value: &ruff_python_ast::Expr) -> Option<String> {
    use ruff_python_ast::Expr;
    match value {
        Expr::StringLiteral(s) => Some(s.value.to_str().to_owned()),
        Expr::BooleanLiteral(b) => Some(if b.value { "True" } else { "False" }.to_owned()),
        _ => None,
    }
}

/// What the body of a class statement binds a configuration name to, read for one key
/// ([`class_setting`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClassSetting {
    /// The body binds the name once, at its top level, to a dict display or to a call of
    /// `callee` passing keywords only, whose keys are all known and leave `key` out.
    Unset { callee: Option<String> },
    /// As [`Self::Unset`], with `key` given this string literal, or a boolean one as its text
    /// (`True`, `False`).
    Literal {
        callee: Option<String>,
        value: String,
    },
    /// Anything else: the name bound more than once or under a statement that may not run, its
    /// object changed by the body (`model_config["frozen"] = False`), bound to another
    /// expression, with a key heki cannot read (`**options`, a positional argument), or `key`
    /// given a value that is no string literal.
    Open,
}

/// The uses of `name` in the statements of a class body, for [`class_setting`]: whether one may
/// change the object the name holds under `key`. An item read, a reading method, a store or an
/// `update` of other keys written out, a `**name` argument, and an argument of a builtin
/// `reads_only` accepts change nothing. Any other use hands the object on.
struct SettingUses<'n> {
    name: &'n str,
    key: &'n str,
    reads_only: fn(&str) -> bool,
    changed: bool,
}

impl<'a> ruff_python_ast::visitor::Visitor<'a> for SettingUses<'_> {
    fn visit_annotation(&mut self, _: &'a ruff_python_ast::Expr) {}

    fn visit_expr(&mut self, expr: &'a ruff_python_ast::Expr) {
        use ruff_python_ast::{Expr, Identifier};
        let (name, key) = (self.name, self.key);
        let held = |e: &Expr| matches!(e, Expr::Name(n) if n.id.as_str() == name);
        match expr {
            Expr::Name(_) => self.changed |= held(expr),
            Expr::Subscript(item) if held(&item.value) => {
                let written = item.slice.as_string_literal_expr();
                let other = written.is_some_and(|k| k.value.to_str() != key);
                self.changed |= !(other || item.ctx.is_load());
                self.visit_expr(&item.slice);
            }
            Expr::Call(call) => {
                let (args, keywords) = (&call.arguments.args, &call.arguments.keywords);
                let mut names = keywords.iter().map(|k| k.arg.as_ref());
                match &*call.func {
                    Expr::Attribute(method) if held(&method.value) => {
                        self.changed |= match method.attr.as_str() {
                            "get" | "keys" | "values" | "items" | "copy" => false,
                            "update" => {
                                let other = |k: Option<&Identifier>| k.is_some_and(|k| k != key);
                                let others = |arg: &Expr| {
                                    arg.as_dict_expr().is_some_and(|dict| {
                                        dict.items.iter().all(|item| {
                                            (item.key.as_ref())
                                                .and_then(Expr::as_string_literal_expr)
                                                .is_some_and(|k| k.value.to_str() != key)
                                        })
                                    })
                                };
                                !(args.iter().all(others) && names.all(other))
                            }
                            _ => true,
                        };
                    }
                    func => self.visit_expr(func),
                }
                let reads = matches!(&*call.func, Expr::Name(f) if (self.reads_only)(&f.id));
                for arg in args.iter().filter(|a| !(reads && held(a))) {
                    self.visit_expr(arg);
                }
                for k in keywords
                    .iter()
                    .filter(|k| k.arg.is_some() || !held(&k.value))
                {
                    self.visit_expr(&k.value);
                }
            }
            _ => ruff_python_ast::visitor::walk_expr(self, expr),
        }
    }
}

/// What the class statement `text` (its body indented as written) binds `name` to in its body,
/// for `key` (`model_config = ConfigDict(regex_engine="python-re")`), or what the body of a
/// class `name` of no bases it defines binds `key` to (`class Config: frozen = True`). `None`
/// when the body does not bind `name` at its top level by assignment or class statement and
/// binds it nowhere else either.
/// A use of the bound object that changes none of its items leaves the binding as written;
/// `reads_only` accepts the builtins that only read an argument.
pub fn class_setting(
    text: &str,
    name: &str,
    key: &str,
    reads_only: fn(&str) -> bool,
) -> Option<ClassSetting> {
    use ruff_python_ast::visitor::Visitor;
    use ruff_python_ast::{Expr, Stmt};
    let parsed = parse_module(text).ok()?;
    let [Stmt::ClassDef(class)] = parsed.suite() else {
        return Some(ClassSetting::Open);
    };
    let binds = |target: &Expr| matches!(target, Expr::Name(n) if n.id.as_str() == name);
    let mut values = Vec::new();
    let mut elsewhere = false;
    let mut nested = Vec::new();
    let mut uses = SettingUses {
        name,
        key,
        reads_only,
        changed: false,
    };
    for stmt in &class.body {
        match stmt {
            Stmt::Assign(a) if a.targets.iter().any(binds) => {
                if a.targets.len() == 1 {
                    values.push(&*a.value);
                } else {
                    elsewhere = true;
                }
            }
            Stmt::AnnAssign(a) if binds(&a.target) => values.extend(a.value.as_deref()),
            Stmt::Assign(_) | Stmt::AnnAssign(_) | Stmt::Expr(_) => uses.visit_stmt(stmt),
            Stmt::Pass(_) => {}
            Stmt::FunctionDef(f) => elsewhere |= f.name.as_str() == name,
            Stmt::ClassDef(c) if c.name.as_str() == name => nested.push(c),
            Stmt::ClassDef(_) => {}
            // A compound statement or another kind of binding may bind the name: read it only
            // when its text never names it.
            other => {
                let range = ruff_text_size::Ranged::range(other);
                elsewhere |= text[range].contains(name);
            }
        }
    }
    // Where the body binds the name nowhere, its uses are those of a name around the class.
    let changed = uses.changed && values.len() + nested.len() > 0;
    if elsewhere || changed || values.len() + nested.len() > 1 {
        return Some(ClassSetting::Open);
    }
    if let [config] = nested.as_slice() {
        // A class of no bases with a body of plain assignments: the one binding `key` gives it,
        // as a literal. Pydantic reads the class's attributes through `dir()`, so a base may set
        // it.
        if (config.arguments.as_deref())
            .is_some_and(|a| !a.args.is_empty() || !a.keywords.is_empty())
        {
            return Some(ClassSetting::Open);
        }
        let mut given = None;
        for stmt in &config.body {
            let target = match stmt {
                Stmt::Assign(a) if a.targets.len() == 1 => (&a.targets[0], Some(&*a.value)),
                Stmt::AnnAssign(a) => (&*a.target, a.value.as_deref()),
                Stmt::Expr(_) | Stmt::Pass(_) => continue,
                _ => return Some(ClassSetting::Open),
            };
            match target {
                (Expr::Name(n), Some(value)) if n.id.as_str() == key && given.is_none() => {
                    given = Some(value);
                }
                (Expr::Name(n), _) if n.id.as_str() != key => {}
                _ => return Some(ClassSetting::Open),
            }
        }
        return Some(match given.map(literal_text) {
            None => ClassSetting::Unset { callee: None },
            Some(Some(value)) => ClassSetting::Literal {
                callee: None,
                value,
            },
            Some(None) => ClassSetting::Open,
        });
    }
    let value = values.first()?;
    let (callee, entries): (Option<String>, Vec<(Option<&Expr>, &Expr)>) = match value {
        Expr::Call(call) if call.arguments.args.is_empty() => (
            match dotted_name(&call.func) {
                Some(callee) => Some(callee),
                None => return Some(ClassSetting::Open),
            },
            (call.arguments.keywords.iter())
                .map(|k| (None::<&Expr>, &k.value))
                .collect(),
        ),
        Expr::Dict(dict) => (
            None,
            dict.items
                .iter()
                .map(|i| (i.key.as_ref(), &i.value))
                .collect(),
        ),
        _ => return Some(ClassSetting::Open),
    };
    let keys: Vec<Option<&str>> = match value {
        Expr::Call(call) => (call.arguments.keywords.iter())
            .map(|k| k.arg.as_ref().map(|a| a.as_str()))
            .collect(),
        _ => (entries.iter())
            .map(|(k, _)| {
                k.and_then(|k| k.as_string_literal_expr())
                    .map(|s| s.value.to_str())
            })
            .collect(),
    };
    if keys.iter().any(Option::is_none) {
        return Some(ClassSetting::Open);
    }
    let given = keys.iter().position(|k| *k == Some(key));
    Some(match given {
        None => ClassSetting::Unset { callee },
        Some(i) => match literal_text(entries[i].1) {
            Some(value) => ClassSetting::Literal { callee, value },
            None => ClassSetting::Open,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn len_cap_calls_read_the_places_that_type_the_value() {
        let call = |callee: &str, heads: &[&str], cap: CapValue| CapCall {
            callee: callee.to_owned(),
            heads: heads.iter().map(|h| (*h).to_owned()).collect(),
            cap,
        };
        let cases: &[(&str, Vec<CapCall>)] = &[
            (
                "tags: list[str] = Field(max_length=3)",
                vec![call("Field", &[], CapValue::Int(3))],
            ),
            (
                "tags: list[str] = pydantic.Field(default=[], max_items=2, max_length=9)",
                vec![call("pydantic.Field", &[], CapValue::Int(2))],
            ),
            (
                "tags: Annotated[list[str], Field(max_length=3)]",
                vec![call("Field", &["Annotated"], CapValue::Int(3))],
            ),
            (
                "tags: conlist(str, max_length=3)",
                vec![call("conlist", &[], CapValue::Int(3))],
            ),
            (
                "tags: t.Optional[pd.conlist(str, max_length=3)] = None",
                vec![call("pd.conlist", &["t.Optional"], CapValue::Int(3))],
            ),
            (
                "tags: None | conlist(str, max_length=3)",
                vec![call("conlist", &[], CapValue::Int(3))],
            ),
            ("tags: conlist(str, max_length=3) | list[int]", vec![]),
            (
                "tags: list[str] = Field(max_length=LIMIT)",
                vec![call("Field", &[], CapValue::Name("LIMIT".to_owned()))],
            ),
            (
                "tags: list[str] = Field(max_length=3.0)",
                vec![call("Field", &[], CapValue::Other)],
            ),
            (
                "tags: list[str] = Field(max_length=-1)",
                vec![call("Field", &[], CapValue::Other)],
            ),
            (
                "tags: list[str] = Field(max_length=4294967296)",
                vec![call("Field", &[], CapValue::Int(u32::MAX))],
            ),
            (
                "tags: list[str] = Field(max_length=99999999999999999999)",
                vec![call("Field", &[], CapValue::Int(u32::MAX))],
            ),
            ("tags: list[str] = Field(min_length=1)", vec![]),
            ("tags: list[str] = make()(max_length=3)", vec![]),
            ("tags: types()[conlist(str, max_length=3)]", vec![]),
            ("tags: list[str] = [Field(max_length=3)]", vec![]),
            ("tags = Field(max_length=3)", vec![]),
            ("tags: list[str]", vec![]),
            ("tags: list[str = (", vec![]),
        ];
        for (text, expected) in cases {
            assert_eq!(
                &len_cap_calls(text, &["max_items", "max_length"]),
                expected,
                "{text}"
            );
        }
    }

    #[test]
    fn unchecked_default_reads_the_value_and_the_specifier_keywords() {
        let cases = [
            ("tags: tuple[str, ...] = Field(max_length=3)", false),
            ("tags: tuple[str, ...] = Field(..., max_length=3)", false),
            (
                "tags: Annotated[tuple[str, ...], Field(max_length=3)]",
                false,
            ),
            (
                "tags: tuple[str, ...] = Field(default=(), max_length=3)",
                true,
            ),
            ("tags: tuple[str, ...] = Field((), max_length=3)", true),
            (
                "tags: tuple[str, ...] = Field(default_factory=load, max_length=3)",
                true,
            ),
            (
                "tags: tuple[str, ...] = Field(default_factory=load, max_length=3, validate_default=True)",
                false,
            ),
            (
                "tags: Annotated[tuple[str, ...], Field(max_length=3)] = ()",
                true,
            ),
            (
                "tags: Annotated[tuple[str, ...], Field(max_length=3)] = Field(alias=\"t\")",
                true,
            ),
            ("tags = Field(default=(), max_length=3)", false),
        ];
        for (text, expected) in cases {
            assert_eq!(
                unchecked_default(text, &["max_items", "max_length"]),
                expected,
                "{text}"
            );
        }
    }

    #[test]
    fn class_setting_reads_literals_and_a_nested_config_class() {
        let no_builtin: fn(&str) -> bool = |_| false;
        let literal = |value: &str| ClassSetting::Literal {
            callee: None,
            value: value.to_owned(),
        };
        let cases: &[(&str, Option<ClassSetting>)] = &[
            (
                "class M:\n    class Config:\n        frozen = True\n",
                Some(literal("True")),
            ),
            (
                "class M:\n    class Config:\n        \"\"\"Doc.\"\"\"\n        extra: str = \"forbid\"\n",
                Some(ClassSetting::Unset { callee: None }),
            ),
            (
                "class M:\n    class Config:\n        frozen = FROZEN\n",
                Some(ClassSetting::Open),
            ),
            (
                "class M:\n    class Config:\n        frozen = True\n        frozen = False\n",
                Some(ClassSetting::Open),
            ),
            (
                "class M:\n    class Config:\n        if x:\n            frozen = True\n",
                Some(ClassSetting::Open),
            ),
            (
                "class M:\n    class Config:\n        a = b = True\n",
                Some(ClassSetting::Open),
            ),
            (
                "class M:\n    Config = {}\n    class Config:\n        frozen = True\n",
                Some(ClassSetting::Open),
            ),
            (
                "class M:\n    class Config(Shared):\n        frozen = True\n",
                Some(ClassSetting::Open),
            ),
            (
                "class M:\n    class Config():\n        frozen = True\n",
                Some(literal("True")),
            ),
            ("class M:\n    class Other:\n        frozen = True\n", None),
            // The name of a class around the body.
            (
                "class M:\n    config: Config = Field(default_factory=Config)\n",
                None,
            ),
        ];
        for (text, expected) in cases {
            assert_eq!(
                &class_setting(text, "Config", "frozen", no_builtin),
                expected,
                "{text}"
            );
        }
        let dict = "class M:\n    model_config = {\"frozen\": False}\n";
        assert_eq!(
            class_setting(dict, "model_config", "frozen", no_builtin),
            Some(literal("False"))
        );
    }

    #[test]
    fn keyword_strings_in_values_and_annotations() {
        let found = keyword_strings(
            "name: Annotated[str, StringConstraints(pattern=r\"^(\\w)\\1$\")] = pydantic.Field(pattern=\"a\" \"b\", x=f\"{y}\")",
            "pattern",
        );
        let got: Vec<(&str, &str)> = (found.iter())
            .map(|k| (k.callee.as_str(), k.value.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                ("pydantic.Field", "ab"),
                ("StringConstraints", "^(\\w)\\1$")
            ]
        );
        assert!(keyword_strings("f()(pattern='a')\nfor", "pattern").is_empty());
        assert!(keyword_strings("f()(pattern='a')", "pattern").is_empty());
        assert!(keyword_strings("f(pattern=b'a')", "pattern").is_empty());
    }

    #[test]
    fn tuple_bases_read_the_field_names_written_out() {
        let bases = |text: &str| -> Vec<(usize, String, Vec<String>)> {
            (tuple_bases(text).into_iter())
                .map(|b| (b.index, b.callee, b.fields))
                .collect()
        };
        let xy = vec!["x".to_owned(), "y".to_owned()];
        let one = |callee: &str| vec![(0, callee.to_owned(), xy.clone())];
        let src = |args: &str| format!("class P(namedtuple({args})):\n    __slots__ = ()\n");
        assert_eq!(bases(&src("'P', 'x y'")), one("namedtuple"));
        assert_eq!(bases(&src("'P', 'x, y'")), one("namedtuple"));
        assert_eq!(
            bases(&src("'P', ['x', 'y'], defaults=[0]")),
            one("namedtuple")
        );
        assert_eq!(
            bases(&src("'P', ('x', 'y'), module='m'")),
            one("namedtuple")
        );
        assert_eq!(
            bases("class P(Mixin, collections.namedtuple('P', 'x y')):\n    pass\n"),
            vec![(1, "collections.namedtuple".to_owned(), xy.clone())]
        );
        assert!(bases(&src("'P', 'x y', rename=True")).is_empty());
        assert!(bases(&src("'P', FIELDS")).is_empty());
        assert!(bases(&src("'P', ['x', y]")).is_empty());
        assert!(bases(&src("'P', 'x y', **options")).is_empty());
        assert!(bases("class P(Base):\n    pass\n").is_empty());
        assert!(bases("class P:\n    pass\n").is_empty());
        assert!(bases("class P(f(1)):\n    pass\n").is_empty());
        assert!(bases("x = 1\n").is_empty());
        assert!(bases("class P(:\n").is_empty());
    }

    #[test]
    fn class_setting_reads_one_literal_binding() {
        let no_builtin: fn(&str) -> bool = |_| false;
        let read = |body: &str| {
            class_setting(
                &format!("class A(B):\n{body}"),
                "model_config",
                "regex_engine",
                |builtin| builtin == "len",
            )
        };
        let literal = |callee: Option<&str>, value: &str| ClassSetting::Literal {
            callee: callee.map(str::to_owned),
            value: value.to_owned(),
        };
        assert_eq!(read("    x = 1\n"), None);
        assert_eq!(
            read("    model_config = ConfigDict(regex_engine='python-re')\n"),
            Some(literal(Some("ConfigDict"), "python-re"))
        );
        assert_eq!(
            read("    model_config: ClassVar = {'regex_engine': 'rust-regex', 'frozen': True}\n"),
            Some(literal(None, "rust-regex"))
        );
        assert_eq!(
            read("    model_config = pydantic.ConfigDict(frozen=True)\n"),
            Some(ClassSetting::Unset {
                callee: Some("pydantic.ConfigDict".to_owned())
            })
        );
        assert_eq!(read("    model_config: ClassVar[ConfigDict]\n"), None);
        // A class statement of the name is read as a body of assignments; the caller decides
        // which names a class may bind (a nested `Config`).
        assert_eq!(
            read("    class model_config: ...\n"),
            Some(ClassSetting::Unset { callee: None })
        );
        for open in [
            "    model_config = ConfigDict(**base)\n",
            "    model_config = {**base}\n",
            "    model_config = ConfigDict(regex_engine=ENGINE)\n",
            "    model_config = BASE\n",
            "    model_config = ConfigDict()\n    model_config = ConfigDict()\n",
            "    model_config = other = ConfigDict()\n",
            "    if X:\n        model_config = ConfigDict()\n",
            "    def model_config(self): ...\n",
            "    model_config = {}\n    model_config['regex_engine'] = 'python-re'\n",
            "    model_config = {}\n    model_config[KEY] = 'python-re'\n",
            "    model_config = {}\n    model_config.update(regex_engine='python-re')\n",
            "    model_config = {}\n    model_config |= {'regex_engine': 'python-re'}\n",
            "    model_config = {}\n    del model_config['regex_engine']\n",
            "    model_config = {}\n    model_config.update(**OPTIONS)\n",
            "    model_config = {}\n    model_config.update(OPTIONS)\n",
            "    model_config = {}\n    model_config.update({'title': 'a', **OPTIONS})\n",
            "    model_config = {}\n    model_config.update({KEY: 'python-re'})\n",
            "    model_config = {}\n    model_config.update({'title': 'a', 'regex_engine': 'python-re'})\n",
            "    model_config = {}\n    model_config.update({'title': 'a'}, regex_engine='python-re')\n",
            "    model_config = {}\n    model_config.clear()\n",
            "    model_config = {}\n    old = model_config.pop('regex_engine')\n",
            "    model_config = {}\n    old: str = model_config.pop('regex_engine')\n",
            "    model_config = {}\n    configure(model_config)\n",
            "    model_config = {}\n    configure(config=model_config)\n",
            "    model_config = {}\n    configs = [model_config]\n",
        ] {
            assert_eq!(read(open), Some(ClassSetting::Open), "{open}");
        }
        // Another key, a read, and a change of another object leave the setting as bound.
        for kept in [
            "    model_config = {}\n    model_config['title'] = 'a'\n",
            "    model_config = {}\n    model_config.get('regex_engine')\n",
            "    model_config = {}\n    model_config.update(title='a')\n",
            "    model_config = {}\n    model_config.update({'title': 'a', 'extra': 'forbid'})\n",
            "    model_config = {}\n    other['regex_engine'] = 1\n    other.update(**model_config)\n",
            "    model_config = {}\n    size = len(model_config)\n",
            "    model_config = {}\n    title: str = model_config['title']\n",
        ] {
            let unset = ClassSetting::Unset { callee: None };
            assert_eq!(read(kept), Some(unset), "{kept}");
        }
        assert_eq!(
            read("    if X:\n        y = 1\n    pass\n    'doc'\n"),
            None
        );
        assert_eq!(
            class_setting("x = 1\n", "model_config", "regex_engine", no_builtin),
            Some(ClassSetting::Open)
        );
        assert_eq!(
            class_setting("class (:\n", "model_config", "regex_engine", no_builtin),
            None
        );
        assert_eq!(
            read("    model_config = f()(x=1)\n"),
            Some(ClassSetting::Open)
        );
        // The caller decides what the callee is.
        assert_eq!(
            read("    model_config = make()\n"),
            Some(ClassSetting::Unset {
                callee: Some("make".to_owned())
            })
        );
    }

    #[test]
    fn finds_subscripts_with_values_past_their_first_item() {
        let heads = |text: &str| subscripts_with_values(text);
        assert_eq!(
            heads("Annotated[list[str], Field(max_length=3)]"),
            ["Annotated"]
        );
        assert_eq!(
            heads("t.Annotated[t.Annotated[Session, Depends(get)], \"doc\"] | None"),
            ["t.Annotated"]
        );
        assert_eq!(heads("dict[str, Model]"), ["dict"]);
        assert!(heads("Annotated[str, \"doc\", None, ...]").is_empty());
        assert!(heads("list[str]").is_empty());
        assert!(heads("def").is_empty());
    }

    #[test]
    fn parses_one_expression() {
        assert!(matches!(
            parse_expression("a | None"),
            Some(ruff_python_ast::Expr::BinOp(_))
        ));
        assert!(parse_expression("def").is_none());
    }

    #[test]
    fn parses_standard_and_pep810_lazy_imports() {
        let src = "\
import os
lazy import json
from pathlib import Path
lazy from collections.abc import Iterable as Iter
import os.path as osp

def nested():
    import sys
";
        let parsed = parse_module(src).expect("Python 3.15 PEP 810 lazy import must parse cleanly");
        let imports = parsed.top_level_imports();
        // Only top-level statements: the import inside `nested` is not one.
        assert_eq!(imports.len(), 5);
        assert!(!imports[0].is_lazy);
        assert!(imports[1].is_lazy);
        assert_eq!(imports[1].names[0].0, "json");
        assert!(!imports[2].is_lazy);
        assert!(imports[3].is_lazy);
        assert_eq!(imports[3].module.as_deref(), Some("collections.abc"));
        assert_eq!(
            imports[3].names[0],
            ("Iterable".to_string(), Some("Iter".to_string()))
        );
        assert_eq!(
            imports[4].names[0],
            ("os.path".to_string(), Some("osp".to_string()))
        );
    }

    #[test]
    fn lines_end_at_lf_crlf_and_lone_cr() {
        let src = "a\nb\r\nc\rd";
        let index = LineIndex::from_source(src);
        let at = |c: char| index.line_col(u32::try_from(src.find(c).unwrap()).unwrap());
        assert_eq!(
            [at('a'), at('b'), at('c'), at('d')],
            [(1, 1), (2, 1), (3, 1), (4, 1)]
        );
        let texts: Vec<Option<&str>> = (0..=5).map(|l| index.line_text(src, l)).collect();
        assert_eq!(
            texts,
            [None, Some("a"), Some("b"), Some("c"), Some("d"), None]
        );
        // A final line break starts an empty last line.
        assert_eq!(LineIndex::from_source("a\r").line_text("a\r", 2), Some(""));
        assert_eq!(
            ["a\nb\r", "a\r\nb", "a\rb\n", "a"].map(line_break),
            ["\n", "\r\n", "\r", "\n"]
        );
    }

    #[test]
    fn comments_fit_at_line_ends_outside_strings_and_continuations() {
        let src = "a = f(1)\nb = 1 + \\\n    2\nc = \"\"\"x\ny\"\"\"\nd = 1  # see \\\ne = (1,\n     2)\n";
        let parsed = parse_module(src).unwrap();
        let end_of = |line: &str| u32::try_from(src.find(line).unwrap() + line.len()).unwrap();
        let fits = |line: &str| parsed.takes_comment_at(src, end_of(line));
        assert!(fits("a = f(1)"));
        assert!(
            !fits("b = 1 + \\"),
            "a comment would swallow the continuation"
        );
        assert!(!fits("c = \"\"\"x"), "the line ends inside a string");
        assert!(
            fits("d = 1  # see \\"),
            "a backslash in a comment continues nothing"
        );
        assert!(fits("e = (1,"), "comments are fine inside brackets");
        assert!(fits("y\"\"\""));
    }

    #[test]
    fn a_decorator_text_keeps_its_answer_past_the_limit_of_those_kept() {
        let long = "x".repeat(1000);
        let mut known = PlainCalls::default();
        for i in (0..100).chain(0..100) {
            let call = format!("mark.each(\"{long}\", {i})");
            let either = format!("first({i}) if c else second(\"{long}\")");
            assert!(known.is_plain(&call) && known.is_plain(&call));
            assert!(!known.is_plain(&either) && !known.is_plain(&either));
            assert!(known.bytes <= PlainCalls::MAX_BYTES);
            assert_eq!(known.by_text.get(either.as_str()), Some(&false));
        }
    }

    #[test]
    fn comment_spans_skip_hashes_inside_strings() {
        let src = "x = \"# not a comment\"  # real: one\ny = f\"{'#'}\"\n# two\n";
        let parsed = parse_module(src).unwrap();
        let texts: Vec<&str> = parsed
            .comment_spans()
            .iter()
            .map(|s| &src[s.start as usize..s.end as usize])
            .collect();
        assert_eq!(texts, vec!["# real: one", "# two"]);
    }
}
