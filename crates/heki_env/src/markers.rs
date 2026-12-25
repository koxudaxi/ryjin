//! PEP 508 environment markers (<https://peps.python.org/pep-0508/#environment-markers>) read
//! against `project.requires-python` (<https://packaging.python.org/en/latest/specifications/pyproject-toml/#requires-python>):
//! a requirement whose marker is false for every Python the project supports installs nothing.
//! Only `python_version` and `python_full_version` are known; a marker that depends on anything
//! else, or that cannot be read, is undecided and the requirement stays.
//!
//! Both sides are sets of releases, kept as spans of the PEP 440 release order (segments compared
//! as numbers, missing ones as zero). The spans also hold releases no Python has (`3.12.0.1`), so
//! the sets only ever over-approximate: an empty meet is a proof, anything else keeps the
//! requirement. A pre-release interpreter (`3.13.0rc1`) stands at its release (`3.13.0`): pip
//! checks `requires-python` on the release segments of the running Python, while the marker sees
//! the whole version.

use std::cmp::Ordering;
use std::collections::BTreeSet;

use crate::{VersionClause, VersionOp};

/// The Python releases `requires-python` admits.
#[derive(PartialEq)]
pub(crate) struct Supported {
    releases: Releases,
}

impl Supported {
    /// `None` when there is no specifier, a clause is not a plain release, or it admits nothing.
    pub(crate) fn of(spec: Option<&str>) -> Option<Self> {
        let mut releases = Releases::all();
        for clause in spec?.split(',') {
            let clause = VersionClause::parse_release(clause)?;
            // `!= 3.13.0` still admits 3.13.0rc1, which stands at 3.13.0.
            let excludes_only_finals = clause.op == VersionOp::Ne && !clause.wildcard;
            if !excludes_only_finals {
                releases = releases.meet(&admitted(&clause)?);
            }
        }
        (!releases.is_empty()).then_some(Self { releases })
    }

    /// Whether `marker` is false on every supported release. An undecided marker is not.
    pub(crate) fn never_holds(&self, marker: &str) -> bool {
        Parser::parse(marker).is_some_and(|expr| expr.can_hold().meet(&self.releases).is_empty())
    }
}

/// What a marker asks, in a form its spellings share: its comparisons all have to hold.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Conditions {
    /// The releases on which the comparisons of the Python version hold.
    releases: Releases,
    /// The other comparisons, each a variable, an operator and a text.
    others: BTreeSet<[String; 3]>,
}

impl Conditions {
    /// `None` for a marker heki cannot compare with another: one with an `or`, or with a comparison
    /// of the Python version it cannot decide.
    pub(crate) fn of(marker: &str) -> Option<Self> {
        let mut asked = Self {
            releases: Releases::all(),
            others: BTreeSet::new(),
        };
        if !marker.trim().is_empty() {
            asked.add(&Parser::parse(marker)?)?;
        }
        Some(asked)
    }

    fn add(&mut self, expr: &Expr) -> Option<()> {
        match expr {
            Expr::Or(parts) if parts.len() != 1 => return None,
            Expr::Or(parts) | Expr::And(parts) => parts.iter().try_for_each(|p| self.add(p))?,
            Expr::Compare(left, op, right) => {
                let compared = operands(left, op, right)?;
                if compared[0].starts_with("python_") {
                    self.releases = self.releases.meet(&decided(compared)?);
                } else {
                    self.others.insert(compared.map(str::to_owned));
                }
            }
        }
        Some(())
    }

    /// The conditions in an installation of an extra, on the Pythons `supported` admits.
    pub(crate) fn within(mut self, supported: Option<&Supported>) -> Self {
        self.others.retain(|[variable, ..]| variable != "extra");
        if let Some(supported) = supported {
            self.releases = self.releases.meet(&supported.releases);
        }
        self
    }
}

/// A place between two releases of the release order. Releases carry no trailing zeros, so
/// `3.12` and `3.12.0` are one release and the derived order of the segments is PEP 440's.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Cut {
    Below(Vec<u32>),
    Above(Vec<u32>),
    End,
}

impl Cut {
    fn start() -> Self {
        Self::Below(Vec::new())
    }

    fn below(release: &[u32]) -> Self {
        Self::Below(trimmed(release))
    }

    fn above(release: &[u32]) -> Self {
        Self::Above(trimmed(release))
    }

