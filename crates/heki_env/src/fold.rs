//! The fold that makes one configuration of the configuration files: the files `include` lists
//! join the main file, each `@name` entry is replaced by the entries of the group `name`, and
//! each `<kind>-defaults` table is written into the tables of its kind that leave its keys out.
//! The result is the text of one file holding every table written out, so every reader (a check,
//! `heki inspect`, `heki recommend`, the language server) sees the contracts, in their order, that
//! the one file would give, and a baseline keys its reports as that file would.

mod places;
pub use places::TablePlaces;

use crate::defaults::SUFFIX;
use crate::problem::{LineStarts, line_column, settings_root, tables_at};
use crate::segments::{Instances, with_values};
use crate::selector;
use crate::settings_files;
use crate::{ConfigError, ConfigLayout, Docs, HekiConfig, Problem, Setting};
use schemars::JsonSchema;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;
use thiserror::Error;
use toml_edit::TableLike;

/// The key of the main configuration file that lists the files it includes.
pub(crate) const INCLUDE: &str = "include";

/// The table of the named groups.
pub(crate) const GROUPS: &str = "groups";

/// The tables typing the parameters of lambdas ([`crate::LambdaParameters`]), which an included
/// file may hold too.
const LAMBDA_PARAMETERS: &str = "lambda-parameters";

/// The keys of a group written as a table ([`crate::GroupTable`]).
const GROUP_ENTRIES: &str = "entries";
const GROUP_REASON: &str = "reason";

/// A place of the configuration: where a file writes a contract table or an entry of one (in a
/// table, or in a group).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, serde::Deserialize, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct EntryPlace {
    /// The file, relative to the project root when it is below it.
    pub file: String,
    /// The line (from 1).
    pub line: u32,
    /// The group that holds the entry, when it comes from one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// Why the entry is listed: the reason of the innermost group with one that the entry
    /// comes through.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl EntryPlace {
    /// `, reason "..."` when the entry has a reason, as a message names it after the entry's
    /// group or place; quoted as a Rust string, so a reason of several lines stays on one.
    pub fn reason_suffix(&self) -> String {
        (self.reason.as_ref()).map_or_else(String::new, |r| format!(", reason {r:?}"))
    }
}

impl fmt::Display for EntryPlace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(group) = &self.group {
            write!(f, "group `{group}` at ")?;
        }
        write!(f, "{}:{}{}", self.file, self.line, self.reason_suffix())
    }
}

/// Where a contract table or an entry of one is defined ([`EntryPlace`]), with the file as the
/// configuration was read and the byte column, as reports point at it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DefinedAt {
    pub path: PathBuf,
    pub column: u32,
    pub place: EntryPlace,
}

/// Where a contract table and the entries of its lists are defined.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ContractPlaces {
    table: DefinedAt,
    /// By key, each entry with its place, in list order.
    entries: Vec<(String, Vec<(String, DefinedAt)>)>,
    /// By key, the lists of its subject keys ([`crate::subject_keys`]) as the table or the
    /// defaults table it takes the key from writes them, a group as its `@name` entry.
    subjects: Subjects,
}

/// By key, the entries of the subject keys of a contract as written ([`ContractPlaces::subjects`]).
type Subjects = Vec<(String, Vec<String>)>;

/// A group of `[groups]` that no contract uses.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct UnusedGroup {
    pub name: String,
    /// Where it is defined, as [`EntryPlace::file`] and [`EntryPlace::line`] name a place.
    pub file: String,
    pub line: u32,
}

/// A `<contract>-defaults` table no contract takes a key from.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct UnusedDefaults {
    pub kind: &'static str,
    /// Where it is written, as [`UnusedGroup::file`] and [`UnusedGroup::line`].
    pub file: String,
    pub line: u32,
    /// Whether a file `include` lists holds it, whose tables alone take it.
    pub included: bool,
}

/// What the fold read besides the main configuration file, and where the entries it wrote into
/// the contracts come from.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct ConfigSources {
    /// The files `include` lists, in their order.
    pub included: Vec<PathBuf>,
    /// The groups no contract uses, in the order they are defined.
    pub unused_groups: Vec<UnusedGroup>,
    /// The defaults tables no contract takes a key from, in the order of the files.
    pub unused_defaults: Vec<UnusedDefaults>,
    /// By contract kind, position of the table among those of its kind, and key: the place of
    /// each entry, `None` for an entry a contract table of the main file holds.
    places: BTreeMap<(String, usize, String), Vec<Option<EntryPlace>>>,
    /// By contract kind and position of the table among those of its kind: where it and its
    /// entries are defined.
    contracts: BTreeMap<(String, usize), ContractPlaces>,
    /// Where each `lambda-parameters` table is defined, in configuration order: those of the
    /// main file, then those of each included file.
    lambda_tables: Vec<DefinedAt>,
    /// The defaults tables of every file, each as a contract of its kind, read by
    /// [`HekiConfig::defaults_tables`].
    defaults: Option<Box<WrittenDefaults>>,
    /// The contracts the tables with `{name}` segments stand for
    /// ([`crate::segments::with_names`]): the places above are those of the written tables,
    /// which the lookups below answer with.
    pub(crate) instances: Instances,
}

/// The defaults tables of every file in file order, as the `[[kind]]` tables of one text
/// with their groups written out, and where they and their entries are written, by kind and
/// position among the defaults tables of the kind.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct WrittenDefaults {
    text: String,
    sources: ConfigSources,
}

impl ConfigSources {
    /// Where the entry at `position` of the key `key` of the contract at `table` (in
    /// configuration order) of the kind `kind` is written, when it is not in a contract table
    /// of the main file.
    pub fn place(
        &self,
        kind: &str,
        table: usize,
        key: &str,
        position: usize,
    ) -> Option<&EntryPlace> {
        self.places
            .get(&(kind.to_owned(), self.written(kind, table), key.to_owned()))?
            .get(position)?
            .as_ref()
    }

    /// Where the `lambda-parameters` table at `table` (in configuration order) is defined.
    pub fn lambda_table(&self, table: usize) -> Option<&DefinedAt> {
        self.lambda_tables.get(table)
    }

    /// Where the contract at `table` (in configuration order) of the kind `kind` is defined.
    pub fn contract(&self, kind: &str, table: usize) -> Option<&DefinedAt> {
        Some(&self.places_of(kind, table)?.table)
    }

    fn places_of(&self, kind: &str, table: usize) -> Option<&ContractPlaces> {
        (self.contracts).get(&(kind.to_owned(), self.written(kind, table)))
    }

    /// The key of that contract whose list holds the entry `entry`, the entry as written, and
    /// where it is defined: its first place, in the keys' order.
    pub fn entry_named(
        &self,
        kind: &str,
        table: usize,
        entry: &str,
    ) -> Option<(&str, &str, &DefinedAt)> {
        (self.places_of(kind, table)?.entries.iter()).find_map(|(key, entries)| {
            let values = self.values(kind, table);
            let (text, at) = (entries.iter())
                .find(|(text, _)| text == entry || with_values(text, values) == entry)?;
            Some((key.as_str(), text.as_str(), at))
        })
    }

    /// The entries of the subject key `key` ([`crate::subject_keys`]) of that contract as its
    /// table, or the defaults table it takes the key from, writes them, a group as its `@name`
    /// entry.
    pub fn written_subject(&self, kind: &str, table: usize, key: &str) -> Option<&[String]> {
        let contract = self.places_of(kind, table)?;
        let (_, entries) = contract.subjects.iter().find(|(k, _)| k == key)?;
        Some(entries)
    }

