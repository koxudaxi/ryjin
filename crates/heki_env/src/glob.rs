//! The glob syntax of every configured pattern: `globset`'s, with one addition. `globset` drops
//! an empty alternative (`{,.*}` matches `.x` but not the empty name), where a shell's brace
//! expansion keeps it, so `outer{,.*}` names `outer` and everything below it. A pattern with an
//! empty alternative stands for the globs it expands to.

use globset::{Glob, GlobMatcher, GlobSet, GlobSetBuilder};
use rustc_hash::FxHashMap;
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

/// How many globs one pattern may stand for. Each group with an empty alternative doubles them,
/// so a pattern of many such groups is refused instead of expanded.
pub const MAX_GLOBS: usize = 256;

/// Why a pattern does not compile.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Glob(#[from] globset::Error),
    #[error(
        "it stands for more than {MAX_GLOBS} globs: write fewer groups with an empty alternative"
    )]
    TooManyGlobs,
}

/// Whether `\` escapes the next character (as `globset` reads it; a Windows path separator
/// otherwise).
pub(crate) const BACKSLASH_ESCAPES: bool = cfg!(not(windows));

/// A pattern: the globs it stands for, one of which has to match.
#[derive(Debug, Clone)]
pub struct AnyGlob {
    /// Read once for every place holding the same pattern ([`PATTERNS`]).
    matchers: Arc<[Matcher]>,
}

/// One glob and the form it is matched in.
#[derive(Debug, Clone)]
struct Matcher {
    glob: Glob,
    form: Form,
}

#[derive(Debug, Clone)]
enum Form {
    /// A glob whose only syntax is `*`, `?` and classes of ASCII characters ([`Segments::of`]),
    /// matched without an automaton.
    Segments(Segments),
    /// Any other glob, matched by `globset`, compiled once for every pattern holding it
    /// ([`shared_matcher`]).
    Compiled(Arc<GlobMatcher>),
}

/// Matchers compiled from the same globs match the same names.
impl PartialEq for AnyGlob {
    fn eq(&self, other: &Self) -> bool {
        self.globs().eq(other.globs())
    }
}

impl Eq for AnyGlob {}

impl AnyGlob {
    pub fn new(pattern: &str) -> Result<Self, Error> {
        let lock = || PATTERNS.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(matchers) = lock().get(pattern) {
            return Ok(Self {
                matchers: Arc::clone(matchers),
            });
        }
        // Read outside the lock, as a glob is compiled ([`shared_matcher`]).
        let matchers: Arc<[Matcher]> = (globs(pattern)?.into_iter())
            .map(|glob| {
                let form = match Segments::of(glob.glob()) {
                    Some(segments) => Form::Segments(segments),
                    None => Form::Compiled(shared_matcher(&glob)),
                };
                Matcher { glob, form }
            })
            .collect();
        Ok(Self {
            matchers: keep(&mut lock(), pattern, matchers, MAX_SHARED),
        })
    }

    pub fn is_match(&self, name: &str) -> bool {
        self.matchers.iter().any(|m| m.form.is_match(name))
    }

    pub fn globs(&self) -> impl Iterator<Item = &Glob> {
        self.matchers.iter().map(|m| &m.glob)
    }
}

impl Form {
    fn is_match(&self, name: &str) -> bool {
        match self {
            Self::Segments(segments) => segments.is_match(name),
            Self::Compiled(glob) => matches_here(glob, name),
        }
    }
}

/// The globs of several patterns, matched together as one `globset` set of them matches them. A
/// glob whose matches all start with a dotted head (`pkg.Model.` of `pkg.Model._[!_]*`) is tried
/// only on the names that start with it, found from the dots of the name: a set compiles its
/// globs into one automaton, which takes long to build and to run for thousands of globs. Only
/// the globs without a head go into sets. A glob that several patterns hold is matched once.
#[derive(Debug)]
pub struct GlobIndex {
    /// The globs with a dotted head, by it, each with its numbers.
    headed: FxHashMap<Box<str>, Vec<(Vec<usize>, Form)>>,
    /// The globs without one, [`GLOBS_IN_A_SET`] in each set but the last.
    sets: Vec<GlobSet>,
    /// The numbers of each glob of `sets`.
    numbers: Vec<Vec<usize>>,
}

/// `globset` refuses a set whose automaton is too large, which some thousands of globs reach.
const GLOBS_IN_A_SET: usize = 2048;