    fn order_key(&self) -> (bool, &[u32], bool) {
        match self {
            Self::Below(release) => (false, release, false),
            Self::Above(release) => (false, release, true),
            Self::End => (true, &[], false),
        }
    }

    /// The cut among releases where `python_version`, a release's first two segments, crosses
    /// this cut: below the first minor version past it, or at `release` itself when it has no
    /// segment past the minor one.
    fn of_minor_version(&self) -> Option<Self> {
        let past = |release: &[u32]| {
            let minor = release.get(1).copied().unwrap_or(0).checked_add(1)?;
            Some(Self::below(&[release.first().copied().unwrap_or(0), minor]))
        };
        match self {
            Self::Below(release) if release.len() <= 2 => Some(self.clone()),
            Self::Below(release) | Self::Above(release) => past(release),
            Self::End => Some(Self::End),
        }
    }
}

impl Ord for Cut {
    fn cmp(&self, other: &Self) -> Ordering {
        self.order_key().cmp(&other.order_key())
    }
}

impl PartialOrd for Cut {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn trimmed(release: &[u32]) -> Vec<u32> {
    let len = release
        .iter()
        .rposition(|&s| s != 0)
        .map_or(0, |last| last + 1);
    release[..len].to_vec()
}

/// The releases strictly between two cuts.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Span {
    from: Cut,
    to: Cut,
}

/// A set of releases: sorted, disjoint, non-empty spans.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Releases(Vec<Span>);

impl Releases {
    fn all() -> Self {
        Self::between(Cut::start(), Cut::End)
    }

    fn between(from: Cut, to: Cut) -> Self {
        Self::of_spans(vec![Span { from, to }])
    }

    /// The union of `spans`, in any order and possibly empty or overlapping.
    fn of_spans(mut spans: Vec<Span>) -> Self {
        spans.retain(|span| span.from < span.to);
        spans.sort_by(|a, b| a.from.cmp(&b.from));
        let mut merged: Vec<Span> = Vec::with_capacity(spans.len());
        for span in spans {
            match merged.last_mut() {
                Some(last) if span.from <= last.to => last.to = last.to.clone().max(span.to),
                _ => merged.push(span),
            }
        }
        Self(merged)
    }

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn join(&self, other: &Self) -> Self {
        Self::of_spans(self.0.iter().chain(&other.0).cloned().collect())
    }

    fn meet(&self, other: &Self) -> Self {
        let (mut spans, mut i, mut j) = (Vec::new(), 0, 0);
        while let (Some(a), Some(b)) = (self.0.get(i), other.0.get(j)) {
            spans.push(Span {
                from: a.from.clone().max(b.from.clone()),
                to: a.to.clone().min(b.to.clone()),
            });
            if a.to <= b.to {
                i += 1;
            } else {
                j += 1;
            }
        }
        Self::of_spans(spans)
    }

    fn complement(&self) -> Self {
        let froms = std::iter::once(Cut::start()).chain(self.0.iter().map(|s| s.to.clone()));
        let tos = self.0.iter().map(|s| s.from.clone()).chain([Cut::End]);
        Self::of_spans(froms.zip(tos).map(|(from, to)| Span { from, to }).collect())
    }

    /// The releases whose `python_version` (their first two segments) is in this set.
    fn of_minor_versions(&self) -> Option<Self> {
        let spans = self.0.iter().map(|span| {
            Some(Span {
                from: span.from.of_minor_version()?,
                to: span.to.of_minor_version()?,
            })
        });
        Some(Self::of_spans(spans.collect::<Option<_>>()?))
    }
}