    /// The defaults tables of every file and where they are written, as [`HekiConfig`] holds
    /// contracts: the text of their tables and their places.
    pub(crate) fn defaults(&self) -> Option<(&str, &ConfigSources)> {
        let written = self.defaults.as_deref()?;
        Some((&written.text, &written.sources))
    }

    /// The text of the entry at `position` of the key `key` of that contract, and where it is
    /// defined.
    pub fn entry_at(
        &self,
        kind: &str,
        table: usize,
        key: &str,
        position: usize,
    ) -> Option<(&str, &DefinedAt)> {
        let contract = self.places_of(kind, table)?;
        let (_, entries) = contract.entries.iter().find(|(k, _)| k == key)?;
        entries.get(position).map(|(text, at)| (text.as_str(), at))
    }
}

/// Why the files or groups of a configuration do not fold into one.
#[derive(Debug, Error)]
pub enum FoldProblem {
    #[error("{}", unknown_group(chain))]
    UnknownGroup { chain: Vec<String> },
    #[error("a cycle between groups: {}", chain.iter().map(|g| format!("`@{g}`")).collect::<Vec<_>>().join(" -> "))]
    GroupCycle { chain: Vec<String> },
    #[error("the group `{0}` is empty")]
    EmptyGroup(String),
    #[error("`@{group}` writes more than {MAX_GROUP_ENTRIES} entries from groups into one list")]
    TooManyEntries { group: String },
    #[error("the group `{name}` is defined twice; it is first defined at {first}")]
    GroupTwice { name: String, first: String },
    #[error("`include` lists `{0}`, the main configuration file")]
    IncludesMain(String),
    #[error("`include` in an included file")]
    NestedInclude,
    #[error("cannot read the included file `{entry}`: {cause}")]
    Unreadable { entry: String, cause: String },
    #[error("`include` lists `{0}` twice")]
    IncludedTwice(String),
    #[error("`include` entry `{0}` is a glob")]
    Glob(String),
    #[error("`include` entry `{0}` is not a relative path")]
    Rooted(String),
    #[error("`{0}` in an included file")]
    MainSetting(String),
    #[error("the group `{0}` has an empty reason")]
    EmptyReason(String),
    #[error("`modules` names the group `{group}`, which holds a table")]
    TableInModules { group: String },
    #[error("`{key}` takes no selector tables, and the group `{group}` holds one")]
    TableNotTaken { key: String, group: String },
}

impl FoldProblem {
    pub(crate) fn explain(&self, problem: Problem) -> Problem {
        let (help, docs) = match self {
            Self::UnknownGroup { .. } => (
                "define the group under `[groups]` in the main configuration file or an included one, or remove the entry".to_owned(),
                Docs::Groups,
            ),
            Self::GroupCycle { .. } => (
                "a group stands for its entries written out, so it cannot hold itself: remove one `@` entry of the cycle".to_owned(),
                Docs::Groups,
            ),
            Self::EmptyGroup(_) => (
                "an empty group would empty every key that uses it, and an empty `forbidden-*` key means every function: list its entries, or remove the group and its uses".to_owned(),
                Docs::Groups,
            ),
            Self::TooManyEntries { .. } => (
                "a group that names another group twice doubles it: list the entries once, or split the contract".to_owned(),
                Docs::Groups,
            ),
            Self::GroupTwice { .. } => (
                "group names are shared by the main configuration file and the files it includes: rename one of the two".to_owned(),
                Docs::Groups,
            ),
            Self::IncludesMain(_) | Self::IncludedTwice(_) => (
                "list each further file once, and not the file that holds `include`".to_owned(),
                Docs::Include,
            ),
            Self::NestedInclude => (
                "an included file includes nothing: list the file in the `include` of the main configuration file".to_owned(),
                Docs::Include,
            ),
            Self::Unreadable { .. } => (
                "a path in `include` is relative to the file that holds it: fix the path, or add the file".to_owned(),
                Docs::Include,
            ),
            Self::Glob(_) => (
                "globs are not accepted: list the files, so that adding one is an edit of this file".to_owned(),
                Docs::Include,
            ),
            Self::Rooted(_) => (
                "write the path from the directory of the file that holds `include`, so the configuration reads the same in every checkout".to_owned(),
                Docs::Include,
            ),
            Self::MainSetting(key) => (
                format!(
                    "an included file holds contract tables, their `<kind>-defaults` tables, `lambda-parameters` tables, and `[groups]`: move `{key}` into the main configuration file"
                ),
                Docs::Include,
            ),
            Self::TableInModules { .. } => (
                "`modules` takes module globs: name a group of module globs, or move the table into the list".to_owned(),
                Docs::Groups,
            ),
            Self::TableNotTaken { .. } => (
                "only the keys that list classes take selector tables: use the group in one of them, or list patterns in it".to_owned(),
                Docs::Groups,
            ),
            Self::EmptyReason(_) => (
                "say why the group's entries are listed, or remove `reason`".to_owned(),
                Docs::AllowanceReasons,
            ),
        };
        problem.help(help).docs(docs)
    }
}

/// How many entries the groups of one list may write into it: a few lines of groups that each
/// name the one before twice would otherwise write out more entries than memory holds.
const MAX_GROUP_ENTRIES: u64 = 10_000;

/// The message of an unknown group: the name, and the groups that lead to it.
fn unknown_group(chain: &[String]) -> String {
    let missing = chain.last().map_or("", String::as_str);
    if chain.len() < 2 {
        return format!("`@{missing}` names no group");
    }
    let names: Vec<String> = chain.iter().map(|g| format!("`@{g}`")).collect();
    format!("`@{missing}` names no group: {}", names.join(" -> "))
}

/// A configuration file of the fold: the main file, then the files its `include` lists.
pub(crate) struct File {
    /// The path as it was read, for errors.
    pub(crate) path: PathBuf,
    pub(crate) text: String,
    pub(crate) layout: ConfigLayout,
    /// The text parsed as the syntax tree, once: by whoever needs it first, or given at
    /// construction by the loader that parsed it already. `None` for text that is not TOML.
    doc: OnceLock<Option<toml_edit::Document<String>>>,
}

impl File {
    fn new(
        path: PathBuf,
        text: String,
        layout: ConfigLayout,
        doc: Option<toml_edit::Document<String>>,
    ) -> Self {
        let parsed = OnceLock::new();
        if let Some(doc) = doc {
            let _ = parsed.set(Some(doc));
        }
        Self {
            path,
            text,
            layout,
            doc: parsed,
        }
    }

    /// The syntax tree of the text, parsed on the first call.
    pub(crate) fn doc(&self) -> Option<&toml_edit::Document<String>> {
        (self
            .doc
            .get_or_init(|| toml_edit::Document::parse(self.text.clone()).ok()))
        .as_ref()
    }

    /// A value of the key `key` of the table `table` that the key does not take, at `offset`.
    fn value_error(
        &self,
        offset: Option<usize>,
        key: (&str, &str),
        message: String,
    ) -> ConfigError {
        ConfigError::Value {
            path: self.path.clone(),
            layout: self.layout,
            position: offset.map(|o| line_column(&self.text, o)),
            key: Some((key.0.to_owned(), key.1.to_owned())),
            message,
        }
    }

    fn error(&self, offset: Option<usize>, problem: FoldProblem) -> ConfigError {
        ConfigError::Fold {
            path: self.path.clone(),
            position: offset.map(|o| line_column(&self.text, o)),
            problem,
        }
    }
}