impl GlobIndex {
    /// The globs of `patterns` ([`AnyGlob::globs`]), numbered from 0 in their order. A set of
    /// those without a head can still be too large to build.
    pub fn new<'p>(
        patterns: impl IntoIterator<Item = &'p AnyGlob>,
    ) -> Result<Self, globset::Error> {
        let mut distinct: Vec<(&Matcher, Vec<usize>)> = Vec::new();
        let mut places: FxHashMap<&str, usize> = FxHashMap::default();
        let matchers = patterns.into_iter().flat_map(|p| p.matchers.iter());
        for (number, m) in matchers.enumerate() {
            let place = *places.entry(m.glob.glob()).or_insert_with(|| {
                distinct.push((m, Vec::new()));
                distinct.len() - 1
            });
            distinct[place].1.push(number);
        }
        let mut headed: FxHashMap<Box<str>, Vec<(Vec<usize>, Form)>> = FxHashMap::default();
        let (mut headless, mut numbers) = (Vec::new(), Vec::new());
        for (m, numbers_of_glob) in distinct {
            match dotted_head(m.glob.glob()) {
                Some(head) => {
                    (headed.entry(head.into()).or_default()).push((numbers_of_glob, m.form.clone()))
                }
                None => {
                    headless.push(&m.glob);
                    numbers.push(numbers_of_glob);
                }
            }
        }
        let set_of = |globs: &[&Glob]| {
            let mut set = GlobSetBuilder::new();
            globs.iter().for_each(|&glob| {
                set.add(glob.clone());
            });
            set.build()
        };
        Ok(Self {
            headed,
            sets: (headless.chunks(GLOBS_IN_A_SET))
                .map(set_of)
                .collect::<Result<_, _>>()?,
            numbers,
        })
    }

    pub fn is_empty(&self) -> bool {
        self.headed.is_empty() && self.sets.is_empty()
    }

    /// The numbers of the globs matching `name`, ascending.
    pub fn matches(&self, name: &str) -> Vec<usize> {
        let mut found = Vec::new();
        if !self.headed.is_empty() {
            for (dot, _) in name.match_indices('.') {
                let globs = self.headed.get(&name[..=dot]).into_iter().flatten();
                found.extend((globs.filter(|(_, form)| form.is_match(name))).flat_map(|(n, _)| n));
            }
        }
        for (set, numbers) in self.sets.iter().zip(self.numbers.chunks(GLOBS_IN_A_SET)) {
            found.extend(set.matches(name).into_iter().flat_map(|g| &numbers[g]));
        }
        found.sort_unstable();
        found
    }
}

/// The text of `glob` up to the last dot before its first character `globset` may read as syntax
/// or a separator: every name it matches starts with that text. `None` when the text holds no
/// dot.
fn dotted_head(glob: &str) -> Option<&str> {
    let literal = glob.find(['*', '?', '[', ']', '{', '}', ',', '\\', '/']);
    let literal = literal.map_or(glob, |at| &glob[..at]);
    literal.rfind('.').map(|dot| &glob[..=dot])
}

/// A glob whose syntax is at most `*`, `?` and classes of ASCII characters: the segments between
/// its stars. `globset` (default options, as [`Glob::new`] sets them) matches such a glob as the
/// regex `^segment(.*segment)*$` without Unicode: `.`, `?` and a class match one byte, a newline
/// too, a negated class every byte it does not list (each byte of a character outside ASCII
/// too), no separator is literal and case counts. A run of stars is one star there: `**` is the
/// recursive form only next to a `/`, which a glob of this form does not hold.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Segments {
    /// The segment before the first star, the whole glob without one.
    first: Segment,
    /// The segment after each star.
    rest: Box<[Segment]>,
}

/// The text between two stars: one matcher per byte of the names it matches.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Segment(Box<[Byte]>);

/// What one byte of a name has to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Byte {
    /// A byte of a literal character.
    Is(u8),
    /// A class: one of the ASCII bytes `ascii` holds (bit `b` for the byte `b`), or with
    /// `negated` any other byte. `?` is the negated empty class.
    In { ascii: u128, negated: bool },
}

/// The characters that leave a glob to `globset`: its syntax besides `*`, `?` and a class (an
/// escape, a group and the comma separating its alternatives, a `]` closing no class), and the
/// path separators that give `**` another meaning and that `globset` rewrites in a name on
/// Windows.
const COMPILED_ONLY: [char; 6] = [']', '{', '}', ',', '\\', '/'];

impl Segments {
    /// The segments of `glob`, or `None` when it needs `globset`.
    fn of(glob: &str) -> Option<Self> {
        let mut segments = Vec::new();
        let mut segment = Vec::new();
        let mut chars = glob.chars();
        while let Some(c) = chars.next() {
            match c {
                '*' => segments.push(Segment(std::mem::take(&mut segment).into())),
                '?' => segment.push(Byte::In {
                    ascii: 0,
                    negated: true,
                }),
                '[' => segment.push(class(&mut chars)?),
                c if COMPILED_ONLY.contains(&c) => return None,
                c => segment.extend(c.encode_utf8(&mut [0; 4]).bytes().map(Byte::Is)),
            }
        }
        segments.push(Segment(segment.into()));
        let first = segments.remove(0);
        Some(Self {
            first,
            rest: segments.into(),
        })
    }