/// The releases a clause admits; `None` when a bound past its last segment does not fit.
fn admitted(clause: &VersionClause) -> Option<Releases> {
    let at = &clause.release;
    // `at[..len]` with its last segment raised by one: the end of a prefix match.
    let past_prefix = |len: usize| {
        let mut end = at[..len].to_vec();
        let last = end.last_mut()?;
        *last = last.checked_add(1)?;
        Some(Cut::below(&end))
    };
    let point = || Releases::between(Cut::below(at), Cut::above(at));
    Some(match clause.op {
        VersionOp::Eq if clause.wildcard => {
            Releases::between(Cut::below(at), past_prefix(at.len())?)
        }
        VersionOp::Ne if clause.wildcard => {
            Releases::between(Cut::below(at), past_prefix(at.len())?).complement()
        }
        VersionOp::Eq => point(),
        VersionOp::Ne => point().complement(),
        VersionOp::Lt => Releases::between(Cut::start(), Cut::below(at)),
        VersionOp::Le => Releases::between(Cut::start(), Cut::above(at)),
        VersionOp::Gt => Releases::between(Cut::above(at), Cut::End),
        VersionOp::Ge => Releases::between(Cut::below(at), Cut::End),
        VersionOp::Compatible => Releases::between(Cut::below(at), past_prefix(at.len() - 1)?),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Open,
    Close,
    Text(String),
    Word(String),
    Operator(String),
}

fn tokens(marker: &str) -> Option<Vec<Token>> {
    let mut out = Vec::new();
    let mut chars = marker.chars().peekable();
    while let Some(&c) = chars.peek() {
        match c {
            c if c.is_whitespace() => {
                chars.next();
            }
            '(' | ')' => {
                chars.next();
                out.push(if c == '(' { Token::Open } else { Token::Close });
            }
            '\'' | '"' => {
                chars.next();
                let mut text = String::new();
                loop {
                    match chars.next()? {
                        q if q == c => break,
                        other => text.push(other),
                    }
                }
                out.push(Token::Text(text));
            }
            '<' | '>' | '=' | '!' | '~' => {
                let mut op = String::new();
                while let Some(&o) = chars.peek().filter(|o| "<>=!~".contains(**o)) {
                    op.push(o);
                    chars.next();
                }
                out.push(Token::Operator(op));
            }
            c if c.is_alphanumeric() || c == '_' || c == '.' => {
                let mut word = String::new();
                while let Some(&w) = chars
                    .peek()
                    .filter(|w| w.is_alphanumeric() || **w == '_' || **w == '.')
                {
                    word.push(w);
                    chars.next();
                }
                out.push(Token::Word(word));
            }
            _ => return None,
        }
    }
    Some(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Operand {
    Text(String),
    Variable(String),
}

#[derive(Debug, PartialEq, Eq)]
enum Expr {
    Or(Vec<Expr>),
    And(Vec<Expr>),
    Compare(Operand, String, Operand),
}

struct Parser {
    tokens: Vec<Token>,
    at: usize,
}

impl Parser {
    fn parse(marker: &str) -> Option<Expr> {
        let mut parser = Self {
            tokens: tokens(marker)?,
            at: 0,
        };
        let expr = parser.or()?;
        (parser.at == parser.tokens.len()).then_some(expr)
    }

    fn next(&mut self) -> Option<Token> {
        let token = self.tokens.get(self.at).cloned();
        self.at += usize::from(token.is_some());
        token
    }

    fn eat_word(&mut self, word: &str) -> bool {
        let found = self.tokens.get(self.at) == Some(&Token::Word(word.to_owned()));
        self.at += usize::from(found);
        found
    }

    fn or(&mut self) -> Option<Expr> {
        let mut parts = vec![self.and()?];
        while self.eat_word("or") {
            parts.push(self.and()?);
        }
        Some(Expr::Or(parts))
    }

    fn and(&mut self) -> Option<Expr> {
        let mut parts = vec![self.atom()?];
        while self.eat_word("and") {
            parts.push(self.atom()?);
        }
        Some(Expr::And(parts))
    }

    fn atom(&mut self) -> Option<Expr> {
        if self.tokens.get(self.at) == Some(&Token::Open) {
            self.at += 1;
            let inner = self.or()?;
            return (self.next()? == Token::Close).then_some(inner);
        }
        let left = self.operand()?;
        let operator = if self.eat_word("not") {
            self.eat_word("in").then(|| "not in".to_owned())?
        } else if self.eat_word("in") {
            "in".to_owned()
        } else {
            match self.next()? {
                Token::Operator(op) => op,
                _ => return None,
            }
        };
        Some(Expr::Compare(left, operator, self.operand()?))
    }

    fn operand(&mut self) -> Option<Operand> {
        match self.next()? {
            Token::Text(text) => Some(Operand::Text(text)),
            Token::Word(name) => Some(Operand::Variable(name)),
            _ => None,
        }
    }
}

impl Expr {
    /// The releases on which the marker is not false. Markers have no negation, so an undecided
    /// comparison standing for every release keeps the result an over-approximation.
    fn can_hold(&self) -> Releases {
        match self {
            Self::Or(parts) => {
                (parts.iter()).fold(Releases(Vec::new()), |r, p| r.join(&p.can_hold()))
            }
            Self::And(parts) => (parts.iter()).fold(Releases::all(), |r, p| r.meet(&p.can_hold())),
            Self::Compare(left, op, right) => {
                (operands(left, op, right).and_then(decided)).unwrap_or_else(Releases::all)
            }
        }
    }
}

/// The variable, the operator and the text of a comparison, the variable first.
fn operands<'e>(left: &'e Operand, op: &'e str, right: &'e Operand) -> Option<[&'e str; 3]> {
    match (left, right) {
        (Operand::Variable(v), Operand::Text(t)) => Some([v, op, t]),
        (Operand::Text(t), Operand::Variable(v)) => Some([v, swapped(op)?, t]),
        _ => None,
    }
}

/// The releases on which a comparison holds, or `None` when heki cannot decide it.
fn decided([variable, op, text]: [&str; 3]) -> Option<Releases> {
    // The segments the variable shows: `python_version` the major and minor version,
    // `python_full_version` the release.
    let segments = match variable {
        "python_version" => 2,
        "python_full_version" => 3,
        _ => return None,
    };
    let values = match op {
        "in" => shown_in(text, segments)?,
        // A pre-release's full version (`3.13.0rc1`) is unequal to its release and shows other
        // text, so on it `!=` and `not in` hold where they fail for the release.
        "!=" | "not in" if segments == 3 => return None,
        "not in" => shown_in(text, segments)?.complement(),
        _ => admitted(&VersionClause::parse_release(&format!("{op}{text}"))?)?,
    };
    if segments == 2 {
        values.of_minor_versions()
    } else {
        Some(values)
    }
}

/// The versions of `segments` parts whose text (`3.12`) occurs in `text`, which is what PEP 508's
/// `in` tests. A version's text has no leading zeros; its first part may start inside a run of
/// digits and its last part may end inside one. `None` for a run longer than any part fits.
fn shown_in(text: &str, segments: usize) -> Option<Releases> {
    let bytes = text.as_bytes();
    if (bytes.split(|b| !b.is_ascii_digit())).any(|run| run.len() > 9) {
        return None;
    }
    let digits_from = |at: usize| {
        let len = bytes[at..]
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .count();
        &bytes[at..at + len]
    };
    let number = |digits: &[u8]| -> Option<u32> {
        let canonical = !digits.is_empty() && (digits[0] != b'0' || digits.len() == 1);
        canonical.then(|| digits.iter().fold(0, |n, d| n * 10 + u32::from(d - b'0')))
    };
    let mut points = Vec::new();
    for start in 0..bytes.len() {
        let (mut leading, mut at) = (Vec::new(), start);
        while leading.len() + 1 < segments {
            let digits = digits_from(at);
            let Some(part) = number(digits).filter(|_| bytes.get(at + digits.len()) == Some(&b'.'))
            else {
                break;
            };
            leading.push(part);
            at += digits.len() + 1;
        }
        if leading.len() + 1 < segments {
            continue;
        }
        let digits = digits_from(at);
        for last in (1..=digits.len()).map_while(|len| number(&digits[..len])) {
            let version = [leading.as_slice(), &[last]].concat();
            points.push(Span {
                from: Cut::below(&version),
                to: Cut::above(&version),
            });
        }
    }
    Some(Releases::of_spans(points))
}

/// The operator that reads the same with its operands exchanged.
fn swapped(op: &str) -> Option<&'static str> {
    Some(match op {
        "<" => ">",
        "<=" => ">=",
        ">" => "<",
        ">=" => "<=",
        "==" => "==",
        "!=" => "!=",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markers_are_decided_over_the_supported_range() {
        let supported = Supported::of(Some(">=3.12")).unwrap();
        for (marker, never) in [
            ("python_version < '3.12'", true),
            ("python_version<'3.12'", true),
            (
                "python_version < \"3.12\" and sys_platform == 'win32'",
                true,
            ),
            ("'3.12' > python_version", true),
            ("python_version <= '3.11' or python_version < '3.9'", true),
            ("python_version >= '3.12'", false),
            ("python_version < '3.13'", false),
            ("python_version < '3.12' or sys_platform == 'win32'", false),
            ("python_full_version < '3.12.2'", false),
            ("python_full_version < '3.12.0'", true),
            ("python_full_version < '3.13.0'", false),
            ("python_version == '3.11'", true),
            ("python_version != '3.12'", false),
            ("python_version in '3.9 3.10 3.11'", true),
            ("python_version not in '3.9 3.10 3.11'", false),
            ("(python_version < '3.9')", true),
            ("python_version < '3.12' and (", false),
            ("python_version < '3.12", false),
            ("python_version < '3.12rc1'", false),
            ("extra == 'dev'", false),
            ("", false),
            ("python_version", false),
            ("python_version 'x'", false),
            ("python_version < '3.12' @", false),
            ("(python_version < '3.9'", false),
            ("(python_version < '3.9' 'x'", false),
            ("python_version not '3'", false),
            ("< < '3'", false),
            ("'3.12' ~= python_version", false),
            ("'3.1' in python_version", false),
            ("'3.12' < python_version", false),
            ("python_version < 'x'", false),
            ("'a' < 'b'", false),
            ("python_version < '3.9' or python_version <= '3.11'", true),
            ("python_version == '3.11.*'", true),
            ("python_version == '3.*'", false),
            ("python_full_version != '3.12.*'", false),
            ("python_full_version ~= '3.11.0'", true),
            ("python_version ~= '3.10'", false),
            ("python_version == '3.12.1'", true),
            ("python_version <= '3.11.5'", true),
            ("python_version >= '3.11.5'", false),
            ("python_version > '3.11.5'", false),
            ("python_version > '3.4294967295'", false),
            ("python_full_version == '3.4294967295.*'", false),
            ("python_full_version != '3.12.0rc1'", false),
            ("python_full_version != '3.12.0+local'", false),
            ("python_version < '3.12.'", false),
            ("python_version < '3..12'", false),
            ("python_full_version in '3.11.4 3.11.5'", true),
            ("python_full_version in '3.11.4 3.12.5'", false),
            ("python_full_version not in '3.12.0'", false),
            ("python_version in '03.11 3.10'", true),
            ("python_version in '3.1234'", false),
            ("python_version in '3.12'", false),
            ("python_version in '3.1234567890'", false),
            ("python_version not in '0.0'", false),
        ] {
            assert_eq!(supported.never_holds(marker), never, "{marker:?}");
        }
    }

    /// A release between the patch levels a marker names is still a release: no sample of
    /// releases decides a marker.
    #[test]
    fn markers_are_decided_between_named_releases() {
        let supported = Supported::of(Some(">=3.9,<3.10")).unwrap();
        assert!(!supported.never_holds("python_full_version > '3.9.20'"));
        assert!(!supported.never_holds("python_full_version > '3.9.4294967295'"));
        assert!(supported.never_holds("python_full_version >= '3.10'"));
        let supported = Supported::of(Some(">=3.10")).unwrap();
        assert!(supported.never_holds("python_version < '3.8'"));
        assert!(!supported.never_holds("python_version >= '3.800'"));
        let point = Supported::of(Some("==3.12.4")).unwrap();
        assert!(point.never_holds("python_version != '3.12'"));
        assert!(point.never_holds("python_full_version < '3.12.4'"));
        assert!(!point.never_holds("python_full_version >= '3.12.4'"));
    }

    /// A pre-release interpreter passes `requires-python` on its release segments, and its full
    /// version is unequal to the release and shows other text.
    #[test]
    fn pre_release_interpreters_stand_at_their_release() {
        let point = Supported::of(Some("==3.12.4")).unwrap();
        assert!(!point.never_holds("python_full_version != '3.12.4'"));
        assert!(!point.never_holds("python_full_version not in '3.12.4'"));
        assert!(!point.never_holds("python_full_version != '3.12.*'"));
        let excluded = Supported::of(Some(">=3.12,!=3.12.4")).unwrap();
        assert!(!excluded.never_holds("python_full_version == '3.12.4'"));
        let excluded = Supported::of(Some(">=3.12,!=3.12.*")).unwrap();
        assert!(excluded.never_holds("python_version == '3.12'"));
    }

    #[test]
    fn the_range_decides_which_markers_can_hold() {
        let supported = Supported::of(Some(">=3.9,<3.12")).unwrap();
        assert!(supported.never_holds("python_version >= '3.12'"));
        assert!(!supported.never_holds("python_version < '3.10'"));
        assert!(Supported::of(None).is_none());
        assert!(Supported::of(Some("not a specifier")).is_none());
        assert!(Supported::of(Some(">=3.12,<3.11")).is_none());
        assert!(Supported::of(Some(">=3.12,!=3.12.0rc1,<3.13")).is_none());
        assert!(Supported::of(Some(">=3.12.")).is_none());
        assert!(Supported::of(Some("==3.4294967295.*")).is_none());
    }
}