/// The file `entry` of `include` names, from the directory of `main`, the file that holds it.
/// An entry is a plain relative path: a rooted or drive-prefixed one names a place on one
/// machine, whatever the platform the configuration is read on.
fn included_path(main: &Path, entry: &str) -> Result<PathBuf, FoldProblem> {
    if entry.contains(['*', '?', '[', ']', '{', '}']) {
        return Err(FoldProblem::Glob(entry.to_owned()));
    }
    if rooted(entry) {
        return Err(FoldProblem::Rooted(entry.to_owned()));
    }
    let joined = main.parent().unwrap_or(Path::new("")).join(entry);
    Ok(joined
        .components()
        .filter(|c| *c != Component::CurDir)
        .collect())
}

/// Whether the path `entry` is rooted or drive-prefixed, on any platform.
fn rooted(entry: &str) -> bool {
    let drive = entry
        .as_bytes()
        .get(..2)
        .is_some_and(|b| b[0].is_ascii_alphabetic() && b[1] == b':');
    drive || entry.starts_with(['/', '\\'])
}

/// The entries of `include` in the configuration `text` of `layout`, with their offsets; none
/// when the text is not valid TOML.
fn include_entries(
    doc: Option<&toml_edit::Document<String>>,
    layout: ConfigLayout,
) -> Vec<(String, Option<usize>)> {
    let root = doc.and_then(|d| settings_root(d.as_table(), layout));
    let listed = root.and_then(|r| r.get(INCLUDE)?.as_array());
    (listed.into_iter().flatten())
        .map(|v| Some((v.as_str()?.to_owned(), v.span().map(|s| s.start))))
        .collect::<Option<_>>()
        .unwrap_or_default()
}

/// The files the `include` of the configuration file `path` lists, resolved as the loader
/// resolves them, leaving out the entries it rejects; none when the file cannot be read or is
/// not valid TOML. The language server watches them, also while the configuration does not
/// load.
pub fn included_files(path: &Path) -> Vec<PathBuf> {
    let text = settings_files::read(path).unwrap_or_default();
    let doc = toml_edit::Document::parse(text).ok();
    (include_entries(doc.as_ref(), ConfigLayout::of(path)).into_iter())
        .filter_map(|(entry, _)| included_path(path, &entry).ok())
        .collect()
}

/// The main configuration file at `path`, of `layout` and with `text`, and the files its
/// `include` lists, each checked to hold only what an included file may hold.
pub(crate) fn read_files(
    layout: ConfigLayout,
    path: &Path,
    text: &str,
    doc: Option<toml_edit::Document<String>>,
    root: &Path,
) -> Result<Vec<File>, ConfigError> {
    read_files_checked(layout, path, text, doc, |file| check_included(file, root))
}

/// [`read_files`], each included file checked by `check` once it is read.
fn read_files_checked(
    layout: ConfigLayout,
    path: &Path,
    text: &str,
    doc: Option<toml_edit::Document<String>>,
    check: impl Fn(&File) -> Result<(), ConfigError>,
) -> Result<Vec<File>, ConfigError> {
    let main = File::new(path.to_path_buf(), text.to_owned(), layout, doc);
    let main_identity = settings_files::identity(path);
    let mut seen: Vec<PathBuf> = Vec::new();
    let mut included = Vec::new();
    for (entry, at) in include_entries(main.doc(), layout) {
        let file = included_path(path, &entry).map_err(|problem| main.error(at, problem))?;
        let text = settings_files::read(&file).map_err(|cause| {
            main.error(
                at,
                FoldProblem::Unreadable {
                    entry: entry.clone(),
                    cause: cause.to_string(),
                },
            )
        })?;
        let identity = settings_files::identity(&file);
        if identity == main_identity {
            return Err(main.error(at, FoldProblem::IncludesMain(entry)));
        }
        if seen.contains(&identity) {
            return Err(main.error(at, FoldProblem::IncludedTwice(entry)));
        }
        seen.push(identity);
        let file = File::new(file, text, ConfigLayout::TopLevel, None);
        check(&file)?;
        included.push(file);
    }
    Ok(std::iter::once(main).chain(included).collect())
}

/// `error` with the `lambda-parameters` tables to write when it reports the removed
/// `lambda-parameters` or `self-type` key of an effect boundary or its defaults table: they type
/// what the effect boundaries' classes typed, so they are read from the configuration folded
/// as it was written, the key kept ([`removed_lambda_tables`]).
pub(crate) fn with_lambda_tables(
    mut error: ConfigError,
    layout: ConfigLayout,
    path: &Path,
    text: &str,
    root: &Path,
) -> ConfigError {
    if let ConfigError::UnknownKey {
        layout: at,
        table,
        key,
        instead,
        ..
    } = &mut error
        && crate::schema::removes_lambda_key(table, key)
    {
        let header = crate::problem::table_name(*at, LAMBDA_PARAMETERS);
        let tables = removed_lambda_tables(layout, path, text, root, key).unwrap_or_default();
        let mut lines: Vec<String> = (tables.iter())
            .map(|(passed_to, parameter, classes)| {
                let classes: Vec<String> = classes.iter().map(|c| format!("{c:?}")).collect();
                format!(
                    "`{header}` with `passed-to = {passed_to:?}`, `parameter = {parameter:?}`, and `classes = [{}]`",
                    classes.join(", ")
                )
            })
            .collect();
        if lines.is_empty() {
            lines.push(format!(
                "`{header}` with `passed-to` and `parameter` naming the callable and the parameter the lambdas are passed to, and `classes` the classes of their parameters"
            ));
        }
        *instead = lines.into_boxed_slice();
    }
    error
}

/// The `(passed-to, parameter, classes)` of the `lambda-parameters` tables that type what the
/// removed `key` of the effect boundaries typed, in the configuration folded with the key: each
/// boundary's classes (its own, else its file's defaults table's, else the main file's), for
/// each passed-to table of its `scopes`, the first for each callable and parameter, as the
/// first boundary typing a lambda won. None when the files do not fold.
fn removed_lambda_tables(
    layout: ConfigLayout,
    path: &Path,
    text: &str,
    root: &Path,
    key: &str,
) -> Option<Vec<(String, String, Vec<String>)>> {
    let files = read_files_checked(layout, path, text, None, |_| Ok(())).ok()?;
    if (files.iter()).any(|f| toml::from_str::<toml::Table>(&f.text).is_err()) {
        return None;
    }
    let settings: Vec<Settings> = (files.iter().enumerate())
        .map(|(i, f)| settings_of(i, f))
        .collect();
    let shown: Vec<String> = files.iter().map(|f| shown_path(&f.path, root)).collect();
    let groups = Groups::new(&files, &shown, &settings).ok()?;
    let merged = merge(&files, &settings, &groups).ok()?;
    let kind = (HekiConfig::CONTRACT_KEYS.iter()).position(|k| *k == "effect-boundaries")?;
    let mut tables: Vec<(String, String, Vec<String>)> = Vec::new();
    for boundary in &merged.tables[kind] {
        let classes: Vec<String> = match boundary.get(key) {
            Some(Field::List(entries)) => entries.iter().map(|e| e.text.clone()).collect(),
            Some(Field::Value(value)) => value.as_str().map(str::to_owned).into_iter().collect(),
            None => Vec::new(),
        };
        let Some(Field::List(scopes)) = boundary.get("scopes").filter(|_| !classes.is_empty())
        else {
            continue;
        };
        for scope in scopes.iter().filter_map(|e| e.table.as_ref()) {
            let value = |key: &str| scope.get(key).and_then(toml::Value::as_str);
            if let (Some(passed_to), Some(parameter)) = (value("passed-to"), value("parameter"))
                && !(tables.iter()).any(|(t, p, _)| t == passed_to && p == parameter)
            {
                tables.push((passed_to.to_owned(), parameter.to_owned(), classes.clone()));
            }
        }
    }
    Some(tables)
}