    fn is_match(&self, name: &str) -> bool {
        let name = name.as_bytes();
        let Some((last, middle)) = self.rest.split_last() else {
            return name.len() == self.first.0.len() && self.first.starts(name);
        };
        if !self.first.starts(name) {
            return false;
        }
        let mut tail = &name[self.first.0.len()..];
        // The leftmost place of each middle segment leaves the most text for the segments after
        // it.
        for segment in middle {
            let Some(at) = segment.find(tail) else {
                return false;
            };
            tail = &tail[at + segment.0.len()..];
        }
        tail.len() >= last.0.len() && last.starts(&tail[tail.len() - last.0.len()..])
    }
}

/// The class after a `[` (`[a-z]`, `[!_]`, `[]a]`), its members read as `globset` reads them, and
/// `chars` moved past its `]`. `None` for a class with a character outside ASCII, a `[` (a POSIX
/// class such as `[[:alpha:]]`), a path separator, or text `globset` rejects.
fn class(chars: &mut std::str::Chars<'_>) -> Option<Byte> {
    let negated = chars.as_str().starts_with(['!', '^']);
    if negated {
        chars.next();
    }
    let mut ranges: Vec<(u8, u8)> = Vec::new();
    let mut first = true;
    // A `-` after a member makes a range of it with the next member.
    let mut in_range = false;
    loop {
        let c = chars.next()?;
        if !c.is_ascii() || matches!(c, '[' | '\\' | '/') {
            return None;
        }
        let c = c as u8;
        match c {
            b']' if !first => break,
            b'-' if !first && !in_range => in_range = true,
            c if in_range => {
                // `globset` sets the end of the last range, also one a range ended before
                // (`[a-c-e]` is `[a-e]`).
                let last = ranges.last_mut()?;
                if c < last.0 {
                    return None;
                }
                last.1 = c;
                in_range = false;
            }
            c => ranges.push((c, c)),
        }
        first = false;
    }
    if in_range {
        ranges.push((b'-', b'-'));
    }
    let ascii = (ranges.iter())
        .flat_map(|&(start, end)| start..=end)
        .fold(0, |set, b| set | (1u128 << b));
    Some(Byte::In { ascii, negated })
}

impl Byte {
    fn matches(self, b: u8) -> bool {
        match self {
            Self::Is(is) => b == is,
            Self::In { ascii, negated } => (b < 128 && ascii & (1u128 << b) != 0) != negated,
        }
    }
}

impl Segment {
    /// Whether `bytes` starts with bytes the segment matches.
    fn starts(&self, bytes: &[u8]) -> bool {
        bytes.len() >= self.0.len() && self.0.iter().zip(bytes).all(|(m, &b)| m.matches(b))
    }

    /// Where the leftmost bytes of `bytes` the segment matches start.
    fn find(&self, bytes: &[u8]) -> Option<usize> {
        (0..=bytes.len().checked_sub(self.0.len())?).find(|&at| self.starts(&bytes[at..]))
    }
}

/// How many patterns [`PATTERNS`] keeps, and how many compiled globs [`shared_matcher`] keeps:
/// past it, a table starts over (what is in use stays with the patterns holding it), so a long
/// session that reloads its configuration keeps no more than this.
const MAX_SHARED: usize = 4096;

/// The patterns read so far, by their text: the contracts read one configured pattern in several
/// places, and the rules of a run read the configuration again.
static PATTERNS: LazyLock<Mutex<HashMap<String, Arc<[Matcher]>>>> = LazyLock::new(Mutex::default);

/// The globs compiled so far, by their text.
static SHARED: LazyLock<Mutex<HashMap<String, Arc<GlobMatcher>>>> = LazyLock::new(Mutex::default);

/// The matcher of `glob`, compiled once for every pattern holding the same glob: the contracts
/// read one configured pattern in several places.
fn shared_matcher(glob: &Glob) -> Arc<GlobMatcher> {
    let lock = || SHARED.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(found) = lock().get(glob.glob()) {
        return Arc::clone(found);
    }
    // Compiled outside the lock: another thread may compile the same glob meanwhile, and the
    // first one kept is shared.
    let compiled = Arc::new(glob.compile_matcher());
    keep(&mut lock(), glob.glob(), compiled, MAX_SHARED)
}

