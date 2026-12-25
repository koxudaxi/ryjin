//! The `{name}` segments of the contract patterns (`org.{domain}.model.State.*`). A table with one
//! stands for a contract for each value the name has among the modules of the project, each with
//! the value written in, and is written out as those contracts before any rule reads it. The
//! places and the names of the contracts stay those of the written table ([`ConfigSources`]).

use crate::glob::{BACKSLASH_ESCAPES, class_len};
use crate::layers::INDEPENDENT;
use crate::problem::{Docs, Problem};
use crate::selector::written;
use crate::{ConfigError, ConfigSources, HekiConfig, Setting, contract_label, subject_keys};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::sync::Arc;

/// The most contracts one table may stand for: a name on a package of many modules is a mistake,
/// and each contract costs time and memory.
const MAX_VALUES: usize = 256;

/// Where the places of whole tables start, past those of any contract ([`ConfigSources::whole`]).
const WHOLE: usize = 1 << 31;

/// The most `invalidation` contracts a configuration may declare (one bit each).
pub const MAX_INVALIDATIONS: usize = 64;

/// The keys whose text is no pattern of names: braces in it mean nothing.
const NOT_PATTERNS: [&str; 6] = [
    "name",
    "message",
    "key",
    "rationale",
    "owner",
    "test-message",
];

/// The keys of a selector table that name modules, or what they define by its full name. Each
/// narrows what the table selects, so one of them that holds the names gives their values.
const NAMING_KEYS: [&str; 5] = [
    "modules",
    "classes",
    "subclasses-of",
    "decorated-with",
    "passed-to",
];

/// One contract of a table: the table, by its position among those written of its kind, and the
/// value of each name. A table without names is one contract, with no value.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct Instance {
    table: usize,
    values: Vec<(String, String)>,
}

/// The contracts the tables of a configuration stand for, when one of them holds names.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Instances {
    /// The configuration as written.
    written: Option<Arc<HekiConfig>>,
    /// By contract kind, the contract at each position; no entry for a kind without names. A
    /// table whose names have no value stands for none.
    made: BTreeMap<&'static str, Vec<Instance>>,
    /// By contract kind, the names each written table holds, in order.
    names: BTreeMap<&'static str, Vec<Vec<String>>>,
    /// Why a table stands for none, when the modules of the project are the reason.
    fault: Option<Box<ContractNames>>,
}

impl std::hash::Hash for Instances {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.made.hash(state);
        if let Some(written) = &self.written {
            each_kind(written, |_, table| table.to_string().hash(state));
        }
    }
}

/// What is wrong with the names of a contract table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SegmentFault {
    /// `key` uses a name that the table's subject key does not hold, so it has no value.
    NoValue {
        name: String,
        key: String,
        subject: &'static str,
    },
    /// The entry of the subject key does not hold a name another entry does.
    NotHeld {
        name: String,
        entry: String,
        subject: &'static str,
    },
    /// The name is written beside other text in its segment.
    PartOfSegment {
        name: String,
        key: String,
        pattern: String,
    },
    /// A segment before a name is a glob, which leaves open where the name is.
    AfterGlob {
        name: String,
        key: String,
        glob: String,
        pattern: String,
    },
    /// The contract kind takes no names.
    NotTaken { name: String },
    /// The names have more values than [`MAX_VALUES`].
    TooMany {
        names: Vec<String>,
        count: usize,
        subject: &'static str,
    },
    /// The names make more `invalidation` contracts than [`MAX_INVALIDATIONS`].
    TooManyInvalidations { names: Vec<String>, count: usize },
}

impl SegmentFault {
    /// What the error says of `contract`, its kind and its name in backquotes.
    fn message(&self, contract: &str) -> String {
        match self {
            Self::NoValue { name, key, subject } => {
                format!("`{{{name}}}` in `{key}` of {contract}, whose `{subject}` do not hold it")
            }
            Self::NotHeld {
                name,
                entry,
                subject,
            } => format!(
                "`{subject}` entry `{entry}` of {contract} does not hold `{{{name}}}`, as another \
                 entry does"
            ),
            Self::PartOfSegment { name, pattern, .. } => format!(
                "`{{{name}}}` in `{pattern}` of {contract} is a part of a segment: a name stands \
                 for a whole one"
            ),
            Self::AfterGlob {
                name,
                key,
                glob,
                pattern,
            } => format!(
                "`{glob}` before `{{{name}}}` in `{pattern}`, in `{key}` of {contract}: the \
                 segments before a name are written out"
            ),
            Self::NotTaken { name } => format!("`{{{name}}}` in {contract}"),
            Self::TooMany { names, count, .. } => {
                let stand = if names.len() == 1 { "stands" } else { "stand" };
                format!(
                    "{} of {contract} {stand} for {count} values in the analyzed files, more than \
                     {MAX_VALUES}",
                    quoted(names)
                )
            }
            Self::TooManyInvalidations { names, count } => format!(
                "{count} `invalidation` contracts, with one for each value of {}; at most \
                 {MAX_INVALIDATIONS} are supported",
                quoted(names)
            ),
        }
    }