/// Whether `key` is one an included file may hold: a contract kind, its defaults table,
/// `lambda-parameters`, or `groups`.
fn included_file_key(key: &str) -> bool {
    let kind = key.strip_suffix(SUFFIX).unwrap_or(key);
    key == GROUPS || key == LAMBDA_PARAMETERS || HekiConfig::CONTRACT_KEYS.contains(&kind)
}

/// An included file holds contract tables, their defaults tables, `lambda-parameters` tables,
/// and groups, each of which reads as in the main file. Every other setting belongs to the main
/// file.
fn check_included(file: &File, root: &Path) -> Result<(), ConfigError> {
    if let Some(doc) = file.doc() {
        let setting = (doc.as_table().iter())
            .map(|(key, _)| key)
            .find(|key| HekiConfig::KEYS.contains(key) && !included_file_key(key));
        if let Some((key, _)) = setting.and_then(|key| doc.as_table().get_key_value(key)) {
            let at = key.span().map(|s| s.start);
            let problem = match key.get() {
                INCLUDE => FoldProblem::NestedInclude,
                key => FoldProblem::MainSetting(key.to_owned()),
            };
            return Err(file.error(at, problem));
        }
    }
    match file.doc() {
        Some(doc) => ConfigLayout::TopLevel.read_parsed(&file.path, &file.text, doc, root)?,
        None => ConfigLayout::TopLevel.read(&file.path, &file.text, root)?,
    };
    Ok(())
}

/// A list entry of a contract, a defaults table, or a group, and where it is written.
#[derive(Debug, Clone)]
struct Entry {
    /// The entry as written, a selector table in its inline form ([`selector::written`]).
    text: String,
    /// The selector table the entry is.
    table: Option<toml::Table>,
    /// The file ([`File`], by its position) and the byte offset of the entry in it.
    file: usize,
    offset: Option<usize>,
    /// The group whose list holds the entry.
    group: Option<String>,
    /// The reason of the innermost group with one that the entry comes through, once it is
    /// written out into a list ([`Groups::write_out`]).
    reason: Option<String>,
}

/// What an entry stands for.
enum Meaning<'e> {
    /// Itself.
    Text,
    /// The entries of the group of this name.
    Group(&'e str),
}

impl Entry {
    /// A group is named by a whole entry that starts with `@`; an `@` anywhere else is part of
    /// the entry, as in the item key of `'Model.fields["user@example.com"]'`.
    fn meaning(&self) -> Meaning<'_> {
        match self.text.strip_prefix('@') {
            Some(name) if self.table.is_none() => Meaning::Group(name),
            _ => Meaning::Text,
        }
    }

    /// The groups the entry names: itself, or the `@name` entries inside its table.
    fn references(&self) -> Vec<&str> {
        match (&self.table, self.meaning()) {
            (Some(table), _) => selector::group_references(table),
            (None, Meaning::Group(name)) => vec![name],
            (None, Meaning::Text) => Vec::new(),
        }
    }
}

/// A key of a contract or defaults table: a list of strings, or any other value as written.
#[derive(Debug, Clone)]
enum Field {
    List(Vec<Entry>),
    Value(toml::Value),
}

impl Field {
    /// The entries of a list.
    fn entries(&self) -> Option<&Vec<Entry>> {
        match self {
            Self::List(entries) => Some(entries),
            Self::Value(_) => None,
        }
    }
}

type Table = BTreeMap<String, Field>;

/// A defaults table with its lists written out, each key with the groups it uses.
type Defaults = BTreeMap<String, (Field, BTreeSet<usize>)>;

/// A group of `[groups]`.
struct Group {
    name: String,
    file: usize,
    offset: Option<usize>,
    entries: Vec<Entry>,
    /// The `reason` of a group written as a table.
    reason: Option<Placed>,
}

/// A string value and the byte offset where its file writes it.
type Placed = (String, Option<usize>);

/// Where a contract table is written.
#[derive(Debug, Clone, Default)]
struct Origin {
    file: usize,
    /// Where the table starts.
    offset: Option<usize>,
}

/// The contract tables, defaults tables, and groups of one file.
struct Settings {
    /// By kind, in [`HekiConfig::CONTRACT_KEYS`] order.
    tables: Vec<Vec<Table>>,
    /// Where each table of `tables` is written.
    origins: Vec<Vec<Origin>>,
    /// By kind, the defaults table and where it is written.
    defaults: Vec<Option<(Table, Origin)>>,
    groups: Vec<Group>,
    /// Where each `lambda-parameters` table of the file starts, in its order.
    lambda_tables: Vec<Option<usize>>,
}

impl Settings {
    /// Whether a contract table of the file holds a selector table whose `attributes` is a list,
    /// which the fold writes out as one table for each entry.
    fn writes_out(&self) -> bool {
        (self.tables.iter().flatten().flat_map(|table| table.iter())).any(|(_, field)| {
            matches!(field, Field::List(entries) if entries.iter().any(|e| {
                e.table.as_ref().is_some_and(selector::lists_attributes)
            }))
        })
    }
}

/// The table that holds the settings of a file of `layout`.
fn settings_mut(layout: ConfigLayout, table: &mut toml::Table) -> Option<&mut toml::Table> {
    let Some(prefix) = layout.table_prefix() else {
        return Some(table);
    };
    prefix
        .split('.')
        .try_fold(table, |t, part| t.get_mut(part)?.as_table_mut())
}

/// The entries of `item`, of the file at `file`, with their places, when it is an array of
/// strings and selector tables; `value` is the same array as `toml` reads it. An array of tables
/// (`[[effect-boundaries.scopes]]`) is the same list as the inline array of them.
fn entries(file: usize, item: &toml_edit::Item, value: &toml::Value) -> Option<Vec<Entry>> {
    let read = value.as_array()?;
    let written: Vec<Option<usize>> = match item.as_array_of_tables() {
        Some(tables) => tables.iter().map(|t| t.span().map(|s| s.start)).collect(),
        None => (item.as_array()?.iter())
            .map(|v| v.span().map(|s| s.start))
            .collect(),
    };
    (written.into_iter().zip(read))
        .map(|(offset, read)| {
            let table = read.as_table().cloned();
            let text = match &table {
                Some(table) => selector::written(table),
                None => read.as_str()?.to_owned(),
            };
            Some(Entry {
                text,
                table,
                file,
                offset,
                group: None,
                reason: None,
            })
        })
        .collect()
}

/// The entries of the group `item`, of the file at `file`, with their places, and its reason
/// with the place of its value: a list, or a table of `entries` and `reason` (a table without
/// `entries` is an empty group). `value` is the group as `toml` reads it.
fn group_of(
    file: usize,
    item: &toml_edit::Item,
    value: &toml::Value,
) -> Option<(Vec<Entry>, Option<Placed>)> {
    let Some(table) = item.as_table_like() else {
        return Some((entries(file, item, value)?, None));
    };
    let listed = match table.get(GROUP_ENTRIES) {
        Some(listed) => entries(file, listed, value.get(GROUP_ENTRIES)?)?,
        None => Vec::new(),
    };
    let reason = table.get(GROUP_REASON).and_then(|item| {
        let value = item.as_value()?;
        Some((value.as_str()?.to_owned(), value.span().map(|s| s.start)))
    });
    Some((listed, reason))
}