/// The copies of the shared matchers a thread used, by the address of the shared one. Each
/// copy holds the shared one, so that no other matcher takes its address while it is kept.
type Copies = HashMap<usize, (Arc<GlobMatcher>, GlobMatcher)>;

thread_local! {
    /// This thread's copies of the shared matchers ([`matches_here`]).
    static COPIES: RefCell<Copies> = RefCell::new(HashMap::new());
}

/// Whether the shared matcher `glob` matches `name`, matched by this thread's copy of it. A
/// matcher keeps the scratch space of its automaton for the first thread that used it. Another
/// thread takes one the others put back, or makes a new one when they hold them all, which
/// costs more than the match. A copy has scratch space of its own.
fn matches_here(glob: &Arc<GlobMatcher>, name: &str) -> bool {
    COPIES.with_borrow_mut(|copies| copy_in(copies, glob, MAX_SHARED).is_match(name))
}

/// The copy of `glob` in `copies`, made when it holds none, emptying it first when it holds
/// `max` copies.
fn copy_in<'c>(copies: &'c mut Copies, glob: &Arc<GlobMatcher>, max: usize) -> &'c GlobMatcher {
    let at = Arc::as_ptr(glob) as usize;
    if copies.len() >= max && !copies.contains_key(&at) {
        copies.clear();
    }
    let made = || (Arc::clone(glob), GlobMatcher::clone(glob));
    &copies.entry(at).or_insert_with(made).1
}

/// Keep `compiled` as the value of `text` in `shared` unless it holds one, emptying it first
/// when it holds `max`, and return the value kept.
fn keep<T: ?Sized>(
    shared: &mut HashMap<String, Arc<T>>,
    text: &str,
    compiled: Arc<T>,
    max: usize,
) -> Arc<T> {
    if let Some(found) = shared.get(text) {
        return Arc::clone(found);
    }
    if shared.len() >= max {
        shared.clear();
    }
    shared.insert(text.to_owned(), Arc::clone(&compiled));
    compiled
}

/// A key of `per-file-ignores`: a pattern, or with a leading `!` every name the pattern does not
/// match, as in Ruff. Only the first `!` negates (`!!x` is every name but `!x`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileSelector {
    negated: bool,
    glob: AnyGlob,
}

impl FileSelector {
    pub fn new(key: &str) -> Result<Self, Error> {
        let (negated, pattern) = key
            .strip_prefix('!')
            .map_or((false, key), |rest| (true, rest));
        Ok(Self {
            negated,
            glob: AnyGlob::new(pattern)?,
        })
    }

    pub fn is_match(&self, name: &str) -> bool {
        self.glob.is_match(name) != self.negated
    }
}

/// The globs `pattern` stands for. Compiling a matcher of one panics when its regex is too large;
/// a set reports that when it is built, so a set takes the globs themselves.
pub fn globs(pattern: &str) -> Result<Vec<Glob>, Error> {
    let expanded = expand(pattern).ok_or(Error::TooManyGlobs)?;
    Ok(expanded
        .iter()
        .map(|glob| Glob::new(glob))
        .collect::<Result<_, _>>()?)
}

/// Add the globs of `pattern` to `set`.
pub fn add_to_set(set: &mut GlobSetBuilder, pattern: &str) -> Result<(), Error> {
    for glob in globs(pattern)? {
        set.add(glob);
    }
    Ok(())
}

/// The names `pattern` lists, each as the patterns without a `{...}` group it is written out
/// as, the same alternatives [`globs`] gives `globset` to match. A group without an empty
/// alternative lists one name per alternative (`Base.{a,c}` lists `Base.a` and `Base.c`,
/// `pkg.{a.Base,a.Sub}` lists `pkg.a.Base` and `pkg.a.Sub`). A group with one is one name and its
/// extensions, written out with the name first (`m:f{,.*}` is `m:f` and `m:f.*`). `None` for
/// text `globset` rejects (an unclosed group or class), and when it stands for more than
/// [`MAX_GLOBS`] patterns.
pub fn alternatives(pattern: &str) -> Option<Vec<Vec<String>>> {
    let mut at = 0;
    let alternatives = parse(pattern, &mut at, false)?;
    let sequence: Vec<Piece<'_>> = alternatives.into_iter().flatten().collect();
    write_out(&sequence)
}