    /// The error of the contract `name` of `kind`, `problem` holding its first line.
    fn explain(&self, (kind, contract): (&str, &str), problem: Problem) -> Problem {
        let (help, key) = match self {
            Self::NoValue { name, key, subject } => (
                format!(
                    "a name takes its values from the modules that the entries of `{subject}` \
                     name: write `{{{name}}}` in each of them, or a glob here"
                ),
                Some(key.as_str()),
            ),
            Self::NotHeld { subject, .. } => (
                "each value of the name gives a contract, and every one of them would guard this \
                 entry: move it to a table without the name"
                    .to_owned(),
                Some(*subject),
            ),
            Self::PartOfSegment { name, key, .. } => (
                format!(
                    "write `{{{name}}}` between two dots, or text without braces: alternatives \
                     have a comma, as `{{a,b}}`"
                ),
                Some(key.as_str()),
            ),
            Self::AfterGlob { name, key, .. } => (
                format!(
                    "write the packages above `{{{name}}}`, or a name in place of the glob: \
                     `org.{{area}}.{{{name}}}.*`"
                ),
                Some(key.as_str()),
            ),
            Self::NotTaken { .. } => (
                "a walk-mirrors contract compares functions by their names: write a table for \
                 each"
                    .to_owned(),
                None,
            ),
            Self::TooMany { subject, .. } => (
                "each value gives a contract: write the name below a package that holds fewer \
                 modules, or a glob in its place"
                    .to_owned(),
                Some(*subject),
            ),
            Self::TooManyInvalidations { .. } => (
                "merge the contracts whose targets the same functions invalidate".to_owned(),
                None,
            ),
        };
        problem
            .help(help)
            .docs(Docs::SegmentNames)
            .setting(Setting {
                table: kind.to_owned(),
                entry: Some(contract.to_owned()),
                key: key.map(str::to_owned),
                value: None,
            })
    }
}

/// `names` as an error names them.
fn quoted(names: &[String]) -> String {
    let names: Vec<String> = names.iter().map(|n| format!("`{{{n}}}`")).collect();
    names.join(" and ")
}

/// A contract table whose names are wrong.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContractNames {
    pub kind: &'static str,
    pub contract: String,
    pub fault: SegmentFault,
}

impl std::fmt::Display for ContractNames {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let contract = format!("{} {}", self.kind, contract_label(&self.contract));
        f.write_str(&self.fault.message(&contract))
    }
}

impl ContractNames {
    /// The error in full, `problem` holding its first line.
    pub(crate) fn explain(&self, problem: Problem) -> Problem {
        self.fault.explain((self.kind, &self.contract), problem)
    }
}

/// A segment of a pattern: the text between two dots (or colons) outside braces.
struct Segment<'p> {
    text: &'p str,
    /// The name it is, when it is one.
    name: Option<&'p str>,
}

/// The segments of `pattern`, up to an argument list or an item key, which name no code. `Err`
/// with a name that is only a part of its segment.
fn segments(pattern: &str) -> Result<Vec<Segment<'_>>, &str> {
    let mut out = Vec::new();
    let (mut start, mut at, mut depth) = (0, 0, 0usize);
    while let Some(c) = pattern[at..].chars().next() {
        let rest = &pattern[at..];
        match c {
            '(' => break,
            '[' if rest[1..].starts_with(['"', '\'']) => break,
            // Text the glob syntax rejects is the error of whoever reads the pattern.
            '[' => at += class_len(rest).unwrap_or(1) - 1,
            '\\' if BACKSLASH_ESCAPES => at += rest[1..].chars().next().map_or(0, char::len_utf8),
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            '.' | ':' if depth == 0 => {
                out.push(segment(&pattern[start..at])?);
                start = at + 1;
            }
            _ => {}
        }
        at += c.len_utf8();
    }
    out.push(segment(&pattern[start..at])?);
    Ok(out)
}

/// The segment `text`. `{name}{,.*}` is the name, with and without what is below it.
fn segment(text: &str) -> Result<Segment<'_>, &str> {
    let Some(name) = first_name(text) else {
        return Ok(Segment { text, name: None });
    };
    let whole = text.find("{,.").map_or(text, |end| &text[..end]);
    if whole.len() != name.len() + "{}".len() {
        return Err(name);
    }
    Ok(Segment {
        text: whole,
        name: Some(name),
    })
}

/// The first `{name}` in `text`: an identifier alone in braces.
pub fn first_name(text: &str) -> Option<&str> {
    (text.match_indices('{')).find_map(|(open, _)| {
        let inside = &text[open + 1..];
        let name = &inside[..inside.find('}')?];
        is_identifier(name).then_some(name)
    })
}

/// Whether `text` may be a Python identifier: any character that is not ASCII counts as a part of
/// one, so that no package an import can name goes without its contract.
fn is_identifier(text: &str) -> bool {
    text.starts_with(|c: char| !c.is_ascii_digit())
        && (text.chars()).all(|c| c == '_' || c.is_ascii_alphanumeric() || !c.is_ascii())
}

/// Whether `text` holds a character of the glob syntax.
fn is_glob(text: &str) -> bool {
    text.contains(['*', '?', '[', ']', '{', '}', ',', '\\', '/'])
}

/// A pattern of a contract table, with its segments.
struct Pattern<'t> {
    text: &'t str,
    segments: Vec<Segment<'t>>,
}