/// The keys of the contract or defaults table `value`, of the file at `file`, with the places
/// of their entries in `edit`, the same table as the file writes it. An `@name` entry of `layers`
/// or `independent` is the table of one layer, still named as written.
fn table_of(file: usize, value: &toml::Table, edit: Option<&dyn TableLike>) -> Table {
    value
        .iter()
        .map(|(key, v)| {
            // A list of tables in a key that takes no selector table is a value of its own.
            let layers = crate::layers::holds_layers(key);
            let listed = edit
                .and_then(|t| entries(file, t.get(key)?, v))
                .map(|mut listed| {
                    for entry in listed.iter_mut().filter(|_| layers) {
                        if let Meaning::Group(_) = entry.meaning() {
                            entry.table = Some(crate::layers::of_group(&entry.text));
                        }
                    }
                    listed
                })
                .filter(|listed| {
                    selector::takes_tables(key) || listed.iter().all(|e| e.table.is_none())
                });
            let field = listed.map_or_else(|| Field::Value(v.clone()), Field::List);
            (key.clone(), field)
        })
        .collect()
}

fn settings_of(index: usize, file: &File) -> Settings {
    let mut value: toml::Table = toml::from_str(&file.text).expect("a configuration that was read");
    let doc = file.doc().expect("a configuration that was read");
    let edit = settings_root(doc.as_table(), file.layout);
    let value = settings_mut(file.layout, &mut value).map(|v| &*v);
    let kinds = HekiConfig::CONTRACT_KEYS;
    let (tables, origins) = kinds
        .iter()
        .map(|kind| {
            let values = value.and_then(|v| v.get(*kind)?.as_array());
            let edits = edit
                .and_then(|e| e.get(kind))
                .map(tables_at)
                .unwrap_or_default();
            (values.into_iter().flatten())
                .filter_map(toml::Value::as_table)
                .enumerate()
                .map(|(i, t)| {
                    let edit = edits.get(i).copied();
                    let table = table_of(index, t, edit.map(|(e, _)| e));
                    (
                        table,
                        Origin {
                            file: index,
                            offset: edit.and_then(|(_, offset)| offset),
                        },
                    )
                })
                .unzip()
        })
        .unzip();
    let defaults = kinds
        .iter()
        .map(|kind| {
            let key = format!("{kind}{SUFFIX}");
            let t = value?.get(&key)?.as_table()?;
            let written = edit.and_then(|e| tables_at(e.get(&key)?).into_iter().next());
            let origin = Origin {
                file: index,
                offset: written.and_then(|(_, offset)| offset),
            };
            Some((table_of(index, t, written.map(|(t, _)| t)), origin))
        })
        .collect();
    let groups = edit.and_then(|e| e.get(GROUPS)?.as_table_like());
    let read_groups = value.and_then(|v| v.get(GROUPS));
    let groups = (groups.into_iter().flat_map(|t| {
        t.iter().filter_map(|(name, item)| {
            let offset = t.get_key_value(name)?.0.span().map(|s| s.start);
            Some((
                name,
                offset,
                group_of(index, item, read_groups?.get(name)?)?,
            ))
        })
    }))
    .map(|(name, offset, (listed, reason))| Group {
        name: name.to_owned(),
        file: index,
        offset,
        entries: (listed.into_iter())
            .map(|e| Entry {
                group: Some(name.to_owned()),
                ..e
            })
            .collect(),
        reason,
    })
    .collect();
    let lambda_tables = (edit.and_then(|e| e.get(LAMBDA_PARAMETERS)).map(tables_at))
        .unwrap_or_default()
        .into_iter()
        .map(|(_, offset)| offset)
        .collect();
    Settings {
        tables,
        origins,
        defaults,
        groups,
        lambda_tables,
    }
}

/// The groups of every file, checked over the whole graph; their entries are written out only
/// into the lists that use them.
struct Groups<'s> {
    defs: Vec<&'s Group>,
    by_name: HashMap<&'s str, usize>,
    /// By group: how many entries it writes out, saturated at `u64::MAX`.
    sizes: Vec<u64>,
}

impl<'s> Groups<'s> {
    /// The groups of `settings`, of `files`, each named as `shown` names its file.
    fn new(
        files: &[File],
        shown: &[String],
        settings: &'s [Settings],
    ) -> Result<Self, ConfigError> {
        let mut defs: Vec<&Group> = Vec::new();
        let mut by_name = HashMap::new();
        for group in settings.iter().flat_map(|s| &s.groups) {
            let file = &files[group.file];
            if let Some(&first) = by_name.get(group.name.as_str()) {
                let first: &Group = defs[first];
                let line = first
                    .offset
                    .map_or(1, |o| line_column(&files[first.file].text, o).0);
                let first = format!("{}:{line}", shown[first.file]);
                let problem = FoldProblem::GroupTwice {
                    name: group.name.clone(),
                    first,
                };
                return Err(file.error(group.offset, problem));
            }
            if group.entries.is_empty() {
                return Err(file.error(group.offset, FoldProblem::EmptyGroup(group.name.clone())));
            }
            if let Some((reason, at)) = &group.reason
                && reason.trim().is_empty()
            {
                return Err(file.error(*at, FoldProblem::EmptyReason(group.name.clone())));
            }
            by_name.insert(group.name.as_str(), defs.len());
            defs.push(group);
        }
        let mut groups = Self {
            sizes: Vec::new(),
            defs,
            by_name,
        };
        let mut sizes = vec![None; groups.defs.len()];
        for g in 0..groups.defs.len() {
            groups.size_of(files, g, &mut Vec::new(), &mut sizes)?;
        }
        groups.sizes = (sizes.into_iter())
            .map(|size| size.expect("every group is sized"))
            .collect();
        Ok(groups)
    }

    /// How many entries the group `g` writes out, each of its references checked on the way;
    /// `chain` holds the groups being sized, the outermost first.
    fn size_of(
        &self,
        files: &[File],
        g: usize,
        chain: &mut Vec<usize>,
        sizes: &mut [Option<u64>],
    ) -> Result<u64, ConfigError> {
        if let Some(size) = sizes[g] {
            return Ok(size);
        }
        chain.push(g);
        let mut size = 0u64;
        for entry in &self.defs[g].entries {
            let at = |problem| files[entry.file].error(entry.offset, problem);
            let references = entry.references();
            // A table is one entry, into which the groups it names are written out.
            // A list of `attributes` is written out as a table for each of its entries.
            if let Some(table) = &entry.table {
                size = size.saturating_add(selector::attribute_tables(table));
            } else if references.is_empty() {
                size = size.saturating_add(1);
            }
            let names = |groups: &[usize]| -> Vec<String> {
                (groups.iter())
                    .map(|c| self.defs[*c].name.clone())
                    .collect()
            };
            for name in references {
                let Some(&inner) = self.by_name.get(name) else {
                    let mut chain = names(chain);
                    chain.push(name.to_owned());
                    return Err(at(FoldProblem::UnknownGroup { chain }));
                };
                if let Some(start) = chain.iter().position(|c| *c == inner) {
                    let chain = names(&[&chain[start..], &[inner]].concat());
                    return Err(at(FoldProblem::GroupCycle { chain }));
                }
                size = size.saturating_add(self.size_of(files, inner, chain, sizes)?);
            }
        }
        chain.pop();
        sizes[g] = Some(size);
        Ok(size)
    }