fn write_out(sequence: &[Piece<'_>]) -> Option<Vec<Vec<String>>> {
    let mut done = vec![vec![String::new()]];
    for piece in sequence {
        let options = match piece {
            Piece::Text(text) => vec![vec![(*text).to_owned()]],
            Piece::Group(alternatives) => {
                let mut names = Vec::new();
                for alternative in alternatives {
                    names.extend(write_out(alternative)?);
                }
                if names.iter().flatten().any(String::is_empty) {
                    let mut forms: Vec<String> = names.into_iter().flatten().collect();
                    forms.sort_by_key(|form| !form.is_empty());
                    forms.dedup();
                    vec![forms]
                } else {
                    names
                }
            }
        };
        let count = |names: &[Vec<String>]| names.iter().map(Vec::len).sum::<usize>();
        if count(&done) * count(&options) > MAX_GLOBS {
            return None;
        }
        done = (done.iter())
            .flat_map(|head| options.iter().map(move |tail| joined(head, tail)))
            .collect();
    }
    Some(done)
}

/// The forms of a name followed by a name: each form of `head` followed by each of `tail`.
fn joined(head: &[String], tail: &[String]) -> Vec<String> {
    (head.iter())
        .flat_map(|h| tail.iter().map(move |t| format!("{h}{t}")))
        .collect()
}

/// The patterns without an empty alternative that `pattern` stands for: the pattern itself
/// unless a `{...}` group has one. Text `globset` rejects (an unclosed group or class) is
/// returned as it is, for `globset` to report. `None` when it stands for more than
/// [`MAX_GLOBS`].
fn expand(pattern: &str) -> Option<Vec<String>> {
    if !pattern.contains('{') {
        return Some(vec![pattern.to_owned()]);
    }
    let mut at = 0;
    let Some(alternatives) = parse(pattern, &mut at, false) else {
        return Some(vec![pattern.to_owned()]);
    };
    // Outside a group a comma separates nothing, so the pattern is one sequence.
    let sequence: Vec<Piece<'_>> = alternatives.into_iter().flatten().collect();
    render(&sequence)
}

enum Piece<'p> {
    Text(&'p str),
    /// The alternatives of a `{...}` group.
    Group(Vec<Vec<Piece<'p>>>),
}

/// The alternatives of a pattern (one when `in_group` is false) or of a group up to its `}`;
/// `None` for an unbalanced brace or an unclosed class.
fn parse<'p>(text: &'p str, at: &mut usize, in_group: bool) -> Option<Vec<Vec<Piece<'p>>>> {
    let mut alternatives = Vec::new();
    let mut sequence = Vec::new();
    let mut start = *at;
    loop {
        let rest = &text[*at..];
        let Some(c) = rest.chars().next() else {
            if in_group {
                return None;
            }
            sequence.push(Piece::Text(&text[start..]));
            alternatives.push(sequence);
            return Some(alternatives);
        };
        match c {
            '\\' if BACKSLASH_ESCAPES => {
                *at += 1 + rest[1..].chars().next().map_or(0, char::len_utf8);
            }
            '[' => *at += class_len(rest)?,
            '{' => {
                sequence.push(Piece::Text(&text[start..*at]));
                *at += 1;
                sequence.push(Piece::Group(parse(text, at, true)?));
                start = *at;
            }
            ',' | '}' if in_group => {
                sequence.push(Piece::Text(&text[start..*at]));
                alternatives.push(std::mem::take(&mut sequence));
                *at += 1;
                start = *at;
                if c == '}' {
                    return Some(alternatives);
                }
            }
            '}' => return None,
            _ => *at += c.len_utf8(),
        }
    }
}

/// The length of the character class at the start of `rest` (`[a-z]`, `[!a]`, `[]a]`); `None`
/// when it is not closed.
pub(crate) fn class_len(rest: &str) -> Option<usize> {
    let body = rest[1..].strip_prefix(['!', '^']).unwrap_or(&rest[1..]);
    let body = body.strip_prefix(']').unwrap_or(body);
    let end = body.find(']')?;
    Some(rest.len() - body.len() + end + 1)
}