impl<'t> Pattern<'t> {
    fn names(&self) -> impl Iterator<Item = &'t str> {
        self.segments.iter().filter_map(|segment| segment.name)
    }

    fn holds(&self, name: &str) -> bool {
        self.names().any(|n| n == name)
    }

    /// The glob before a name, and the name.
    fn glob_before_name(&self) -> Option<(&'t str, &'t str)> {
        let glob = (self.segments.iter()).position(|s| s.name.is_none() && is_glob(s.text))?;
        let name = self.segments[glob..].iter().find_map(|s| s.name)?;
        Some((self.segments[glob].text, name))
    }

    /// The values with which the pattern names `module` or a package above it, up to its last
    /// name, in the order of `names`. A directory may be named by text that no import can write
    /// (`a->b`), which is no value.
    fn values_in(&self, names: &[&str], module: &str) -> Option<Vec<String>> {
        let last = self.segments.iter().rposition(|s| s.name.is_some())?;
        let mut parts = module.split('.');
        let mut values: Vec<Option<&str>> = vec![None; names.len()];
        for segment in &self.segments[..=last] {
            let part = parts.next()?;
            match segment.name {
                None if segment.text != part => return None,
                None => {}
                Some(_) if !is_identifier(part) => return None,
                Some(name) => {
                    let value = &mut values[names.iter().position(|n| *n == name)?];
                    if value.get_or_insert(part) != &part {
                        return None;
                    }
                }
            }
        }
        values.into_iter().map(|v| v.map(str::to_owned)).collect()
    }
}

/// The patterns in `value`, the key `key` of a contract.
fn patterns<'t>(key: &str, value: &'t Value) -> Result<Vec<Pattern<'t>>, SegmentFault> {
    fn collect<'t>(value: &'t Value, out: &mut Vec<&'t str>) {
        match value {
            Value::String(text) => out.push(text),
            Value::Array(items) => items.iter().for_each(|item| collect(item, out)),
            Value::Object(table) => (table.iter())
                .filter(|(key, _)| !NOT_PATTERNS.contains(&key.as_str()))
                .for_each(|(_, value)| collect(value, out)),
            _ => {}
        }
    }
    let mut texts = Vec::new();
    if !NOT_PATTERNS.contains(&key) {
        collect(value, &mut texts);
    }
    (texts.into_iter())
        .map(|text| {
            let segments = segments(text).map_err(|name| SegmentFault::PartOfSegment {
                name: name.to_owned(),
                key: key.to_owned(),
                pattern: text.to_owned(),
            })?;
            Ok(Pattern { text, segments })
        })
        .collect()
}

/// The patterns of `entry`, an entry of the subject key `key`, that say of which modules it is:
/// the entry, or of a selector table the patterns of each of [`NAMING_KEYS`].
fn naming_patterns<'t>(key: &str, entry: &'t Value) -> Result<Vec<Vec<Pattern<'t>>>, SegmentFault> {
    let Value::Object(table) = entry else {
        return Ok(vec![patterns(key, entry)?]);
    };
    let mut out = Vec::new();
    for value in NAMING_KEYS.iter().filter_map(|key| table.get(*key)) {
        match value {
            Value::Object(_) => out.extend(naming_patterns(key, value)?),
            _ => out.push(patterns(key, value)?),
        }
    }
    Ok(out)
}

/// `entry` as reports name it.
fn text_of(entry: &Value) -> String {
    match entry {
        Value::String(text) => text.clone(),
        table => written(&toml::Table::try_from(table).expect("a selector table")),
    }
}

/// The names of a contract table and the patterns that give their values.
struct Named<'t> {
    subject: &'static str,
    names: Vec<&'t str>,
    patterns: Vec<Pattern<'t>>,
}