    /// `field` with its list written out; the groups it uses join `used`.
    fn expand_field(
        &self,
        files: &[File],
        field: &Field,
        used: &mut BTreeSet<usize>,
    ) -> Result<Field, ConfigError> {
        let Field::List(entries) = field else {
            return Ok(field.clone());
        };
        // Sized before anything is written out, so a list past the limit costs nothing.
        let mut from_groups = 0u64;
        for entry in entries {
            for name in entry.references() {
                let at = |problem| files[entry.file].error(entry.offset, problem);
                let Some(&g) = self.by_name.get(name) else {
                    let chain = vec![name.to_owned()];
                    return Err(at(FoldProblem::UnknownGroup { chain }));
                };
                from_groups = from_groups.saturating_add(self.sizes[g]);
                if from_groups > MAX_GROUP_ENTRIES {
                    let group = name.to_owned();
                    return Err(at(FoldProblem::TooManyEntries { group }));
                }
            }
        }
        let mut out = Vec::new();
        for entry in entries {
            self.write_out(files, entry, None, &mut out, used)?;
        }
        Ok(Field::List(out))
    }

    /// `entry`, or the entries of the group it names, onto `out`, each with its reason: that of
    /// the innermost group with one on its way, `reason` being the one of the groups around
    /// `entry`; a table with the groups it names written out into it. The groups it reaches
    /// join `used`. Every reference is known and acyclic ([`Groups::new`]).
    fn write_out(
        &self,
        files: &[File],
        entry: &Entry,
        reason: Option<&str>,
        out: &mut Vec<Entry>,
        used: &mut BTreeSet<usize>,
    ) -> Result<(), ConfigError> {
        match (&entry.table, entry.meaning()) {
            (Some(table), _) => {
                let table = self.expand_table(files, entry, table, used)?;
                for table in selector::one_per_attribute(table) {
                    // Not `..entry.clone()`: that would copy the whole list of `attributes` once
                    // for each table written out.
                    out.push(Entry {
                        text: selector::written(&table),
                        table: Some(table),
                        file: entry.file,
                        offset: entry.offset,
                        group: entry.group.clone(),
                        reason: reason.map(str::to_owned),
                    });
                }
            }
            (None, Meaning::Text) => out.push(Entry {
                reason: reason.map(str::to_owned),
                ..entry.clone()
            }),
            (None, Meaning::Group(name)) => {
                let g = self.by_name[name];
                used.insert(g);
                let group = self.defs[g];
                let reason = (group.reason.as_ref()).map_or(reason, |(r, _)| Some(r.as_str()));
                for inner in &group.entries {
                    self.write_out(files, inner, reason, out, used)?;
                }
            }
        }
        Ok(())
    }

    /// `table`, a selector table of `entry`, with each `@name` entry of its
    /// [`selector::GROUP_KEYS`] lists replaced by the group's entries, and so the tables of
    /// its `exclude` and the class table of its `classes`. A group written into `modules` holds
    /// module globs only.
    fn expand_table(
        &self,
        files: &[File],
        entry: &Entry,
        table: &toml::Table,
        used: &mut BTreeSet<usize>,
    ) -> Result<toml::Table, ConfigError> {
        let mut out = table.clone();
        if let Some(toml::Value::Table(inner)) = table.get(selector::CLASSES) {
            let inner = self.expand_table(files, entry, inner, used)?;
            out.insert(selector::CLASSES.to_owned(), toml::Value::Table(inner));
        }
        for key in selector::GROUP_KEYS {
            let Some(items) = table.get(key).and_then(toml::Value::as_array) else {
                continue;
            };
            let mut written = Vec::new();
            for item in items {
                if let toml::Value::Table(inner) = item {
                    let inner = self.expand_table(files, entry, inner, used)?;
                    let parts = selector::one_per_attribute(inner).into_iter();
                    written.extend(parts.map(toml::Value::Table));
                    continue;
                }
                let text = item.as_str().unwrap_or_default();
                let named = Entry {
                    text: text.to_owned(),
                    table: None,
                    ..entry.clone()
                };
                let mut entries = Vec::new();
                self.write_out(files, &named, None, &mut entries, used)?;
                for e in entries {
                    match e.table {
                        None => written.push(toml::Value::String(e.text)),
                        Some(inner) if key == selector::EXCLUDE => {
                            written.push(toml::Value::Table(inner));
                        }
                        Some(_) => {
                            let problem = FoldProblem::TableInModules {
                                group: text.trim_start_matches('@').to_owned(),
                            };
                            return Err(files[entry.file].error(entry.offset, problem));
                        }
                    }
                }
            }
            out.insert(key.to_owned(), toml::Value::Array(written));
        }
        Ok(out)
    }
}

/// The configuration the files give, as the text of one file.
pub(crate) struct Folded {
    /// `None` when the main file is that text already: no file has a group, a defaults table,
    /// or an `include`.
    pub(crate) text: Option<String>,
    pub(crate) sources: ConfigSources,
}

/// The files of a configuration (the main file first, [`read_files`]) folded into one; `root`
/// is the project root that [`EntryPlace::file`] names files relative to.
pub(crate) fn fold(files: &[File], root: &Path) -> Result<Folded, ConfigError> {
    let settings: Vec<Settings> = files
        .iter()
        .enumerate()
        .map(|(i, f)| settings_of(i, f))
        .collect();
    let shown: Vec<String> = files.iter().map(|f| shown_path(&f.path, root)).collect();
    let groups = Groups::new(files, &shown, &settings)?;
    let Merged {
        tables: merged,
        origins,
        mut subjects,
        main_defaults,
        every_defaults,
        used,
        taken_from,
    } = merge(files, &settings, &groups)?;
    let kinds = HekiConfig::CONTRACT_KEYS;
    let mut sources = ConfigSources {
        included: files[1..].iter().map(|f| f.path.clone()).collect(),
        unused_groups: (groups.defs.iter().enumerate())
            .filter(|(g, _)| !used.contains(g))
            .map(|(_, group)| UnusedGroup {
                name: group.name.clone(),
                file: shown[group.file].clone(),
                line: group
                    .offset
                    .map_or(1, |o| line_column(&files[group.file].text, o).0),
            })
            .collect(),
        unused_defaults: Vec::new(),
        places: BTreeMap::new(),
        contracts: BTreeMap::new(),
        lambda_tables: Vec::new(),
        defaults: None,
        instances: Instances::default(),
    };
    let defined = Defined {
        files,
        starts: files.iter().map(|f| LineStarts::of(&f.text)).collect(),
        shown: &shown,
    };
    for (f, s) in settings.iter().enumerate() {
        for (k, kind) in kinds.iter().enumerate() {
            if let Some((_, origin)) = &s.defaults[k]
                && !taken_from.contains(&(f, k))
            {
                let at = defined.written(f, origin.offset).place;
                sources.unused_defaults.push(UnusedDefaults {
                    kind,
                    file: at.file,
                    line: at.line,
                    included: f != 0,
                });
            }
        }
    }
    // In the order the folded text writes the tables ([`written_out`]).
    sources.lambda_tables = (settings.iter().enumerate())
        .flat_map(|(file, s)| s.lambda_tables.iter().map(move |&at| (file, at)))
        .map(|(file, at)| defined.written(file, at))
        .collect();
    for (k, tables) in merged.iter().enumerate() {
        for (i, (table, origin)) in tables.iter().zip(&origins[k]).enumerate() {
            for (key, field) in table {
                if let Field::List(entries) = field {
                    taken(files, kinds[k], kinds[k], key, entries)?;
                }
            }
            let mut places = defined.contract(table, origin);
            places.subjects = std::mem::take(&mut subjects[k][i]);
            sources.place_contract((kinds[k], i), table, places, &defined);
        }
    }
    if every_defaults.iter().any(|tables| !tables.is_empty()) {
        sources.defaults = Some(Box::new(written_defaults(&every_defaults, &defined)));
    }
    let folds = files.len() > 1
        || settings.iter().any(|s| {
            !s.groups.is_empty() || s.defaults.iter().any(Option::is_some) || s.writes_out()
        });
    let text = folds.then(|| written_out(files, &merged, &main_defaults));
    Ok(Folded { text, sources })
}