/// The patterns a sequence stands for: each group with an empty alternative gives one pattern
/// without it and one with the other alternatives.
/// `None` as soon as they are more than [`MAX_GLOBS`].
fn render(sequence: &[Piece<'_>]) -> Option<Vec<String>> {
    let mut done = vec![String::new()];
    for piece in sequence {
        let options = match piece {
            Piece::Text(text) => vec![(*text).to_owned()],
            Piece::Group(alternatives) => group_options(alternatives)?,
        };
        if done.len() * options.len() > MAX_GLOBS {
            return None;
        }
        done = (done.iter())
            .flat_map(|head| options.iter().map(move |option| format!("{head}{option}")))
            .collect();
    }
    Some(done)
}

fn group_options(alternatives: &[Vec<Piece<'_>>]) -> Option<Vec<String>> {
    let mut all = Vec::new();
    for alternative in alternatives {
        all.extend(render(alternative)?);
        if all.len() > MAX_GLOBS {
            return None;
        }
    }
    if all.iter().all(|a| !a.is_empty()) {
        return Some(vec![format!("{{{}}}", all.join(","))]);
    }
    let present: Vec<String> = all.into_iter().filter(|a| !a.is_empty()).collect();
    Some(match present.len() {
        0 => vec![String::new()],
        1 => vec![String::new(), present[0].clone()],
        _ => vec![String::new(), format!("{{{}}}", present.join(","))],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_alternatives_expand_and_other_patterns_stay() {
        for (pattern, expanded) in [
            ("pkg:f", vec!["pkg:f"]),
            ("a{b,c}d", vec!["a{b,c}d"]),
            ("a{,.*}", vec!["a", "a.*"]),
            ("a{.*,}", vec!["a", "a.*"]),
            ("a{,b,c}", vec!["a", "a{b,c}"]),
            ("a{}", vec!["a"]),
            ("{,a}{,b}", vec!["", "b", "a", "ab"]),
            ("x{a{,b},c}", vec!["x{a,ab,c}"]),
            ("x{y,{,z}}", vec!["x", "x{y,z}"]),
            ("a[{,]b", vec!["a[{,]b"]),
            ("a[!]{,]b", vec!["a[!]{,]b"]),
            ("é{,ü}", vec!["é", "éü"]),
        ] {
            let expanded: Vec<String> = expanded.into_iter().map(str::to_owned).collect();
            assert_eq!(expand(pattern), Some(expanded), "{pattern}");
        }
    }

    #[test]
    fn alternatives_list_names_with_their_extensions() {
        for (pattern, written) in [
            ("pkg.f", vec![vec!["pkg.f"]]),
            (
                "pkg.{a.Base,a.Sub}",
                vec![vec!["pkg.a.Base"], vec!["pkg.a.Sub"]],
            ),
            ("x{a{,b},c}", vec![vec!["xa", "xab"], vec!["xc"]]),
            ("m:f{.*,}", vec![vec!["m:f", "m:f.*"]]),
            ("x{y,{,z}}", vec![vec!["x", "xy", "xz"]]),
            ("a{,}", vec![vec!["a"]]),
            ("{a,b}{,.*}", vec![vec!["a", "a.*"], vec!["b", "b.*"]]),
        ] {
            let written: Vec<Vec<String>> = (written.into_iter())
                .map(|forms| forms.into_iter().map(str::to_owned).collect())
                .collect();
            assert_eq!(alternatives(pattern), Some(written), "{pattern}");
        }
        assert_eq!(alternatives("x{a"), None);
        assert_eq!(alternatives(&"{a,b}".repeat(9)), None);
        assert_eq!(alternatives(&"{,a}".repeat(9)), None);
    }

    #[cfg(not(windows))]
    #[test]
    fn an_escaped_brace_opens_no_group() {
        assert_eq!(expand("a\\{,b"), Some(vec!["a\\{,b".to_owned()]));
        assert_eq!(
            expand("a\\{{,b}"),
            Some(vec!["a\\{".to_owned(), "a\\{b".to_owned()])
        );
    }

    #[test]
    fn unbalanced_patterns_are_left_to_the_glob_parser() {
        for pattern in [
            "a{,b", "a},b", "a{,b}}", "}a{,b}", "a[{,b", "a{b[,c}", "a{,\\",
        ] {
            assert_eq!(expand(pattern), Some(vec![pattern.to_owned()]), "{pattern}");
        }
    }

    #[test]
    fn a_pattern_with_an_empty_alternative_matches_the_name_and_what_follows() {
        let any = AnyGlob::new("outer{,.*}").unwrap();
        assert!(any.is_match("outer") && any.is_match("outer.<locals>.inner"));
        assert!(!any.is_match("outers") && !any.is_match("other"));
        assert_eq!(any.globs().count(), 2);
        let mut set = GlobSetBuilder::new();
        add_to_set(&mut set, "a{,b}").unwrap();
        assert!(set.build().unwrap().is_match("a"));
        assert!(AnyGlob::new("a{,b").is_err());
    }

    /// Every text of up to `len` of `parts`, one after another.
    fn texts(parts: &[&str], len: usize) -> Vec<String> {
        let mut all = vec![String::new()];
        let mut longest = vec![String::new()];
        for _ in 0..len {
            longest = (longest.iter())
                .flat_map(|text| parts.iter().map(move |part| format!("{text}{part}")))
                .collect();
            all.extend(longest.iter().cloned());
        }
        all
    }

    /// Whether `segments` matches every one of `names` as `globset` matches it with `glob`.
    fn agrees(segments: &Segments, glob: &str, names: &[String]) {
        let compiled = Glob::new(glob).unwrap().compile_matcher();
        for name in names {
            let expected = compiled.is_match(name);
            assert_eq!(segments.is_match(name), expected, "{glob:?} {name:?}");
        }
    }

    #[test]
    fn globs_of_stars_and_classes_match_the_names_globset_matches() {
        let names = texts(&["a", "b", "_", ".", "é", "\n", "/", "\\"], 3);
        let parts = ["a", "_", "*", "é", "?", "[!_]", "[a-b]", "[]é]", "/", "]"];
        let mut segment_globs = 0;
        for glob in texts(&parts, 4) {
            if let Some(segments) = Segments::of(&glob) {
                segment_globs += 1;
                agrees(&segments, &glob, &names);
            }
        }
        // Every glob of the first seven parts: the class of a character outside ASCII, a path
        // separator and a `]` closing no class leave a glob to `globset`.
        assert_eq!(segment_globs, 1 + 7 + 7 * 7 + 7 * 7 * 7 + 7 * 7 * 7 * 7);
    }

    #[test]
    fn classes_hold_the_members_globset_reads() {
        let names = texts(&["a", "b", "c", "-", "]", "!", "^", "[", "_", "é"], 2);
        // The regex of a glob ends with its last class unless it ends with a literal `]`.
        let one_class =
            |glob: &Glob| glob.regex().ends_with("]$") && !glob.regex().ends_with("\\]$");
        for body in texts(&["a", "c", "-", "]", "!", "^", "[", "é"], 4) {
            let glob = format!("[{body}]");
            let segments = Segments::of(&glob);
            // A `[` in the body opens a second class or a POSIX one, or is a member.
            if !body.contains('[') {
                let ascii = !body.contains('é');
                let expected = ascii && Glob::new(&glob).is_ok_and(|glob| one_class(&glob));
                assert_eq!(segments.is_some(), expected, "{glob:?}");
            }
            if let Some(segments) = segments {
                agrees(&segments, &glob, &names);
            }
        }
        for glob in [
            "[!_]", "[^_]", "[a-c]", "[]a]", "[!]a]", "[-a]", "[a-]", "[a-c-e]", "[!-]",
        ] {
            assert!(Segments::of(glob).is_some(), "{glob:?}");
        }
        // A POSIX class, a character outside ASCII, and text `globset` rejects.
        for glob in ["[[:alpha:]]", "[!é]", "[a", "[]", "[c-a]", "[b-c-a]"] {
            assert!(Segments::of(glob).is_none(), "{glob:?}");
        }
    }

    #[test]
    fn patterns_with_other_syntax_match_as_globset_matches_them() {
        let names = [
            "", "a", "_a", "__a", "a.b", "b", "{a}", "a,b", "a/b", "?", "a]",
        ];
        for pattern in [
            "*", "_[!_]*", "a?", "{a,b}", "a{,.*}", "[ab]*", "\\{a\\}", "a,b", "a/*", "**/b", "a]",
        ] {
            let any = AnyGlob::new(pattern).unwrap();
            for name in names {
                let expected = globs(pattern)
                    .unwrap()
                    .iter()
                    .any(|glob| glob.compile_matcher().is_match(name));
                assert_eq!(any.is_match(name), expected, "{pattern:?} {name:?}");
            }
        }
    }

    #[test]
    fn a_pattern_is_read_once_and_a_glob_compiled_once_for_every_place_holding_it() {
        let compiled = |any: &AnyGlob| -> Vec<Arc<GlobMatcher>> {
            (any.matchers.iter())
                .filter_map(|m| match &m.form {
                    Form::Compiled(glob) => Some(Arc::clone(glob)),
                    Form::Segments(_) => None,
                })
                .collect()
        };
        let one = compiled(&AnyGlob::new("a{,{b,c}*}").unwrap());
        let two = compiled(&AnyGlob::new("b{{b,c}*,}").unwrap());
        let three = compiled(&AnyGlob::new("a{b,c}*").unwrap());
        assert_eq!(one.len(), 1);
        assert!(!Arc::ptr_eq(&one[0], &two[0]) && Arc::ptr_eq(&one[0], &three[0]));
        let read = |pattern: &str| AnyGlob::new(pattern).unwrap().matchers;
        assert!(Arc::ptr_eq(&read("x.{a,b}"), &read("x.{a,b}")));
        let mut shared = HashMap::new();
        let first = Arc::new(Glob::new("[a]").unwrap().compile_matcher());
        let kept = keep(&mut shared, "[a]", Arc::clone(&first), 1);
        assert!(Arc::ptr_eq(&kept, &first));
        let again = Arc::new(Glob::new("[a]").unwrap().compile_matcher());
        assert!(Arc::ptr_eq(&keep(&mut shared, "[a]", again, 1), &first));
        let other = Arc::new(Glob::new("[b]").unwrap().compile_matcher());
        keep(&mut shared, "[b]", other, 1);
        assert_eq!(shared.keys().collect::<Vec<_>>(), ["[b]"]);
    }

    #[test]
    fn an_index_finds_the_globs_a_set_of_them_finds() {
        let parts = [
            "a", ".", "b.", "*", "?", "[!_]", "_", "{,.*}", "{a,b}", "\\.",
        ];
        let patterns: Vec<AnyGlob> = (texts(&parts, 3).iter())
            .map(|text| AnyGlob::new(text).unwrap())
            .collect();
        let index = GlobIndex::new(&patterns).unwrap();
        assert!(!index.headed.is_empty() && !index.sets.is_empty());
        let mut set = GlobSetBuilder::new();
        for glob in patterns.iter().flat_map(AnyGlob::globs) {
            set.add(glob.clone());
        }
        let set = set.build().unwrap();
        let mut names = texts(&["a", "b", ".", "_"], 5);
        names.extend(["a.é", "a.\n", "b.a.b.", ".a"].map(str::to_owned));
        // A set reads `..` as a path to a parent directory, without a file name or extension,
        // which a glob ending in `.` needs there: no module, qualname or attribute is `..`.
        names.retain(|name| name != "..");
        for name in &names {
            assert_eq!(index.matches(name), set.matches(name), "{name:?}");
        }
        assert!(GlobIndex::new([]).unwrap().is_empty());
    }

    /// Each number an index finds is one that the pattern's own matcher finds, for globs that
    /// repeat, with a head and without, and more of them than one set holds.
    #[test]
    fn an_index_finds_what_each_pattern_finds_by_itself() {
        let texts: Vec<String> = (0..3000)
            .flat_map(|i| {
                let n = i % 2500;
                [
                    format!("*.m{n}.*"),
                    format!("pkg.m{n}.?*"),
                    format!("m{n}*"),
                ]
            })
            .chain(["*", "*.m7.*", "pkg.*", "*", "pkg.*"].map(str::to_owned))
            .collect();
        let patterns: Vec<AnyGlob> = (texts.iter())
            .map(|text| AnyGlob::new(text).unwrap())
            .collect();
        let index = GlobIndex::new(&patterns).unwrap();
        let mut found = 0;
        for name in [
            "pkg.m7.a",
            "pkg.m499.a",
            "x.m2499.b",
            "m7",
            "m2047.a",
            "pkg.m",
            "m249",
            "",
            "pkg.m2500.a",
        ] {
            let expected: Vec<usize> = (0..patterns.len())
                .filter(|&i| patterns[i].is_match(name))
                .collect();
            assert_eq!(index.matches(name), expected, "{name:?}");
            found += expected.len();
        }
        assert!(found > 40, "{found}");
    }

    #[test]
    fn a_thread_matches_with_its_own_copy_of_a_shared_matcher() {
        let shared = Arc::new(Glob::new("[a]*").unwrap().compile_matcher());
        let mut copies = Copies::new();
        let copy = std::ptr::from_ref(copy_in(&mut copies, &shared, 1));
        assert!(copy_in(&mut copies, &shared, 1).is_match("ab"));
        assert_eq!(std::ptr::from_ref(copy_in(&mut copies, &shared, 1)), copy);
        let other = Arc::new(Glob::new("[b]*").unwrap().compile_matcher());
        assert!(!copy_in(&mut copies, &other, 1).is_match("ab"));
        assert_eq!(
            copies.keys().copied().collect::<Vec<_>>(),
            [Arc::as_ptr(&other) as usize]
        );
    }

    #[test]
    fn a_pattern_standing_for_too_many_globs_is_refused() {
        let eight = "{,a}".repeat(8);
        assert_eq!(globs(&eight).unwrap().len(), MAX_GLOBS);
        let twenty = "{,a}".repeat(20);
        assert!(matches!(globs(&twenty), Err(Error::TooManyGlobs)));
        let deep = format!("x{{{}}}", vec!["{,a}".repeat(9); 2].join(","));
        assert!(matches!(AnyGlob::new(&deep), Err(Error::TooManyGlobs)));
        // Each alternative stands for 128 globs, the group for 384.
        let wide = format!("x{{{}}}", vec!["{,a}".repeat(7); 3].join(","));
        assert!(matches!(AnyGlob::new(&wide), Err(Error::TooManyGlobs)));
    }
}