impl<'t> Named<'t> {
    /// The names of `table`, a contract of `kind`: none in a table without, or what is wrong.
    fn of(kind: &str, table: &'t Value) -> Result<Option<Self>, SegmentFault> {
        let keys = subject_keys(kind);
        let entries = |key: &str| table[key].as_array().map_or(&[][..], Vec::as_slice);
        let subject = (keys.iter().copied())
            .find(|key| !entries(key).is_empty())
            .unwrap_or(keys[0]);
        let mut every: Vec<(&str, Pattern<'_>)> = Vec::new();
        for (key, value) in table.as_object().into_iter().flatten() {
            every.extend((patterns(key, value)?.into_iter()).map(|p| (key.as_str(), p)));
        }
        if every.iter().all(|(_, p)| p.names().next().is_none()) {
            return Ok(None);
        }
        let entries = (entries(subject).iter())
            .map(|entry| Ok((entry, naming_patterns(subject, entry)?)))
            .collect::<Result<Vec<_>, SegmentFault>>()?;
        let mut names: Vec<&str> = Vec::new();
        for name in
            (entries.iter().flat_map(|(_, lists)| lists.iter().flatten())).flat_map(Pattern::names)
        {
            if !names.contains(&name) {
                names.push(name);
            }
        }
        let misplaced = |(key, pattern): &(&str, Pattern<'_>)| {
            let key = (*key).to_owned();
            if let Some(name) = pattern.names().find(|name| !names.contains(name)) {
                let name = name.to_owned();
                return Some(SegmentFault::NoValue { name, key, subject });
            }
            let (glob, name) = pattern.glob_before_name()?;
            Some(SegmentFault::AfterGlob {
                name: name.to_owned(),
                key,
                glob: glob.to_owned(),
                pattern: pattern.text.to_owned(),
            })
        };
        if let Some(fault) = every.iter().find_map(misplaced) {
            return Err(fault);
        }
        let mut patterns = Vec::new();
        for (entry, mut lists) in entries {
            // The entries of `independent` are judged as one table: one without a name is there
            // once.
            let nameless = lists.iter().flatten().all(|p| p.names().next().is_none());
            if subject == INDEPENDENT && nameless {
                continue;
            }
            let holds = |list: &Vec<Pattern<'_>>, name: &str| list.iter().all(|p| p.holds(name));
            let all = (lists.iter()).position(|list| names.iter().all(|name| holds(list, name)));
            let Some(all) = all else {
                let lacking = |name: &&&str| !lists.iter().any(|list| holds(list, name));
                let name = names.iter().find(lacking).unwrap_or(&names[0]);
                return Err(SegmentFault::NotHeld {
                    name: (*name).to_owned(),
                    entry: text_of(entry),
                    subject,
                });
            };
            patterns.append(&mut lists[all]);
        }
        Ok(Some(Self {
            subject,
            names,
            patterns,
        }))
    }

    /// The values the names have among `modules`, one list for each contract: a name stands for
    /// every module or package at its place, whatever follows the name in the pattern. A guess
    /// from what follows would drop a value without a word when a module is renamed.
    fn values(&self, modules: &[&str]) -> Result<Vec<Vec<(String, String)>>, SegmentFault> {
        let mut found = BTreeSet::new();
        for pattern in &self.patterns {
            found.extend(
                modules
                    .iter()
                    .filter_map(|m| pattern.values_in(&self.names, m)),
            );
        }
        if found.len() > MAX_VALUES {
            return Err(SegmentFault::TooMany {
                names: self.names.iter().map(|&n| n.to_owned()).collect(),
                count: found.len(),
                subject: self.subject,
            });
        }
        let names = || self.names.iter().map(|&name| name.to_owned());
        Ok(found
            .into_iter()
            .map(|v| names().zip(v).collect())
            .collect())
    }
}

/// A contract as the JSON its table reads back from ([`crate::with_defaults`]).
fn value_of<T: Serialize>(rule: &T) -> Value {
    serde_json::to_value(rule).expect("a contract serializes")
}

/// `text` with the value of each name written in.
pub fn with_values(text: &str, values: &[(String, String)]) -> String {
    (values.iter()).fold(text.to_owned(), |text, (name, value)| {
        text.replace(&format!("{{{name}}}"), value)
    })
}

/// The alternatives `pattern` lists ([`crate::glob::alternatives`]), as written: each holds the
/// names of `values` where the pattern does.
pub fn alternatives(pattern: &str, values: &[(String, String)]) -> Option<Vec<Vec<String>>> {
    // To the glob syntax `{name}` is a group of one.
    let marked: Vec<(String, String)> = (values.iter())
        .map(|(name, _)| (name.clone(), format!("\u{1}{name}\u{2}")))
        .collect();
    let mut listed = crate::glob::alternatives(&with_values(pattern, &marked))?;
    for form in listed.iter_mut().flatten() {
        *form = form.replace('\u{1}', "{").replace('\u{2}', "}");
    }
    Some(listed)
}

/// Write `values` into each text of `value`, the message of the contract too, but for its name.
fn write_in(value: &mut Value, values: &[(String, String)]) {
    match value {
        Value::String(text) => *text = with_values(text, values),
        Value::Array(items) => items.iter_mut().for_each(|item| write_in(item, values)),
        Value::Object(table) => (table.iter_mut())
            .filter(|(key, _)| *key != "name")
            .for_each(|(_, value)| write_in(value, values)),
        _ => {}
    }
}

/// What is wrong with the contract of `kind` whose table is `table`.
fn names_of(kind: &'static str, table: &Value, fault: SegmentFault) -> Box<ContractNames> {
    Box::new(ContractNames {
        kind,
        contract: table["name"].as_str().unwrap_or_default().to_owned(),
        fault,
    })
}

/// The names of the contracts of `config` that can have no value, or that stand for no whole
/// segment.
pub fn check(config: &HekiConfig) -> Result<(), ConfigError> {
    let mut wrong = None;
    each_kind(config, |kind, table| {
        if let (None, Err(fault)) = (&wrong, Named::of(kind, table)) {
            wrong = Some(names_of(kind, table, fault));
        }
    });
    for rule in &config.walk_mirrors {
        let functions = rule.home.iter().chain(&rule.mirrors);
        let functions = functions.map(crate::WalkEntry::function);
        let ends = rule.ends_at.iter().map(crate::FunctionEntry::text);
        if let Some(name) = functions.chain(ends).find_map(first_name) {
            let fault = SegmentFault::NotTaken {
                name: name.to_owned(),
            };
            wrong.get_or_insert_with(|| names_of("walk-mirrors", &value_of(rule), fault));
        }
    }
    wrong.map_or(Ok(()), |names| Err(ConfigError::Segments(names)))
}

/// Call `visit` with the kind and the JSON of each contract of `config` that may hold names.
fn each_kind(config: &HekiConfig, mut visit: impl FnMut(&'static str, &Value)) {
    fn values<T: Serialize>(rules: &[T]) -> impl Iterator<Item = Value> {
        rules.iter().map(value_of)
    }
    let HekiConfig {
        write_owners,
        read_owners,
        call_owners,
        effect_boundaries,
        readonly_returns,
        invalidation,
        import_boundaries,
        ..
    } = config;
    values(write_owners).for_each(|t| visit("write-owners", &t));
    values(read_owners).for_each(|t| visit("read-owners", &t));
    values(call_owners).for_each(|t| visit("call-owners", &t));
    values(effect_boundaries).for_each(|t| visit("effect-boundaries", &t));
    values(readonly_returns).for_each(|t| visit("readonly-returns", &t));
    values(invalidation).for_each(|t| visit("invalidation", &t));
    values(import_boundaries).for_each(|t| visit("import-boundaries", &t));
}

/// The contracts the tables of `config`, as it is written, stand for among `modules`.
fn instances(config: &HekiConfig, modules: &[&str]) -> Instances {
    let mut out = Instances::default();
    let mut tables: BTreeMap<&str, usize> = BTreeMap::new();
    let mut with_names = BTreeSet::new();
    each_kind(config, |kind, table| {
        let named = Named::of(kind, table).transpose();
        with_names.extend(named.is_some().then_some(kind));
        let names = named.iter().flatten().flat_map(|named| &named.names);
        let names = names.map(ToString::to_string).collect();
        out.names.entry(kind).or_default().push(names);
        let values = named.map_or_else(|| Ok(vec![Vec::new()]), |named| named?.values(modules));
        let values = values.unwrap_or_else(|fault| {
            (out.fault).get_or_insert_with(|| names_of(kind, table, fault));
            Vec::new()
        });
        let at = tables.entry(kind).or_default();
        let made = (values.into_iter()).map(|values| Instance { table: *at, values });
        out.made.entry(kind).or_default().extend(made);
        *at += 1;
    });
    out.made.retain(|kind, _| with_names.contains(kind));
    if let Some(made) = out.made.get_mut("invalidation")
        && made.len() > MAX_INVALIDATIONS
        && let Some(named) = made.iter().find(|i| !i.values.is_empty())
    {
        let names = made.iter().flat_map(|i| &i.values).map(|(name, _)| name);
        let fault = SegmentFault::TooManyInvalidations {
            names: Vec::from_iter(names.cloned().collect::<BTreeSet<_>>()),
            count: made.len(),
        };
        let table = value_of(&config.invalidation[named.table]);
        (out.fault).get_or_insert_with(|| names_of("invalidation", &table, fault));
        made.retain(|i| i.values.is_empty());
    }
    out
}

/// `config`, as it is written, with each table that holds names written out as its contracts
/// among `modules`, the modules of the project; none when no table holds any, or they are
/// written out already.
pub fn with_names(config: &HekiConfig, modules: &[&str]) -> Option<HekiConfig> {
    fn write_out<T: Serialize + DeserializeOwned>(
        rules: &mut Vec<T>,
        (kind, made): (&'static str, &Instances),
    ) {
        let Some(made) = made.made.get(kind) else {
            return;
        };
        let contract = |instance: &Instance| {
            let mut table = value_of(&rules[instance.table]);
            write_in(&mut table, &instance.values);
            // A value is an identifier, which each key takes where it takes the name.
            T::deserialize(table).expect("a contract reads back with a value written in")
        };
        *rules = made.iter().map(contract).collect();
    }
    if config.holds_names() {
        return None;
    }
    let made = instances(config, modules);
    if made.made.is_empty() {
        return None;
    }
    let mut out = config.clone();
    write_out(&mut out.write_owners, ("write-owners", &made));
    write_out(&mut out.read_owners, ("read-owners", &made));
    write_out(&mut out.call_owners, ("call-owners", &made));
    write_out(&mut out.effect_boundaries, ("effect-boundaries", &made));
    write_out(&mut out.readonly_returns, ("readonly-returns", &made));
    write_out(&mut out.invalidation, ("invalidation", &made));
    write_out(&mut out.import_boundaries, ("import-boundaries", &made));
    for (&kind, made) in &made.made {
        let derived = |table: usize| config.derived_names.contains(&(kind, table));
        out.derived_names.retain(|(k, _)| *k != kind);
        let named = (made.iter().enumerate()).filter(|(_, i)| derived(i.table));
        out.derived_names.extend(named.map(|(at, _)| (kind, at)));
    }
    out.sources.instances = Instances {
        written: Some(Arc::new(config.clone())),
        ..made
    };
    Some(out)
}

impl HekiConfig {
    /// The contracts of `kind` that `list` gives, each with its place and how a report names it.
    /// After them, one contract over each table of several values, at the place of the first: its
    /// lists hold the entries of every value, one value after another.
    pub fn with_joined<T: Clone + Serialize + DeserializeOwned>(
        &self,
        kind: &str,
        list: impl Fn(&Self) -> &[T],
        name: impl Fn(&T) -> &str,
    ) -> Vec<(usize, String, T)> {
        let own = list(self).iter().enumerate();
        let mut out: Vec<_> = own
            .map(|(c, r)| (c, self.sources.label(kind, c, name(r)), r.clone()))
            .collect();
        for (table, written) in list(self.as_written()).iter().enumerate() {
            let made = self.sources.made_of(kind, table);
            if made.len() < 2 {
                continue;
            }
            let each: Vec<Value> = list(self)[made.clone()].iter().map(value_of).collect();
            let mut all = each[0].clone();
            for (key, value) in all.as_object_mut().into_iter().flatten() {
                if let Value::Array(entries) = value {
                    let lists = each.iter().filter_map(|of| of[key].as_array());
                    *entries = lists.flatten().cloned().collect();
                }
            }
            all["message"] = value_of(written)["message"].take();
            let all = T::deserialize(all).expect("a contract reads back with more entries");
            out.push((made.start, contract_label(name(written)), all));
        }
        out
    }

    /// The configuration as it is written, where a table that holds names is one contract.
    pub fn as_written(&self) -> &HekiConfig {
        self.sources.instances.written.as_deref().unwrap_or(self)
    }

    /// Whether a contract is declared: a table of one of [`Self::CONTRACT_KEYS`], as written.
    pub fn declares_contracts(&self) -> bool {
        let written = self.as_written();
        !(written.write_owners.is_empty()
            && written.read_owners.is_empty()
            && written.call_owners.is_empty()
            && written.effect_boundaries.is_empty()
            && written.readonly_returns.is_empty()
            && written.invalidation.is_empty()
            && written.import_boundaries.is_empty()
            && written.walk_mirrors.is_empty())
    }

    /// Whether a table holds names, in a configuration written out for its modules.
    pub fn holds_names(&self) -> bool {
        self.sources.instances.written.is_some()
    }

    /// Whether the tables that hold names stand for other contracts among `modules`, the
    /// modules of the project now, than when they were written out ([`with_names`]).
    pub fn names_moved(&self, modules: &[&str]) -> bool {
        let made = &self.sources.instances;
        (made.written.as_deref()).is_some_and(|written| {
            let now = instances(written, modules);
            (&now.made, &now.fault) != (&made.made, &made.fault)
        })
    }
}

impl ConfigSources {
    fn instance(&self, kind: &str, contract: usize) -> Option<&Instance> {
        self.instances.made.get(kind)?.get(contract)
    }

    /// The error of a table that stands for no contract among the modules of the project.
    pub fn names_fault(&self) -> Option<ConfigError> {
        self.instances.fault.clone().map(ConfigError::Segments)
    }

    /// The position, among the tables written of `kind`, of the one that gives the contract at
    /// `contract`: its own, unless a table before it holds names.
    pub fn written(&self, kind: &str, contract: usize) -> usize {
        let of_contract = || self.instance(kind, contract).map_or(contract, |i| i.table);
        contract.checked_sub(WHOLE).unwrap_or_else(of_contract)
    }

    /// The place of a report that is of no one value of the names in the table that gives the
    /// contract at `contract`: that contract's own where the table holds none.
    pub fn whole(&self, kind: &str, contract: usize) -> usize {
        match self.values(kind, contract) {
            [] => contract,
            _ => WHOLE + self.written(kind, contract),
        }
    }

    /// The contracts that the table written at `table` of `kind` stands for.
    pub fn made_of(&self, kind: &str, table: usize) -> Range<usize> {
        let Some(made) = self.instances.made.get(kind) else {
            return table..table + 1;
        };
        made.partition_point(|i| i.table < table)..made.partition_point(|i| i.table <= table)
    }

    /// The contracts the table of that contract gives.
    pub fn of_one_table(&self, kind: &str, contract: usize) -> Range<usize> {
        self.made_of(kind, self.written(kind, contract))
    }

    /// The value of each name in the contract at `contract` of `kind`: none of a table without.
    pub fn values(&self, kind: &str, contract: usize) -> &[(String, String)] {
        self.instance(kind, contract).map_or(&[], |i| &i.values)
    }

    /// The names that the table written at `table` of `kind` holds, in order.
    pub fn names(&self, kind: &str, table: usize) -> &[String] {
        (self.instances.names.get(kind)).map_or(&[], |tables| &tables[table])
    }

    /// How a report names the contract at `contract` of `kind`, whose name is `name`
    /// ([`contract_label`]): a contract of a table with names by its values too.
    pub fn label(&self, kind: &str, contract: usize, name: &str) -> String {
        match self.values(kind, contract) {
            [] => contract_label(name),
            values => contract_label(&format!("{name}[{}]", listed(values))),
        }
    }
}

/// The values of `values`, as reports list them.
pub fn listed(values: &[(String, String)]) -> String {
    let values: Vec<&str> = values.iter().map(|(_, value)| value.as_str()).collect();
    values.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ConfigLayout;
    use std::path::Path;

    fn config(text: &str) -> Result<HekiConfig, ConfigError> {
        ConfigLayout::TopLevel.parse(Path::new("heki.toml"), text, Path::new(""))
    }

    /// The segments of `pattern` that are names, or the name that is a part of one.
    fn names(pattern: &str) -> Result<Vec<&str>, &str> {
        Ok((segments(pattern)?.iter()).filter_map(|s| s.name).collect())
    }

    #[test]
    fn a_name_is_an_identifier_alone_in_a_segment() {
        for (pattern, found) in [
            ("org.{domain}.model.State.*", Ok(vec!["domain"])),
            ("{domain}", Ok(vec!["domain"])),
            ("org.{domain}.{part_2}.*", Ok(vec!["domain", "part_2"])),
            ("org.{domain}:run", Ok(vec!["domain"])),
            ("org.{domain}{,.*}", Ok(vec!["domain"])),
            ("org.{a,b}.x", Ok(vec![])),
            ("org.api{,.*}", Ok(vec![])),
            ("org.{}.{0}.{a b}.x", Ok(vec![])),
            ("org.m._[!_]*", Ok(vec![])),
            ("org.[.]{x}.y", Err("x")),
            ("org.State.rows[\"{key}\"]", Ok(vec![])),
            ("org.{d}.State.rows['a.{key}']", Ok(vec!["d"])),
            ("org.send(topic=\"{key}\")", Ok(vec![])),
            ("org.{domain}_api.*", Err("domain")),
            ("org.v{n}.*", Err("n")),
            ("org.{a,{b}}.x", Err("b")),
            ("org.{domain}{a,b}.x", Err("domain")),
            ("org.[", Ok(vec![])),
            ("org.{x", Ok(vec![])),
        ] {
            assert_eq!(names(pattern), found, "{pattern}");
        }
        #[cfg(not(windows))]
        assert_eq!(names("org.\\{x\\}.\\"), Ok(vec![]));
    }

    /// The labels of the write-owners contracts `targets` stands for among `modules`.
    fn labels(targets: &str, modules: &[&str]) -> Vec<String> {
        let config = config(&format!(
            "[[write-owners]]\nname = \"w\"\ntargets = {targets}\nallowed-writers = []\n"
        ));
        let config = config.unwrap_or_else(|e| panic!("{targets}: {e}"));
        let made = with_names(&config, modules).unwrap_or(config);
        (made.write_owners.iter().enumerate())
            .map(|(i, r)| made.sources.label("write-owners", i, &r.name))
            .collect()
    }

    #[test]
    fn a_name_stands_for_each_module_at_its_place() {
        let modules = [
            "org",
            "org.d01.model",
            "org.d00.model",
            "org.d00.store.sql",
            "org.utils",
            "org.two words.model",
            "org.a->b",
            "org.d00.",
            "other.d02.model",
            "org.{{cookiecutter.name}}.model",
        ];
        for (targets, found) in [
            (
                "[\"org.{domain}.model.State.*\"]",
                &["`w[d00]`", "`w[d01]`", "`w[utils]`"][..],
            ),
            (
                "[\"org.{domain}.{part}.*\"]",
                &["`w[d00, model]`", "`w[d00, store]`", "`w[d01, model]`"],
            ),
            ("[\"org.{domain}.store.{part}.*\"]", &["`w[d00, sql]`"]),
            (
                "[\"org.d00.{part}.State.*\"]",
                &["`w[model]`", "`w[store]`"],
            ),
            ("[\"{top}.{domain}.{top}.*\"]", &[]),
            (
                "[\"org.d00.{part}.X.a\", \"other.d02.{part}.X.a\"]",
                &["`w[model]`", "`w[store]`"],
            ),
            (
                "[{ classes = { modules = [\"other.{domain}.*\"], subclasses-of = [\"Base\"] }, attributes = \"a\" }]",
                &["`w[d02]`"],
            ),
            (
                "[{ modules = [\"other.{domain}\"], names = [\"X\"] }]",
                &["`w[d02]`"],
            ),
            ("[\"gone.{domain}.model.State.*\"]", &[]),
            ("[\"org.d00.model.State.*\"]", &["`w`"]),
        ] {
            assert_eq!(labels(targets, &modules), found, "{targets}");
        }
    }

    /// Every text of a table takes the value of its names, but its `name`, and the places and
    /// derived names go by the written tables.
    #[test]
    fn the_contracts_hold_the_values_and_the_places_of_their_table() {
        let config = config(
            r#"[[write-owners]]
targets = ["org.{domain}.model.State.x"]
allowed-writers = ["org.{domain}.store.*", { modules = ["org.{domain}.sync"] }]
message = "write it in {domain}, not {elsewhere}"
[[write-owners]]
targets = ["org.shared.State.x"]
"#,
        )
        .unwrap();
        let modules = ["org.d00.model", "org.d01.model"];
        let made = with_names(&config, &modules).unwrap();
        let owners = &made.write_owners;
        assert_eq!(owners.len(), 3);
        let (first, second, shared) = (&owners[0], &owners[1], &owners[2]);
        assert_eq!(first.name, "org.{domain}.model.State.x");
        assert_eq!(second.name, first.name);
        let writers: Vec<&str> = second.allowed_writers.iter().map(|w| w.text()).collect();
        assert_eq!(
            writers,
            ["org.d01.store.*", "{ modules = [\"org.d01.sync\"] }"]
        );
        assert_eq!(
            second.message.as_deref(),
            Some("write it in d01, not {elsewhere}")
        );
        assert_eq!(shared, &config.write_owners[1]);
        let kind = "write-owners";
        assert_eq!(
            made.derived_names,
            BTreeSet::from([(kind, 0), (kind, 1), (kind, 2)])
        );
        let sources = &made.sources;
        assert_eq!([0, 1, 2].map(|c| sources.written(kind, c)), [0, 0, 1]);
        assert_eq!(
            [0, 1, 2].map(|c| sources.of_one_table(kind, c)),
            [0..2, 0..2, 2..3]
        );
        assert_eq!(
            [0, 1, 2].map(|t| sources.made_of(kind, t)),
            [0..2, 2..3, 3..3]
        );
        assert_eq!(sources.values(kind, 1), [("domain".into(), "d01".into())]);
        assert_eq!(sources.values(kind, 2), []);
        assert_eq!(sources.contract(kind, 1).unwrap().place.line, 1);
        assert_eq!(sources.contract(kind, 2).unwrap().place.line, 5);
        let (text, at) = sources.entry_at(kind, 1, "allowed-writers", 0).unwrap();
        assert_eq!((text, at.place.line), ("org.{domain}.store.*", 3));
        for entry in ["org.d01.store.*", "{ modules = [\"org.d01.sync\"] }"] {
            let (key, text, _) = sources.entry_named(kind, 1, entry).unwrap();
            assert_eq!(key, "allowed-writers");
            assert!(text.contains("org.{domain}."), "{text}");
        }
        assert!(sources.entry_named(kind, 1, "org.d00.store.*").is_none());
        assert_eq!(made.as_written(), &config);
        assert_eq!(with_names(&made, &["org.d02"]), None);
        assert!(!made.names_moved(&modules));
        assert!(!made.names_moved(&["org.d01", "org.d00.model.new"]));
        assert!(made.names_moved(&["org.d00.model"]));
        assert!(made.names_moved(&[]));
        assert!(!config.names_moved(&modules));
        let none = with_names(&config, &["org"]).unwrap();
        assert_eq!(none.write_owners, config.write_owners[1..]);
        assert_eq!(none.sources.made_of(kind, 0), 0..0);
        assert_eq!(none.derived_names, BTreeSet::from([(kind, 0)]));
        assert!(none.names_moved(&modules));
    }

    #[test]
    fn the_alternatives_of_a_pattern_hold_its_names() {
        let values = [("d".to_owned(), "store".to_owned())];
        let listed = alternatives("org.{d}.store.{own,gone}{,.*}", &values).unwrap();
        assert_eq!(
            listed,
            [
                ["org.{d}.store.own", "org.{d}.store.own.*"],
                ["org.{d}.store.gone", "org.{d}.store.gone.*"]
            ]
        );
        assert_eq!(with_values(&listed[0][0], &values), "org.store.store.own");
    }

    #[test]
    fn names_without_a_value_or_a_place_are_errors() {
        for (table, message) in [
            (
                "write-owners]]\nname = \"w\"\ntargets = [\"org.{domain}.S.*\"]\nallowed-writers = [\"org.{region}.*\"]",
                "`{region}` in `allowed-writers` of write-owners `w`, whose `targets` do not hold it",
            ),
            (
                "import-boundaries]]\nname = \"i\"\nforbid-imports = [\"org.{domain}.*\"]",
                "`{domain}` in `forbid-imports` of import-boundaries `i`, whose `importers` do not hold it",
            ),
            (
                "import-boundaries]]\nname = \"i\"\nlayers = [\"org.{domain}.api\", \"org.{domain}.db\"]\nexclude = [{ importer = \"org.{part}.a\", imported = \"org.b\" }]",
                "`{part}` in `exclude` of import-boundaries `i`, whose `layers` do not hold it",
            ),
            (
                "write-owners]]\nname = \"w\"\ntargets = [\"org.{domain}.S.*\", \"org.shared.S.*\"]",
                "`targets` entry `org.shared.S.*` of write-owners `w` does not hold `{domain}`, as another entry does",
            ),
            (
                "write-owners]]\nname = \"w\"\ntargets = [\"org.{domain}.{part}.*\", { modules = [\"org.{domain}.x\"], names = [\"A\"] }]",
                "`targets` entry `{ modules = [\"org.{domain}.x\"], names = [\"A\"] }` of write-owners `w` does not hold `{part}`, as another entry does",
            ),
            (
                "write-owners]]\nname = \"w\"\ntargets = [{ classes = { modules = [\"org.{domain}.x\"], subclasses-of = [\"org.{part}.B\"] }, attributes = \"a\" }]",
                "`targets` entry `{ classes = { modules = [\"org.{domain}.x\"], subclasses-of = [\"org.{part}.B\"] }, attributes = \"a\" }` of write-owners `w` does not hold `{domain}`, as another entry does",
            ),
            (
                "write-owners]]\nname = \"w\"\ntargets = [\"org.{domain}_api.S.*\"]",
                "`{domain}` in `org.{domain}_api.S.*` of write-owners `w` is a part of a segment: a name stands for a whole one",
            ),
            (
                "write-owners]]\nname = \"w\"\ntargets = [\"*.{domain}.S.*\"]",
                "`*` before `{domain}` in `*.{domain}.S.*`, in `targets` of write-owners `w`: the segments before a name are written out",
            ),
            (
                "write-owners]]\nname = \"w\"\ntargets = [\"org.{domain}.S.*\"]\nallowed-writers = [{ modules = [\"org.{domain}\"], exclude = [\"*.{domain}.store\"] }]",
                "`*` before `{domain}` in `*.{domain}.store`, in `allowed-writers` of write-owners `w`: the segments before a name are written out",
            ),
            (
                "walk-mirrors]]\nname = \"m\"\nhome = \"org.a\"\nmirrors = [\"org.{domain}.b\"]",
                "`{domain}` in walk-mirrors `m`",
            ),
        ] {
            let error = config(&format!("[[{table}\n")).unwrap_err();
            assert_eq!(error.to_string(), message);
        }
    }

    #[test]
    fn a_table_stands_for_a_limited_number_of_contracts() {
        let written = |targets: &str| {
            config(&format!(
                "[[write-owners]]\nname = \"every\"\ntargets = [\"{targets}\"]\n"
            ))
            .unwrap()
        };
        let modules: Vec<String> = (0..=MAX_VALUES).map(|i| format!("org.m{i}")).collect();
        let modules: Vec<&str> = modules.iter().map(String::as_str).collect();
        let one = written("org.{module}.S.*");
        let made = with_names(&one, &modules[1..]).unwrap();
        assert_eq!(made.write_owners.len(), MAX_VALUES);
        let fault = |config: &HekiConfig| {
            let made = with_names(config, &modules).unwrap();
            assert_eq!(made.write_owners, []);
            assert!(made.names_moved(&modules[1..]));
            made.sources.names_fault().unwrap().to_string()
        };
        assert_eq!(
            fault(&one),
            "`{module}` of write-owners `every` stands for 257 values in the analyzed files, more than 256"
        );
        assert!(made.names_moved(&modules));
        assert_eq!(
            fault(&written("{top}.{module}.S.*")),
            "`{top}` and `{module}` of write-owners `every` stand for 257 values in the analyzed files, more than 256"
        );
    }
}