impl ConfigSources {
    /// Record `places`, where `table`, the table of that kind and position, and its entries are
    /// written, and the places of the entries it takes from an included file or a group.
    fn place_contract(
        &mut self,
        (kind, position): (&str, usize),
        table: &Table,
        places: ContractPlaces,
        defined: &Defined<'_>,
    ) {
        self.contracts.insert((kind.to_owned(), position), places);
        for (key, entries) in table.iter().filter_map(|(k, f)| Some((k, f.entries()?))) {
            let places: Vec<Option<EntryPlace>> = entries
                .iter()
                .map(|e| (e.file != 0 || e.group.is_some()).then(|| defined.entry(e).place))
                .collect();
            if places.iter().any(Option::is_some) {
                (self.places).insert((kind.to_owned(), position, key.clone()), places);
            }
        }
    }
}

/// The defaults tables `every` (by kind, in file order) as the contracts of one text, and where
/// they and their entries are written.
fn written_defaults(every: &[Vec<(Table, Origin)>], defined: &Defined<'_>) -> WrittenDefaults {
    let mut sources = ConfigSources::default();
    let mut doc = toml::Table::new();
    for (kind, tables) in HekiConfig::CONTRACT_KEYS.iter().zip(every) {
        for (i, (table, origin)) in tables.iter().enumerate() {
            sources.place_contract((kind, i), table, defined.contract(table, origin), defined);
        }
        let tables = tables.iter().map(|(t, _)| toml::Value::Table(value_of(t)));
        doc.insert((*kind).to_owned(), toml::Value::Array(tables.collect()));
    }
    WrittenDefaults {
        text: toml::to_string(&doc).expect("a configuration table serializes"),
        sources,
    }
}

/// Whether the key `key` of a `kind` table (or its defaults table) takes the written-out
/// `entries`, said at the group's entry, as the folded text has no place: a selector table
/// where the key takes none, or a table or string the key's list does not take.
fn taken(
    files: &[File],
    kind: &str,
    table: &str,
    key: &str,
    entries: &[Entry],
) -> Result<(), ConfigError> {
    if let Some(entry) = entries.iter().find(|e| e.table.is_some())
        && !selector::takes_tables_in(kind, key)
    {
        let problem = FoldProblem::TableNotTaken {
            key: key.to_owned(),
            group: entry.group.clone().unwrap_or_default(),
        };
        return Err(files[entry.file].error(entry.offset, problem));
    }
    for entry in entries {
        let checked = match &entry.table {
            Some(t) => selector::check_table(kind, key, t),
            None => selector::check_pattern(kind, key, &entry.text),
        };
        if let Err(message) = checked {
            return Err(files[entry.file].value_error(entry.offset, (table, key), message));
        }
    }
    Ok(())
}

/// The contract tables of every file with their lists written out.
struct Merged {
    /// By kind, the main file's tables, then each included file's.
    tables: Vec<Vec<Table>>,
    /// Where each table of `tables` is written.
    origins: Vec<Vec<Origin>>,
    /// The lists of the subject keys of each table of `tables` as it writes them
    /// ([`ContractPlaces::subjects`]).
    subjects: Vec<Vec<Subjects>>,
    /// By kind, the main file's defaults table with its lists written out.
    main_defaults: Vec<Option<Defaults>>,
    /// By kind, the defaults table of each file that has one, with its lists written out, and
    /// where it is written.
    every_defaults: Vec<Vec<(Table, Origin)>>,
    /// The groups a table uses.
    used: BTreeSet<usize>,
    /// The defaults tables a table takes a key from, by file and kind.
    taken_from: BTreeSet<(usize, usize)>,
}

fn merge(files: &[File], settings: &[Settings], groups: &Groups) -> Result<Merged, ConfigError> {
    let kinds = HekiConfig::CONTRACT_KEYS;
    let mut used: BTreeSet<usize> = BTreeSet::new();
    // By file and kind: the defaults table with its lists written out, each key with the groups
    // it uses, which a table that takes the key uses.
    let mut defaults: Vec<Vec<Option<Defaults>>> = Vec::new();
    for s in settings {
        let of_file = (s.defaults.iter().zip(kinds).map(|(table, kind)| {
            let Some((table, _)) = table else {
                return Ok(None);
            };
            let keys = table.iter().map(|(key, field)| {
                let mut used = BTreeSet::new();
                let field = groups.expand_field(files, field, &mut used)?;
                if let Field::List(entries) = &field {
                    taken(files, kind, &format!("{kind}{SUFFIX}"), key, entries)?;
                }
                Ok((key.clone(), (field, used)))
            });
            keys.collect::<Result<Defaults, ConfigError>>().map(Some)
        }))
        .collect::<Result<_, _>>()?;
        defaults.push(of_file);
    }
    let mut merged: Vec<Vec<Table>> = vec![Vec::new(); kinds.len()];
    let mut origins: Vec<Vec<Origin>> = vec![Vec::new(); kinds.len()];
    let mut subjects: Vec<Vec<_>> = vec![Vec::new(); kinds.len()];
    let mut taken_from = BTreeSet::new();
    for (f, s) in settings.iter().enumerate() {
        for (k, tables) in s.tables.iter().enumerate() {
            origins[k].extend(s.origins[k].iter().cloned());
            for table in tables {
                // As the table takes each key below: its own, else a defaults table's.
                let raw_defaults = [&s.defaults[k], &settings[0].defaults[k]];
                let written = (crate::subject_keys(kinds[k]).iter())
                    .filter_map(|&key| {
                        let field = table.get(key).or_else(|| {
                            raw_defaults
                                .into_iter()
                                .flatten()
                                .find_map(|(d, _)| d.get(key))
                        });
                        let texts = field?.entries()?.iter().map(|e| e.text.clone()).collect();
                        Some((key.to_owned(), texts))
                    })
                    .collect();
                subjects[k].push(written);
                let mut expanded = Table::new();
                for (key, field) in table {
                    expanded.insert(key.clone(), groups.expand_field(files, field, &mut used)?);
                }
                // A table's own key, else its file's default, else the main file's.
                for file in [f, 0] {
                    for (key, (field, groups_of_key)) in defaults[file][k].iter().flatten() {
                        if !expanded.contains_key(key) {
                            taken_from.insert((file, k));
                            expanded.insert(key.clone(), field.clone());
                            used.extend(groups_of_key.iter().copied());
                        }
                    }
                }
                merged[k].push(expanded);
            }
        }
    }
    let mut every_defaults: Vec<Vec<(Table, Origin)>> = vec![Vec::new(); kinds.len()];
    for (of_file, s) in defaults.iter().zip(settings) {
        for ((every, table), written) in every_defaults.iter_mut().zip(of_file).zip(&s.defaults) {
            if let (Some(table), Some((_, origin))) = (table, written) {
                let fields = table
                    .iter()
                    .map(|(k, (field, _))| (k.clone(), field.clone()));
                every.push((fields.collect(), origin.clone()));
            }
        }
    }
    let main_defaults = defaults.swap_remove(0);
    Ok(Merged {
        tables: merged,
        origins,
        subjects,
        main_defaults,
        every_defaults,
        used,
        taken_from,
    })
}

/// What the places of a fold's contracts are read against: its files, as [`EntryPlace::file`]
/// names them (`shown`).
struct Defined<'f> {
    files: &'f [File],
    /// The line starts of each of `files`.
    starts: Vec<LineStarts>,
    shown: &'f [String],
}

impl Defined<'_> {
    /// Where `table`, written as `origin` says, and the entries of its lists are defined.
    fn contract(&self, table: &Table, origin: &Origin) -> ContractPlaces {
        let entries = (table.iter())
            .filter_map(|(key, field)| Some((key, field.entries()?)))
            .map(|(key, entries)| {
                let places = (entries.iter())
                    .map(|e| (e.text.clone(), self.entry(e)))
                    .collect();
                (key.clone(), places)
            })
            .collect();
        ContractPlaces {
            table: self.written(origin.file, origin.offset),
            entries,
            subjects: Vec::new(),
        }
    }

    /// The place at `offset` of the file at `file`.
    fn written(&self, file: usize, offset: Option<usize>) -> DefinedAt {
        let (line, column) = offset.map_or((1, 1), |o| {
            self.starts[file].line_column(&self.files[file].text, o)
        });
        DefinedAt {
            path: self.files[file].path.clone(),
            column,
            place: EntryPlace {
                file: self.shown[file].clone(),
                line,
                group: None,
                reason: None,
            },
        }
    }

    /// Where the entry `e` is written, with the group that lists it and its reason.
    fn entry(&self, e: &Entry) -> DefinedAt {
        let mut at = self.written(e.file, e.offset);
        at.place.group.clone_from(&e.group);
        at.place.reason.clone_from(&e.reason);
        at
    }
}

/// Where the entry `setting` names is written in a group, when a list of its contract took it
/// from one. The fold records where each entry it writes out comes from, so a group that holds
/// the same text but that no list of the contract uses is never named.
pub(crate) fn group_origin(main: &Path, setting: &Setting) -> Option<(PathBuf, (u32, u32))> {
    let kind = (HekiConfig::CONTRACT_KEYS.iter()).position(|k| *k == setting.table)?;
    let value = setting.value.as_deref()?;
    let text = settings_files::read(main).ok()?;
    let layout = ConfigLayout::of(main);
    // The project root only gives metadata that the places of entries do not depend on.
    let root = main.parent().unwrap_or(Path::new(""));
    layout.read(main, &text, root).ok()?;
    let files = read_files(layout, main, &text, None, root).ok()?;
    let settings: Vec<Settings> = (files.iter().enumerate())
        .map(|(i, f)| settings_of(i, f))
        .collect();
    let shown: Vec<String> = files.iter().map(|f| shown_path(&f.path, root)).collect();
    let groups = Groups::new(&files, &shown, &settings).ok()?;
    let merged = merge(&files, &settings, &groups).ok()?;
    let name_of = |table: &Table| match table.get("name") {
        Some(Field::Value(toml::Value::String(name))) => name.clone(),
        _ => String::new(),
    };
    // A contract without `name` is named by its subject, which no table writes, as
    // [`crate::problem::find_settings`] reads it.
    let wanted = (setting.entry.as_deref()).map(|name| {
        let tables = merged.tables[kind].iter();
        tables.map(name_of).find(|n| n == name).unwrap_or_default()
    });
    let named = |table: &&Table| wanted.as_ref().is_none_or(|name| name_of(table) == *name);
    let entry = (merged.tables[kind].iter().filter(named))
        .flat_map(|table| table.iter())
        .filter(|(key, _)| setting.key.as_deref().is_none_or(|k| k == key.as_str()))
        .filter_map(|(_, field)| field.entries())
        .flatten()
        .find(|e| e.group.is_some() && e.text == value)?;
    let file = &files[entry.file];
    Some((file.path.clone(), line_column(&file.text, entry.offset?)))
}

/// The main file with its contract tables replaced by `merged`, its groups removed, and its
/// defaults tables (`main_defaults`, by kind) written with their groups expanded, so a tool that
/// adds a table later takes the same values the tables did. Its settings table is there: a group, a defaults table, or an `include`
/// is in it, or in a file its `include` lists.
fn written_out(
    files: &[File],
    merged: &[Vec<Table>],
    main_defaults: &[Option<Defaults>],
) -> String {
    let main = &files[0];
    let mut doc: toml::Table = toml::from_str(&main.text).expect("a configuration that was read");
    let settings = settings_mut(main.layout, &mut doc).expect("a configuration with settings");
    settings.remove(GROUPS);
    // The `lambda-parameters` tables of every file, in the order of the files.
    let mut lambda_parameters = Vec::new();
    if let Some(toml::Value::Array(own)) = settings.remove(LAMBDA_PARAMETERS) {
        lambda_parameters.extend(own);
    }
    for file in &files[1..] {
        let included: toml::Table = toml::from_str(&file.text).expect("a file that was read");
        if let Some(toml::Value::Array(tables)) = included.get(LAMBDA_PARAMETERS) {
            lambda_parameters.extend(tables.iter().cloned());
        }
    }
    if !lambda_parameters.is_empty() {
        settings.insert(
            LAMBDA_PARAMETERS.to_owned(),
            toml::Value::Array(lambda_parameters),
        );
    }
    for ((kind, tables), defaults) in HekiConfig::CONTRACT_KEYS
        .iter()
        .zip(merged)
        .zip(main_defaults)
    {
        let defaults_key = format!("{kind}{SUFFIX}");
        settings.remove(&defaults_key);
        if let Some(defaults) = defaults {
            let table: Table = defaults
                .iter()
                .map(|(k, (f, _))| (k.clone(), f.clone()))
                .collect();
            settings.insert(defaults_key, toml::Value::Table(value_of(&table)));
        }
        settings.remove(*kind);
        if tables.is_empty() {
            continue;
        }
        let tables = tables
            .iter()
            .map(|t| toml::Value::Table(value_of(t)))
            .collect();
        settings.insert((*kind).to_owned(), toml::Value::Array(tables));
    }
    toml::to_string(&doc).expect("a configuration table serializes")
}

fn value_of(table: &Table) -> toml::Table {
    table
        .iter()
        .map(|(key, field)| {
            let value = match field {
                Field::List(entries) => toml::Value::Array(
                    (entries.iter())
                        .map(|e| match &e.table {
                            Some(table) => toml::Value::Table(table.clone()),
                            None => toml::Value::String(e.text.clone()),
                        })
                        .collect(),
                ),
                Field::Value(v) => v.clone(),
            };
            (key.clone(), value)
        })
        .collect()
}

/// `path` relative to `root` in POSIX form, as warnings name a file; as given when it is not
/// below the root.
pub fn shown_path(path: &Path, root: &Path) -> String {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let rel = resolved.strip_prefix(&root).unwrap_or(path);
    let text = rel.to_string_lossy();
    #[cfg(windows)]
    {
        text.replace('\\', "/")
    }
    #[cfg(not(windows))]
    text.into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shown_path_keeps_single_leading_slash_outside_root() {
        let root = std::env::temp_dir().join("heki_shown_path_root");
        let inside = root.join("contracts").join("rules.toml");
        assert_eq!(shown_path(&inside, &root), "contracts/rules.toml");
        let outside = Path::new("/nonexistent/cfg/heki.toml");
        assert_eq!(shown_path(outside, &root), "/nonexistent/cfg/heki.toml");
        let relative = Path::new("../cfg/heki.toml");
        assert_eq!(shown_path(relative, &root), "../cfg/heki.toml");
    }
}
