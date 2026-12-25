//! Selector tables: the inline tables a list of classes or functions takes beside its patterns
//! (`{ modules = ["pkg.parser.*"], subclasses-of = ["typing.Protocol"] }`). The keys of one
//! table must all hold, the entries of a list add up, and the entries of a table's `exclude`
//! remove what they select from the table's selection. An attribute table names members:
//! `{ classes = { modules = ["pkg.*"] }, attributes = "_[!_]*" }`, and a table of module names
//! names a name in the namespace of the modules a glob names:
//! `{ modules = ["pkg.*"], names = ["REGISTRY"] }`. An import pair table
//! (`{ importer = "pkg.cli", imported = "pkg.db" }`) is an entry of an import boundary's `exclude`. A
//! passed-to table (`{ passed-to = "pkg.passes.PassSpec", parameter = "when" }`) names
//! the functions and lambdas the calls of a callable pass to one of its parameters.

use serde::de::{Error as _, value::MapAccessDeserializer};
use serde::{Deserialize, Serialize};

/// What the entries of a list select, which says the keys its tables take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Class,
    Function,
    Attribute,
}

impl Kind {
    fn word(self) -> &'static str {
        match self {
            Self::Class => "class",
            Self::Function => "function",
            Self::Attribute => "attribute",
        }
    }
}

/// Every key of a selector table, in the order a table is written out, with the kinds of list
/// whose tables take it.
const KEYS: [(&str, &[&str]); 13] = [
    ("importer", &[PAIR]),
    ("imported", &[PAIR]),
    (PASSED_TO, &[PASSED_TO]),
    (PARAMETER, &[PASSED_TO]),
    ("classes", &["attribute"]),
    ("modules", &["class", "function", "module"]),
    ("names", &["class", "function"]),
    ("subclasses-of", &["class", "function"]),
    ("decorated-with", &["class", "function"]),
    ("methods", &["function"]),
    ("attributes", &["attribute"]),
    ("key", &["attribute"]),
    ("exclude", &["class", "function", "attribute", "module"]),
];

/// The word of an import pair table in [`KEYS`].
const PAIR: &str = "import pair";

/// The key of a passed-to table naming the callable, and the word of the table in [`KEYS`].
const PASSED_TO: &str = "passed-to";

/// The key of a passed-to table naming the parameter.
const PARAMETER: &str = "parameter";

/// The word of an attribute table in [`KEYS`].
const ATTRIBUTE: &str = "attribute";

/// The word of a function table in [`KEYS`].
const FUNCTION: &str = "function";

/// The keys of the contracts whose entries are module patterns and pairs of an importing and an
/// imported module pattern, which take import pair tables.
const PAIR_LISTS: [(&str, &str); 1] = [("import-boundaries", EXCLUDE)];

/// The key whose entries are entries of the table's own list, removed from its selection.
pub(crate) const EXCLUDE: &str = "exclude";

/// The keys of a selector table in which an `@name` entry stands for the entries of a group.
pub(crate) const GROUP_KEYS: [&str; 2] = ["modules", EXCLUDE];

/// The key whose value may be a class table, itself with [`GROUP_KEYS`].
pub(crate) const CLASSES: &str = "classes";

/// The keys of the contracts whose entries are classes, by contract kind.
const CLASS_LISTS: [(&str, &str); 3] = [
    ("write-owners", "allowed-protocols"),
    ("read-owners", "allowed-protocols"),
    ("call-owners", "allowed-protocols"),
];

/// The keys of the contracts whose entries are functions, by contract kind.
const FUNCTION_LISTS: [(&str, &str); 13] = [
    ("write-owners", "allowed-writers"),
    ("write-owners", "forbidden-writers"),
    ("read-owners", "allowed-readers"),
    ("read-owners", "forbidden-readers"),
    ("call-owners", "targets"),
    ("call-owners", "allowed-callers"),
    ("call-owners", "forbidden-callers"),
    ("invalidation", "invalidators"),
    ("invalidation", "allowed-writers"),
    ("effect-boundaries", "scopes"),
    ("effect-boundaries", "exclude"),
    ("effect-boundaries", "allow-calls"),
    ("walk-mirrors", "ends-at"),
];

/// The keys of the contracts whose entries are attributes of classes and names of modules, which
/// take attribute tables and tables of module names, by contract kind: the targets of the owner
/// contracts that name members, and the read and write lists of an effect boundary.
const ATTRIBUTE_LISTS: [(&str, &str); 6] = [
    ("write-owners", "targets"),
    ("read-owners", "targets"),
    ("effect-boundaries", "forbid-writes"),
    ("effect-boundaries", "forbid-reads"),
    ("effect-boundaries", "allow-writes"),
    ("effect-boundaries", "allow-reads"),
];

/// Whether the key `key` of a contract of some kind takes selector tables.
pub(crate) fn takes_tables(key: &str) -> bool {
    (CLASS_LISTS.iter())
        .chain(&FUNCTION_LISTS)
        .chain(&ATTRIBUTE_LISTS)
        .chain(&PAIR_LISTS)
        .any(|&(_, k)| k == key)
        || crate::layers::holds_layers(key)
}

/// Whether the key `key` of a `contract` table (or its defaults table) takes tables: selector
/// tables (and passed-to tables in `scopes`, tables of module names in a list of attributes), or
/// import pair tables, or tables of one layer.
pub(crate) fn takes_tables_in(contract: &str, key: &str) -> bool {
    kind_of(contract, key).is_some()
        || PAIR_LISTS.contains(&(contract, key))
        || holds_layers(contract, key)
}

/// Whether the key `key` of a `contract` table takes tables of module names: a list of
/// attributes, such as a read or write list of an effect boundary.
pub fn takes_names_tables(contract: &str, key: &str) -> bool {
    ATTRIBUTE_LISTS.contains(&(contract, key))
}

/// Whether the key `key` of a `contract` table takes function tables.
pub fn takes_function_tables(contract: &str, key: &str) -> bool {
    kind_of(contract, key) == Some(Kind::Function)
}

/// Whether the entries of the key `key` of a `contract` table are layers, module patterns and
/// tables of them.
fn holds_layers(contract: &str, key: &str) -> bool {
    contract == "import-boundaries" && crate::layers::holds_layers(key)
}

/// What the entries of the key `key` of a `contract` table (or its defaults table) select,
/// when it takes selector tables.
pub(crate) fn kind_of(contract: &str, key: &str) -> Option<Kind> {
    let listed = |lists: &[(&str, &str)]| lists.iter().any(|&(c, k)| c == contract && k == key);
    if listed(&CLASS_LISTS) {
        Some(Kind::Class)
    } else if listed(&FUNCTION_LISTS) {
        Some(Kind::Function)
    } else {
        listed(&ATTRIBUTE_LISTS).then_some(Kind::Attribute)
    }
}

/// Why the selector table `table`, an entry of the key `key` of a `contract` table (or its
/// defaults table), is none: what reading the list says of it. `Ok` for a key whose entries are
/// not selector tables (the fold has refused a table written into such a key before it asks).
pub(crate) fn check_table(contract: &str, key: &str, table: &toml::Table) -> Result<(), String> {
    match kind_of(contract, key) {
        Some(Kind::Class) => class_table(table).map(drop),
        Some(Kind::Function) if is_passed_to(table) && key == "scopes" => {
            passed_to_table(table).map(drop)
        }
        Some(Kind::Function) if is_call_targets(contract, key) && is_methods_table(table) => {
            methods_table(table).map(drop)
        }
        Some(Kind::Function) => function_table(table).map(drop),
        Some(Kind::Attribute) if is_names_table(table) => names_table(table).map(drop),
        Some(Kind::Attribute) => attribute_table(table).map(drop),
        None if holds_layers(contract, key) => crate::layers::layer_table(table).map(drop),
        None => PAIR_LISTS
            .contains(&(contract, key))
            .then_some(table)
            .map_or(Ok(()), |t| pair_table(t).map(drop)),
    }
}

/// Why the string `pattern`, an entry of the key `key` of a `contract` table (or its defaults
/// table), is not taken: it is the arrow shorthand of an import pair, and the key takes import
/// pair tables. `Ok` for every other string.
pub(crate) fn check_pattern(contract: &str, key: &str, pattern: &str) -> Result<(), String> {
    match pattern.split_once("->") {
        Some(sides) if PAIR_LISTS.contains(&(contract, key)) => Err(removed_arrow(pattern, sides)),
        _ => Ok(()),
    }
}

/// An entry of a list of classes: a class pattern, as the list takes it, or a selector table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum ClassEntry {
    Pattern(String),
    Table(ClassTable),
}

impl ClassEntry {
    /// The entry as reports and baselines name it: the pattern, or the table in its inline
    /// form.
    pub fn text(&self) -> &str {
        match self {
            Self::Pattern(text) => text,
            Self::Table(table) => &table.text,
        }
    }
}

impl From<&str> for ClassEntry {
    fn from(pattern: &str) -> Self {
        Self::Pattern(pattern.to_owned())
    }
}

impl<'de> Deserialize<'de> for ClassEntry {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Entry;
        impl<'de> serde::de::Visitor<'de> for Entry {
            type Value = ClassEntry;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a class pattern, or a table selecting classes")
            }

            fn visit_str<E: serde::de::Error>(self, pattern: &str) -> Result<Self::Value, E> {
                Ok(ClassEntry::Pattern(pattern.to_owned()))
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<Self::Value, A::Error> {
                let table = toml::Table::deserialize(MapAccessDeserializer::new(map))?;
                class_table(&table)
                    .map(ClassEntry::Table)
                    .map_err(A::Error::custom)
            }
        }
        deserializer.deserialize_any(Entry)
    }
}

/// An entry of the `exclude` of an import boundary: a pattern of importers the contract does not
/// judge, or an import pair table naming imports it accepts. An `@name` entry stands for the
/// entries of a group: the configuration as written holds it as a pattern, and the folded one
/// its group's entries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum ImportExclusion {
    Importers(String),
    Pair(PairTable),
}

impl ImportExclusion {
    /// The entry as reports and baselines name it: the pattern, or the table in its inline form.
    pub fn text(&self) -> &str {
        match self {
            Self::Importers(text) => text,
            Self::Pair(pair) => pair.text(),
        }
    }
}

impl<'de> Deserialize<'de> for ImportExclusion {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Entry;
        impl<'de> serde::de::Visitor<'de> for Entry {
            type Value = ImportExclusion;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a module pattern, or a table with `importer` and `imported`")
            }

            fn visit_str<E: serde::de::Error>(self, pattern: &str) -> Result<Self::Value, E> {
                if let Some(sides) = pattern.split_once("->") {
                    return Err(E::custom(removed_arrow(pattern, sides)));
                }
                Ok(ImportExclusion::Importers(pattern.to_owned()))
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<Self::Value, A::Error> {
                let table = toml::Table::deserialize(MapAccessDeserializer::new(map))?;
                pair_table(&table)
                    .map(ImportExclusion::Pair)
                    .map_err(A::Error::custom)
            }
        }
        deserializer.deserialize_any(Entry)
    }
}

/// An import pair table: the imports of the modules `importer` matches of what `imported`
/// matches.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct PairTable {
    /// The importing modules: a module name or a glob.
    pub importer: String,
    /// The imported modules: a module name, a glob, a group, or a name of a module
    /// (`module:name`).
    pub imported: String,
    /// The table in its inline form ([`written`]).
    #[serde(skip)]
    text: String,
}

impl PairTable {
    /// The entry as reports and baselines name it: the table in its inline form.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// The importing and the imported pattern, or `None` when a side is empty.
    pub fn sides(&self) -> Option<(&str, &str)> {
        let (importer, imported) = (self.importer.trim(), self.imported.trim());
        (!importer.is_empty() && !imported.is_empty()).then_some((importer, imported))
    }
}

/// Why the string `pair`, the arrow shorthand of an import pair (`"importer -> imported"`) whose
/// sides are `importer` and `imported`, is not taken: it is removed, with the table that says it.
fn removed_arrow(pair: &str, (importer, imported): (&str, &str)) -> String {
    let table = format!(
        "{{ importer = {}, imported = {} }}",
        quoted(importer.trim()),
        quoted(imported.trim())
    );
    format!("the arrow shorthand `{pair}` is removed: write the pair as a table, `{table}`")
}

/// `table` read as an import pair table: `importer` and `imported`, each a string, and no
/// other key.
fn pair_table(table: &toml::Table) -> Result<PairTable, String> {
    if let Some(key) = (table.keys()).find(|key| *key != "importer" && *key != "imported") {
        return Err(format!(
            "unknown key `{key}` in an import pair table, which takes `importer` and `imported`"
        ));
    }
    let side = |key: &str| match table.get(key) {
        Some(toml::Value::String(text)) => Ok(text.clone()),
        Some(_) => Err(format!(
            "`{key}` of an import pair table is a module pattern, written as a string"
        )),
        None => Err(format!(
            "an import pair table takes both `importer` and `imported`, and this one has no `{key}`"
        )),
    };
    Ok(PairTable {
        importer: side("importer")?,
        imported: side("imported")?,
        text: written(table),
    })
}

/// An entry of the `scopes` of an effect boundary: an entry of a list of functions (a pattern or
/// a function table) naming code, or a passed-to table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum ScopeEntry {
    Code(FunctionEntry),
    PassedTo(PassedTo),
}

impl ScopeEntry {
    /// The entry as reports and baselines name it: the pattern, or the table in its inline form.
    pub fn text(&self) -> &str {
        match self {
            Self::Code(entry) => entry.text(),
            Self::PassedTo(table) => &table.text,
        }
    }

    /// The entry naming code, when the entry is one.
    pub fn code(&self) -> Option<&FunctionEntry> {
        match self {
            Self::Code(entry) => Some(entry),
            Self::PassedTo(_) => None,
        }
    }

    /// The passed-to table, when the entry is one.
    pub fn passed_to(&self) -> Option<&PassedTo> {
        match self {
            Self::Code(_) => None,
            Self::PassedTo(table) => Some(table),
        }
    }
}

impl From<&str> for ScopeEntry {
    fn from(pattern: &str) -> Self {
        Self::Code(pattern.into())
    }
}

impl<'de> Deserialize<'de> for ScopeEntry {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Entry;
        impl<'de> serde::de::Visitor<'de> for Entry {
            type Value = ScopeEntry;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(
                    "a function pattern, a table selecting functions, or a table with `passed-to` \
                     and `parameter`",
                )
            }

            fn visit_str<E: serde::de::Error>(self, pattern: &str) -> Result<Self::Value, E> {
                Ok(ScopeEntry::Code(pattern.into()))
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<Self::Value, A::Error> {
                let table = toml::Table::deserialize(MapAccessDeserializer::new(map))?;
                if is_passed_to(&table) {
                    passed_to_table(&table).map(ScopeEntry::PassedTo)
                } else {
                    function_table(&table)
                        .map(|table| ScopeEntry::Code(FunctionEntry::Table(Box::new(table))))
                }
                .map_err(A::Error::custom)
            }
        }
        deserializer.deserialize_any(Entry)
    }
}

/// A passed-to table: every function and lambda the calls of the class or function `passed-to`,
/// in any module, pass to its parameter `parameter`, by keyword or at its position.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case")]
#[schemars(deny_unknown_fields)]
pub struct PassedTo {
    /// The called class or function by its qualified name: the module that defines it and its
    /// name (`pkg.passes.PassSpec`).
    pub passed_to: String,
    /// The name of the parameter.
    pub parameter: String,
    /// The table in its inline form ([`written`]).
    #[serde(skip)]
    text: String,
}

/// Whether the table of a `scopes` list is a passed-to table: it has `passed-to` or `parameter`,
/// or a key no table takes that is near one of them (`param`, `passed_to`).
pub(crate) fn is_passed_to(table: &toml::Table) -> bool {
    table.keys().any(|key| {
        key == PASSED_TO
            || key == PARAMETER
            || (!KEYS.iter().any(|(known, _)| known == key)
                && !crate::problem::nearest(key, [PASSED_TO, PARAMETER]).is_empty())
    })
}

/// `table` read as a passed-to table: `passed-to` and `parameter`, each a string, and no other
/// key. A key near one of them is taken for it, and any other key names the callable when
/// `passed-to` is missing.
fn passed_to_table(table: &toml::Table) -> Result<PassedTo, String> {
    let taken = "a passed-to table takes `passed-to` and `parameter`";
    if let Some(key) = (table.keys()).find(|key| *key != PASSED_TO && *key != PARAMETER) {
        let near = crate::problem::nearest(key, [PASSED_TO, PARAMETER]);
        let help = match (near.first(), KEYS.iter().find(|(known, _)| known == key)) {
            (Some(near), _) => format!(": did you mean `{near}`?"),
            (None, Some((_, kinds))) => {
                format!(", and `{key}` is a key of {} tables", kinds.join(" and "))
            }
            (None, None) if !table.contains_key(PASSED_TO) => {
                ": name the called class or function with `passed-to`".to_owned()
            }
            (None, None) => String::new(),
        };
        return Err(format!("{taken}, and not `{key}`{help}"));
    }
    let value = |key: &str| match table.get(key) {
        Some(toml::Value::String(text)) => Ok(text.clone()),
        Some(_) => Err(format!(
            "`{key}` of a passed-to table is written as a string"
        )),
        None => Err(format!("{taken}, and this one has no `{key}`")),
    };
    Ok(PassedTo {
        passed_to: value(PASSED_TO)?,
        parameter: value(PARAMETER)?,
        text: written(table),
    })
}

impl PassedTo {
    /// The table in its inline form (`{ passed-to = "pkg.passes.PassSpec", parameter = "when" }`).
    pub fn text(&self) -> &str {
        &self.text
    }

    /// The passed-to table naming the parameter `parameter` of the callable `passed_to`.
    pub fn new(passed_to: &str, parameter: &str) -> Self {
        let table = toml::Table::from_iter([
            (PASSED_TO.to_owned(), toml::Value::from(passed_to)),
            (PARAMETER.to_owned(), toml::Value::from(parameter)),
        ]);
        Self {
            passed_to: passed_to.to_owned(),
            parameter: parameter.to_owned(),
            text: written(&table),
        }
    }
}

/// A selector table of a list of classes: the project classes every key of it selects, apart
/// from those its `exclude` entries select. In a key whose patterns take in subclasses, so do
/// the classes a table selects, before `exclude` applies.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(default, rename_all = "kebab-case")]
#[schemars(
    deny_unknown_fields,
    extend("anyOf" = [
        {"required": ["modules"]},
        {"required": ["names"]},
        {"required": ["subclasses-of"]},
        {"required": ["decorated-with"]},
    ])
)]
pub struct ClassTable {
    /// Module globs (`*` spans dots): the classes defined in one of these modules. An `@name`
    /// entry stands for the entries of a group.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(min = 1))]
    pub modules: Vec<String>,
    /// Qualname globs (`Outer.Inner`, `*Host`, `*.<locals>.*`): the classes whose qualname
    /// inside their module matches one.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(min = 1))]
    pub names: Vec<String>,
    /// Classes by their full dotted name (`typing.Protocol`, `pkg.model.Base`): the project
    /// classes with one of them in their MRO, directly or not, as `issubclass` tells.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(min = 1))]
    pub subclasses_of: Vec<String>,
    /// Decorators by the object they are bound to (`pkg.store.register`): the classes carrying
    /// one.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(min = 1))]
    pub decorated_with: Vec<String>,
    /// Entries of the list (patterns or tables) whose classes the table leaves out. An
    /// `@name` entry stands for the entries of a group.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(min = 1))]
    pub exclude: Vec<ClassEntry>,
    #[serde(skip)]
    text: String,
}

/// The strings of the list at `key` of `table`, empty when the table has no such key.
pub(crate) fn globs(table: &toml::Table, key: &str) -> Result<Vec<String>, String> {
    let Some(value) = table.get(key) else {
        return Ok(Vec::new());
    };
    let listed = (value.as_array().into_iter().flatten())
        .map(|v| v.as_str().map(str::to_owned))
        .collect::<Option<Vec<String>>>();
    match listed {
        Some(listed) if !listed.is_empty() => Ok(listed),
        _ => Err(format!("`{key}` takes a non-empty list of strings")),
    }
}

/// The entries of the `exclude` of `table`, each read by `entry`.
fn excluded<T>(
    table: &toml::Table,
    entry: fn(&toml::Value) -> Result<T, String>,
) -> Result<Vec<T>, String> {
    match table.get(EXCLUDE).map(toml::Value::as_array) {
        None => Ok(Vec::new()),
        Some(Some(items)) if !items.is_empty() => items.iter().map(entry).collect(),
        Some(_) => Err(format!("`{EXCLUDE}` takes a non-empty list")),
    }
}

/// The class table `table` writes, or why it is none.
fn class_table(table: &toml::Table) -> Result<ClassTable, String> {
    check_keys(Kind::Class, table)?;
    Ok(ClassTable {
        modules: globs(table, "modules")?,
        names: globs(table, "names")?,
        subclasses_of: globs(table, "subclasses-of")?,
        decorated_with: globs(table, "decorated-with")?,
        exclude: excluded(table, class_entry)?,
        text: written(table),
    })
}

/// An entry of a class table's `exclude`.
fn class_entry(value: &toml::Value) -> Result<ClassEntry, String> {
    match value {
        toml::Value::String(pattern) => Ok(ClassEntry::Pattern(pattern.clone())),
        toml::Value::Table(table) => class_table(table).map(ClassEntry::Table),
        _ => Err(format!(
            "an `{EXCLUDE}` entry is a class pattern or a table selecting classes"
        )),
    }
}

/// Whether the key `key` of a `contract` table is the list of `call-owners` targets, whose
/// entries are also attribute tables.
fn is_call_targets(contract: &str, key: &str) -> bool {
    (contract, key) == ("call-owners", "targets")
}

/// Whether `table` is an attribute table: it has a key only attribute tables take.
fn is_methods_table(table: &toml::Table) -> bool {
    table_kind(table) == Some(ATTRIBUTE)
}

/// The attribute table `table`, as an entry of the `call-owners` `targets` takes it: it names
/// methods, so neither it nor an `exclude` entry of it names a key.
fn methods_table(table: &toml::Table) -> Result<AttributeTable, String> {
    let attributes = attribute_table(table)?;
    if attributes.key.is_some() {
        return Err(
            "a call target names a method, not a key: remove `key` from the table".to_owned(),
        );
    }
    match attributes.exclude.iter().find(|e| names_a_key(e)) {
        None => Ok(attributes),
        Some(entry) => Err(format!(
            "a call target names a method, not a key: remove the key from its `exclude` entry `{}`",
            entry.text()
        )),
    }
}

/// Whether the `exclude` entry `entry` names entries under a key (a table with `key`, a target
/// ending in one, `Class.attr["key"]`), or an `exclude` entry of it does.
fn names_a_key(entry: &AttributeEntry) -> bool {
    match entry {
        AttributeEntry::Table(table) => {
            table.key.is_some() || table.exclude.iter().any(names_a_key)
        }
        entry => entry.text().ends_with("\"]") || entry.text().ends_with("']"),
    }
}

/// An entry of the `targets` of a `call-owners` contract: a function pattern or table, as the
/// other lists of functions take it, or an attribute table, which names the methods the
/// classes it selects define whose names match its `attributes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum CallOwnerTarget {
    Entry(FunctionEntry),
    Methods(Box<AttributeTable>),
}

impl CallOwnerTarget {
    /// The entry as reports and baselines name it: the pattern, or the table in its inline
    /// form.
    pub fn text(&self) -> &str {
        match self {
            Self::Entry(entry) => entry.text(),
            Self::Methods(table) => &table.text,
        }
    }

    /// The pattern, when the entry is one.
    pub fn pattern(&self) -> Option<&str> {
        match self {
            Self::Entry(entry) => entry.pattern(),
            Self::Methods(_) => None,
        }
    }
}

impl<T: Into<FunctionEntry>> From<T> for CallOwnerTarget {
    fn from(entry: T) -> Self {
        Self::Entry(entry.into())
    }
}

impl<'de> Deserialize<'de> for CallOwnerTarget {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Entry;
        impl<'de> serde::de::Visitor<'de> for Entry {
            type Value = CallOwnerTarget;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a function pattern, or a table selecting functions or methods")
            }

            fn visit_str<E: serde::de::Error>(self, pattern: &str) -> Result<Self::Value, E> {
                Ok(CallOwnerTarget::Entry(FunctionEntry::from_text(
                    pattern.to_owned(),
                )))
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<Self::Value, A::Error> {
                let table = toml::Table::deserialize(MapAccessDeserializer::new(map))?;
                match is_methods_table(&table) {
                    true => methods_table(&table).map(|t| CallOwnerTarget::Methods(Box::new(t))),
                    false => function_table(&table)
                        .map(|t| CallOwnerTarget::Entry(FunctionEntry::Table(Box::new(t)))),
                }
                .map_err(A::Error::custom)
            }
        }
        deserializer.deserialize_any(Entry)
    }
}

/// The entry of a list of functions naming the code of the project's test modules: a table
/// selecting them ([`FunctionTable::tests`]), written as this name.
pub const TESTS: &str = "<tests>";

/// An entry of a list of functions: a function pattern, as the list takes it, or a selector
/// table.
#[derive(Debug, Clone, PartialEq, Eq, schemars::JsonSchema)]
#[serde(untagged)]
pub enum FunctionEntry {
    Pattern(String),
    Table(Box<FunctionTable>),
}

impl FunctionEntry {
    /// The entry `text` writes: a pattern, or the table [`TESTS`] stands for.
    fn from_text(text: String) -> Self {
        if text == TESTS {
            Self::Table(Box::new(FunctionTable::tests()))
        } else {
            Self::Pattern(text)
        }
    }

    /// The entry as reports and baselines name it: the pattern, or the table in its inline
    /// form.
    pub fn text(&self) -> &str {
        match self {
            Self::Pattern(text) => text,
            Self::Table(table) => &table.text,
        }
    }

    /// The pattern, when the entry is one.
    pub fn pattern(&self) -> Option<&str> {
        match self {
            Self::Pattern(text) => Some(text),
            Self::Table(_) => None,
        }
    }

    /// Whether the entry is [`TESTS`].
    pub fn names_the_tests(&self) -> bool {
        matches!(self, Self::Table(table) if table.tests)
    }

    /// Leave no code in the list `allowed`. One with [`TESTS`] keeps the entry, naming nobody: it
    /// also says which calls the contract is judged by.
    pub fn allow_nobody(allowed: &mut Vec<Self>) {
        let tests = allowed.iter().any(Self::names_the_tests);
        allowed.clear();
        allowed.extend(tests.then(|| Self::Table(Box::new(FunctionTable::no_tests()))));
    }
}

impl From<&str> for FunctionEntry {
    fn from(pattern: &str) -> Self {
        Self::from_text(pattern.to_owned())
    }
}

impl From<String> for FunctionEntry {
    fn from(pattern: String) -> Self {
        Self::from_text(pattern)
    }
}

/// An entry is written as the configuration takes it: [`TESTS`] as its name.
impl Serialize for FunctionEntry {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Table(table) if !table.tests => table.serialize(serializer),
            _ => serializer.serialize_str(self.text()),
        }
    }
}

impl PartialEq<&str> for FunctionEntry {
    fn eq(&self, other: &&str) -> bool {
        self.pattern() == Some(*other)
    }
}

impl<'de> Deserialize<'de> for FunctionEntry {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Entry;
        impl<'de> serde::de::Visitor<'de> for Entry {
            type Value = FunctionEntry;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a function pattern, or a table selecting functions")
            }

            fn visit_str<E: serde::de::Error>(self, pattern: &str) -> Result<Self::Value, E> {
                Ok(pattern.into())
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<Self::Value, A::Error> {
                let table = toml::Table::deserialize(MapAccessDeserializer::new(map))?;
                function_table(&table)
                    .map(|table| FunctionEntry::Table(Box::new(table)))
                    .map_err(A::Error::custom)
            }
        }
        deserializer.deserialize_any(Entry)
    }
}

/// A selector table of a list of functions: the project functions and methods every key of it
/// selects, apart from those its `exclude` entries select.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(default, rename_all = "kebab-case")]
#[schemars(
    deny_unknown_fields,
    extend("anyOf" = [
        {"required": ["modules"]},
        {"required": ["names"]},
        {"required": ["subclasses-of"]},
        {"required": ["decorated-with"]},
        {"required": ["methods"]},
    ])
)]
pub struct FunctionTable {
    /// Module globs (`*` spans dots): the code of these modules, their functions, class bodies,
    /// and module bodies. An `@name` entry stands for the entries of a group.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(min = 1))]
    pub modules: Vec<String>,
    /// Qualname globs (`run_*`, `Store.*`, `*.<locals>.*`): the functions whose qualname inside
    /// their module matches one.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(min = 1))]
    pub names: Vec<String>,
    /// Classes by their full dotted name (`pkg.model.Base`): the methods of the project classes
    /// with one of them in their MRO, directly or not, as `issubclass` tells.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(min = 1))]
    pub subclasses_of: Vec<String>,
    /// Decorators by the object they are bound to (`pkg.registry.register`): the functions
    /// carrying one, and the methods of the project classes carrying one.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(min = 1))]
    pub decorated_with: Vec<String>,
    /// A glob of the method names (`run`, `_[!_]*`): the methods so named.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1))]
    pub methods: Option<String>,
    /// Entries of the list (patterns or tables) whose functions the table leaves out. An
    /// `@name` entry stands for the entries of a group.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(min = 1))]
    pub exclude: Vec<FunctionEntry>,
    /// The table [`TESTS`] stands for: the code of the project's test modules, the files pytest
    /// collects tests or fixtures from (`tests/`, `test_*.py`, `*_test.py`, `conftest.py`, the
    /// files its settings name) and `tests.py`.
    #[serde(skip)]
    #[schemars(skip)]
    pub tests: bool,
    #[serde(skip)]
    text: String,
}

impl FunctionTable {
    /// The table [`TESTS`] stands for.
    pub fn tests() -> Self {
        Self {
            tests: true,
            text: TESTS.to_owned(),
            ..Self::default()
        }
    }

    /// [`Self::tests`] leaving out all it selects.
    fn no_tests() -> Self {
        Self {
            exclude: vec![TESTS.into()],
            text: format!("{TESTS} without {TESTS}"),
            ..Self::tests()
        }
    }

    /// The table selecting the code of `modules` but what the entries of `exclude` select, as
    /// `heki recommend` writes a scope.
    pub fn of_modules(modules: &[String], exclude: &[String]) -> Self {
        let list = |items: &[String]| {
            toml::Value::Array(items.iter().cloned().map(toml::Value::String).collect())
        };
        let mut table = toml::Table::new();
        table.insert("modules".to_owned(), list(modules));
        if !exclude.is_empty() {
            table.insert(EXCLUDE.to_owned(), list(exclude));
        }
        function_table(&table).expect("a table of modules and exclude entries")
    }
}

/// The function table `table` writes, or why it is none.
fn function_table(table: &toml::Table) -> Result<FunctionTable, String> {
    check_keys(Kind::Function, table)?;
    removed_values(table, &["methods"])?;
    Ok(FunctionTable {
        modules: globs(table, "modules")?,
        names: globs(table, "names")?,
        subclasses_of: globs(table, "subclasses-of")?,
        decorated_with: globs(table, "decorated-with")?,
        methods: member_glob(table, "methods", "method")?,
        exclude: excluded(table, function_entry)?,
        tests: false,
        text: written(table),
    })
}

/// The `classes` of an attribute table: a class pattern or a class table.
fn holding_classes(table: &toml::Table) -> Result<Option<ClassEntry>, String> {
    match table.get("classes") {
        None => Ok(None),
        Some(toml::Value::String(pattern)) => Ok(Some(ClassEntry::Pattern(pattern.clone()))),
        Some(toml::Value::Table(inner)) => Ok(Some(ClassEntry::Table(class_table(inner)?))),
        Some(_) => Err("`classes` takes a class pattern or a table selecting classes".to_owned()),
    }
}

/// The glob of member names at `key` of a member table (`methods`).
fn member_glob(table: &toml::Table, key: &str, word: &str) -> Result<Option<String>, String> {
    match table.get(key) {
        None => Ok(None),
        Some(toml::Value::String(glob)) if !glob.is_empty() => Ok(Some(glob.clone())),
        Some(_) => Err(format!("`{key}` takes a glob of {word} names")),
    }
}

/// An entry of a function table's `exclude`.
fn function_entry(value: &toml::Value) -> Result<FunctionEntry, String> {
    match value {
        toml::Value::String(pattern) => Ok(pattern.as_str().into()),
        toml::Value::Table(table) => {
            function_table(table).map(|table| FunctionEntry::Table(Box::new(table)))
        }
        _ => Err(format!(
            "an `{EXCLUDE}` entry is a function pattern or a table selecting functions"
        )),
    }
}

/// An entry of a list of attributes (the owner `targets`, the read and write lists of an effect
/// boundary): a target pattern, as the list takes it (`Class.attr`, `Class.attr["key"]`), a
/// selector table naming members of classes, or a table of module names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum AttributeEntry {
    Pattern(String),
    Table(Box<AttributeTable>),
    Names(Box<NamesTable>),
}

impl AttributeEntry {
    /// The entry as reports and baselines name it: the pattern, or the table in its inline
    /// form.
    pub fn text(&self) -> &str {
        match self {
            Self::Pattern(text) => text,
            Self::Table(table) => &table.text,
            Self::Names(table) => &table.text,
        }
    }

    /// The pattern, when the entry is one or a table of module names, which reads as the
    /// pattern of its module glob and its name ([`NamesTable::pattern`]).
    pub fn pattern(&self) -> Option<&str> {
        match self {
            Self::Pattern(text) => Some(text),
            Self::Table(_) => None,
            Self::Names(table) => Some(table.pattern()),
        }
    }
}

impl AttributeEntry {
    /// The text naming the member an access on an object of unknown class is matched by: the
    /// pattern, whose last dotted name names it, or the table's `attributes` glob (a class an
    /// unknown receiver may be of is not known, so `classes` and `exclude` cannot apply).
    pub fn member_text(&self) -> &str {
        match self {
            Self::Pattern(text) => text,
            Self::Table(table) => table.attributes_glob().unwrap_or_default(),
            Self::Names(table) => table.pattern(),
        }
    }
}

impl From<&str> for AttributeEntry {
    fn from(pattern: &str) -> Self {
        Self::Pattern(pattern.to_owned())
    }
}

impl From<String> for AttributeEntry {
    fn from(pattern: String) -> Self {
        Self::Pattern(pattern)
    }
}

impl<'de> Deserialize<'de> for AttributeEntry {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Entry;
        impl<'de> serde::de::Visitor<'de> for Entry {
            type Value = AttributeEntry;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an attribute target, or a table selecting attributes")
            }

            fn visit_str<E: serde::de::Error>(self, pattern: &str) -> Result<Self::Value, E> {
                Ok(AttributeEntry::Pattern(pattern.to_owned()))
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<Self::Value, A::Error> {
                let table = toml::Table::deserialize(MapAccessDeserializer::new(map))?;
                match is_names_table(&table) {
                    true => names_table(&table).map(|t| AttributeEntry::Names(Box::new(t))),
                    false => attribute_table(&table).map(|t| AttributeEntry::Table(Box::new(t))),
                }
                .map_err(A::Error::custom)
            }
        }
        deserializer.deserialize_any(Entry)
    }
}

/// A selector table of a list of attributes: the members named by `attributes` of the classes
/// `classes` selects (their subclasses included, as a `Class.attr` target takes them), apart
/// from those its `exclude` entries select.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(default, rename_all = "kebab-case")]
#[schemars(deny_unknown_fields, extend("required" = ["classes", "attributes"]))]
pub struct AttributeTable {
    /// The classes holding the attributes: a class pattern (its subclasses included) or a
    /// table selecting classes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub classes: Option<ClassEntry>,
    /// A glob of the attribute names (`_cache`, `_[!_]*`): the members so named. Or a list of
    /// globs: each names members as the same table naming it alone would, and is judged by
    /// itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<AttributeNames>")]
    attributes: Option<String>,
    /// The key of the entry the attribute holds, as `Class.attr["key"]` names it: the table
    /// names that entry only.
    #[serde(skip_serializing_if = "Option::is_none")]
    key: Option<String>,
    /// Entries of the list (targets or tables) whose attributes the table leaves out. An
    /// `@name` entry stands for the entries of a group.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(min = 1), with = "Vec<ExcludedAttributes>")]
    pub exclude: Vec<AttributeEntry>,
    #[serde(skip)]
    text: String,
}

impl AttributeTable {
    /// The table's `attributes` glob, when it gives one.
    pub fn attributes_glob(&self) -> Option<&str> {
        self.attributes.as_deref()
    }

    /// The key the table's `key` gives.
    pub fn key_text(&self) -> Option<&str> {
        self.key.as_deref()
    }
}

/// The keys of a selector table that read the rows of a table of the code, and what to write
/// instead.
pub(crate) const REMOVED_KEYS: [&str; 2] = ["source", "where"];

/// Why `key` of a selector table is not taken when [`REMOVED_KEYS`] holds it.
fn removed_key(key: &str) -> String {
    format!(
        "`{key}` is removed with `[sources]`: list the entries the rows named, or check the rows of the code's table in a project test over `heki inspect --project`"
    )
}

/// Why the values at `keys` of `table` are not taken when one is a removed table form:
/// `{ field = "NAME" }` (a field of a row of a source) or `{ attr = "MODULE.NAME" }` (the text
/// of a string constant of the code).
fn removed_values(table: &toml::Table, keys: &[&str]) -> Result<(), String> {
    for key in keys {
        let Some(toml::Value::Table(inner)) = table.get(*key) else {
            continue;
        };
        if inner.contains_key("field") {
            return Err(format!(
                "`{key} = {{ field = ... }}` is removed with `[sources]`: write the names in the table, or check the rows of the code's table in a project test over `heki inspect --project`"
            ));
        }
        if inner.contains_key("attr") {
            return Err(format!(
                "`{key} = {{ attr = ... }}` is removed: write the text of the constant, `{key} = \"...\"`, and `unmatched-contract-entries` names an entry that matches nothing"
            ));
        }
    }
    Ok(())
}

// The schema of an entry of an attribute table's `exclude`: a target or a table selecting
// attributes, as a table of module names names no attribute ([`attribute_entry`]).
#[derive(schemars::JsonSchema)]
#[serde(untagged)]
#[allow(dead_code)]
enum ExcludedAttributes {
    Pattern(String),
    Table(Box<AttributeTable>),
}

// The schema of `attributes`: a glob, or a list of globs (the fold writes the table out once
// for each, [`one_per_attribute`]). A plain comment, so the schema describes the key by its
// field's own words.
#[derive(schemars::JsonSchema)]
#[serde(untagged)]
#[allow(dead_code)]
enum AttributeNames {
    One(#[schemars(length(min = 1))] String),
    Listed(#[schemars(length(min = 1), inner(length(min = 1)))] Vec<String>),
}

/// The key of an attribute table naming its members.
const ATTRIBUTES: &str = "attributes";

/// Whether `table`, or a table of its `exclude`, names its members by a list of `attributes`.
pub(crate) fn lists_attributes(table: &toml::Table) -> bool {
    table.get(ATTRIBUTES).is_some_and(toml::Value::is_array)
        || (table
            .get(EXCLUDE)
            .and_then(toml::Value::as_array)
            .into_iter()
            .flatten())
        .filter_map(toml::Value::as_table)
        .any(lists_attributes)
}

/// How many tables [`one_per_attribute`] writes `table` out as.
pub(crate) fn attribute_tables(table: &toml::Table) -> u64 {
    match table.get(ATTRIBUTES) {
        Some(toml::Value::Array(listed)) if !listed.is_empty() => listed.len() as u64,
        _ => 1,
    }
}

/// `table` written out as one table for each entry of its list of `attributes`, each naming
/// that entry alone. A table without a list, or with an empty one (which reading the table
/// refuses), is itself.
pub(crate) fn one_per_attribute(mut table: toml::Table) -> Vec<toml::Table> {
    // Take the list out first, so each table written out copies the other keys only.
    let listed = match table.remove(ATTRIBUTES) {
        Some(toml::Value::Array(listed)) if !listed.is_empty() => listed,
        other => {
            if let Some(value) = other {
                table.insert(ATTRIBUTES.to_owned(), value);
            }
            return vec![table];
        }
    };
    (listed.into_iter())
        .map(|name| {
            let mut one = table.clone();
            one.insert(ATTRIBUTES.to_owned(), name);
            one
        })
        .collect()
}

/// The attribute table `table`, whose `attributes` is the list `listed`, with each entry checked
/// as the table naming it alone. The fold writes those tables out before the contracts are read
/// ([`one_per_attribute`]), so the first stands for the list here.
fn listed_attributes(
    table: &toml::Table,
    listed: &[toml::Value],
) -> Result<AttributeTable, String> {
    // A table among the entries is read as the table naming it alone, which names a removed
    // form it holds.
    let single =
        |name: &toml::Value| matches!(name, toml::Value::String(_) | toml::Value::Table(_));
    if listed.is_empty() || !listed.iter().all(single) {
        return Err(format!(
            "a list of `{ATTRIBUTES}` holds at least one glob, and globs only"
        ));
    }
    let mut tables = (one_per_attribute(table.clone()).into_iter()).map(|t| attribute_table(&t));
    let first = tables.next().expect("a list of at least one entry")?;
    tables.try_for_each(|t| t.map(drop))?;
    Ok(first)
}

/// The attribute table `table` writes, or why it is none.
fn attribute_table(table: &toml::Table) -> Result<AttributeTable, String> {
    check_keys(Kind::Attribute, table)?;
    if let Some(toml::Value::Array(listed)) = table.get(ATTRIBUTES) {
        return listed_attributes(table, listed);
    }
    removed_values(table, &[CLASSES, "attributes", "key"])?;
    let classes = holding_classes(table)?;
    let attributes = member_glob(table, "attributes", "attribute")?;
    if classes.is_none() || attributes.is_none() {
        return Err(
            "an attribute table names the classes with `classes` and their members with `attributes`; give it both"
                .to_owned(),
        );
    }
    let key = match table.get("key") {
        None => None,
        Some(toml::Value::String(key)) => Some(key.clone()),
        Some(_) => return Err("`key` takes the key of an entry, a string".to_owned()),
    };
    Ok(AttributeTable {
        classes,
        attributes,
        key,
        exclude: excluded(table, attribute_entry)?,
        text: written(table),
    })
}

/// A table naming one name in the namespace of each module a glob names, an entry of the lists
/// of attributes: `{ modules = ["pkg.*"], names = ["REGISTRY"] }`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case")]
#[schemars(deny_unknown_fields)]
pub struct NamesTable {
    /// One module glob, read as the `modules` of a function table (`*` spans dots, and `pkg.*`
    /// names `pkg` too): the modules whose namespace holds the name.
    #[schemars(length(min = 1, max = 1))]
    pub modules: Vec<String>,
    /// One glob of a name in the namespace of the modules (`REGISTRY`, `_*`), without a dot.
    #[schemars(length(min = 1, max = 1))]
    pub names: Vec<String>,
    #[serde(skip)]
    text: String,
    #[serde(skip)]
    pattern: String,
}

impl NamesTable {
    /// The module glob and the name as one pattern, `pkg.*:REGISTRY`, which the rules read with
    /// the module part apart.
    pub fn pattern(&self) -> &str {
        &self.pattern
    }

    /// The table in its inline form.
    pub fn text(&self) -> &str {
        &self.text
    }
}

/// How a table of module names is written, for the errors of one written another way.
const NAMES_TABLE_FORM: &str = "`{ modules = [\"pkg.*\"], names = [\"REGISTRY\"] }`";

/// Whether the table `table` of a list of attributes is a table of module names: it has
/// `modules` or `names` and no key of an attribute table that selects.
fn is_names_table(table: &toml::Table) -> bool {
    !table.contains_key(CLASSES)
        && !table.contains_key(ATTRIBUTES)
        && (table.contains_key("modules") || table.contains_key("names"))
}

/// The table of module names `table` writes, or why it is none.
fn names_table(table: &toml::Table) -> Result<NamesTable, String> {
    if let Some(key) = table
        .keys()
        .find(|k| !matches!(k.as_str(), "modules" | "names"))
    {
        return Err(format!(
            "a table of module names takes `modules` and `names`, not `{key}`: {NAMES_TABLE_FORM}"
        ));
    }
    let one = |key: &str| match table.get(key) {
        Some(toml::Value::Array(items)) => match items.as_slice() {
            [toml::Value::String(glob)] if !glob.is_empty() && !glob.contains(':') => {
                Ok(glob.clone())
            }
            _ => Err(format!(
                "`{key}` of a table of module names holds one glob without a colon, so a table names one name in the modules of one glob: {NAMES_TABLE_FORM}"
            )),
        },
        _ => Err(format!(
            "a table of module names takes the modules in `modules` and the name in `names`: {NAMES_TABLE_FORM}"
        )),
    };
    let (module, name) = (one("modules")?, one("names")?);
    if name.contains('.') {
        return Err(format!(
            "`names` of a table of module names holds a name in the namespace of the modules, without a dot, as `{name}` is no such name"
        ));
    }
    Ok(NamesTable {
        pattern: format!("{module}:{name}"),
        text: names_table_text(&module, &name),
        modules: vec![module],
        names: vec![name],
    })
}

/// The inline form of the table of module names of `name` in the modules the glob `module`
/// names, as reports and baselines write it: `{ modules = ["pkg.*"], names = ["REGISTRY"] }`.
pub fn names_table_text(module: &str, name: &str) -> String {
    let one = |text: &str| toml::Value::Array(vec![toml::Value::String(text.to_owned())]);
    let table = [("modules", one(module)), ("names", one(name))];
    written(&table.into_iter().map(|(k, v)| (k.to_owned(), v)).collect())
}

/// An entry of an attribute table's `exclude`.
fn attribute_entry(value: &toml::Value) -> Result<AttributeEntry, String> {
    match value {
        toml::Value::String(pattern) => Ok(AttributeEntry::Pattern(pattern.clone())),
        toml::Value::Table(table) => {
            attribute_table(table).map(|t| AttributeEntry::Table(Box::new(t)))
        }
        _ => Err(format!(
            "an `{EXCLUDE}` entry is an attribute target or a table selecting attributes"
        )),
    }
}

/// An entry of a group: a pattern, or a selector table of the kind of list the group's
/// `@name` lands in, checked there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum GroupEntry {
    Pattern(String),
    Class(ClassTable),
    Function(FunctionTable),
    Attribute(AttributeTable),
    Pair(PairTable),
}

impl<'de> Deserialize<'de> for GroupEntry {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Entry;
        impl<'de> serde::de::Visitor<'de> for Entry {
            type Value = GroupEntry;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a pattern, or a selector table")
            }

            fn visit_str<E: serde::de::Error>(self, pattern: &str) -> Result<Self::Value, E> {
                Ok(GroupEntry::Pattern(pattern.to_owned()))
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<Self::Value, A::Error> {
                let table = toml::Table::deserialize(MapAccessDeserializer::new(map))?;
                match table_kind(&table) {
                    Some(PAIR) => pair_table(&table).map(GroupEntry::Pair),
                    Some(ATTRIBUTE) => attribute_table(&table).map(GroupEntry::Attribute),
                    Some(_) => function_table(&table).map(GroupEntry::Function),
                    None => class_table(&table).map(GroupEntry::Class),
                }
                .map_err(A::Error::custom)
            }
        }
        deserializer.deserialize_any(Entry)
    }
}

/// The kind of list that alone takes the selector table `table` of a group: the kind of a key
/// only that kind's tables take, a function key first (`methods` beside `classes` is a function
/// table, whose error names the removed key), else the kind a table of its `exclude` says, as
/// those are entries of the same list. `None` for any other table, which is read as a class
/// table: a key no table takes is reported in a class table's words.
fn table_kind(table: &toml::Table) -> Option<&'static str> {
    let only = |kind: &str, key: &str| {
        let kinds = KEYS.iter().find(|(known, _)| *known == key);
        kinds
            .is_some_and(|(_, kinds)| !kinds.contains(&"class") && kinds.iter().all(|k| *k == kind))
    };
    let own = [PAIR, FUNCTION, ATTRIBUTE]
        .into_iter()
        .find(|kind| table.keys().any(|key| only(kind, key)));
    let mut excluded = (table.get(EXCLUDE).and_then(toml::Value::as_array))
        .into_iter()
        .flatten()
        .filter_map(toml::Value::as_table);
    own.or_else(|| excluded.find_map(table_kind))
}

/// Whether `table` is a selector table of a list of `kind`: each of its keys is one such a
/// table takes, and one besides `exclude` selects.
fn check_keys(kind: Kind, table: &toml::Table) -> Result<(), String> {
    let word = kind.word();
    let a = if kind == Kind::Attribute { "an" } else { "a" };
    let listed = |keep: &dyn Fn(&str) -> bool| -> String {
        let keys = (KEYS.iter()).filter(|(key, kinds)| kinds.contains(&word) && keep(key));
        keys.map(|(key, _)| format!("`{key}`"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let taken = listed(&|_| true);
    let selecting = listed(&|key| key != EXCLUDE);
    for key in table.keys() {
        match KEYS.iter().find(|(known, _)| known == key) {
            None if REMOVED_KEYS.contains(&key.as_str()) => return Err(removed_key(key)),
            None => {
                let near = crate::problem::nearest(
                    key,
                    (KEYS.iter())
                        .filter(|(_, kinds)| kinds.contains(&word))
                        .map(|(k, _)| *k),
                );
                let near =
                    (near.first()).map_or_else(String::new, |n| format!(" (did you mean `{n}`?)"));
                return Err(format!(
                    "unknown key `{key}` in {a} {word} table{near}, which takes {taken}"
                ));
            }
            Some(_) if kind == Kind::Function && key == CLASSES => {
                return Err(REMOVED_FUNCTION_CLASSES.to_owned());
            }
            Some((_, kinds)) if !kinds.contains(&word) => {
                return Err(format!(
                    "{a} {word} table does not take `{key}`, a key of {} tables; it takes {taken}",
                    kinds.join(" and ")
                ));
            }
            Some(_) => {}
        }
    }
    if table.is_empty() {
        return Err(format!(
            "an empty {word} table selects nothing; give it one of {selecting}"
        ));
    }
    if table.keys().all(|key| key == EXCLUDE) {
        return Err(format!(
            "`{EXCLUDE}` alone selects nothing, as it removes from what the other keys of its table select; give the table one of {selecting}"
        ));
    }
    Ok(())
}

/// Why a function table takes no `classes`: the keys that name the methods of classes.
const REMOVED_FUNCTION_CLASSES: &str = "`classes` is removed from function tables: name the classes by their full dotted name in `subclasses-of`, `{ subclasses-of = [\"pkg.Base\"], methods = \"run\" }`, which takes in their subclasses, by their decorators in `decorated-with`, `{ decorated-with = [\"pkg.registry.register\"], methods = \"run\" }`, or name the methods by their qualname in `names`, `{ names = [\"*Host.run\"] }`";

/// The groups the `@name` entries of `table` name: in its [`GROUP_KEYS`] lists, in the tables
/// of its `exclude`, and in the class table of its `classes`.
pub(crate) fn group_references(table: &toml::Table) -> Vec<&str> {
    let mut out = Vec::new();
    if let Some(toml::Value::Table(inner)) = table.get(CLASSES) {
        out.extend(group_references(inner));
    }
    for key in GROUP_KEYS {
        for item in table
            .get(key)
            .and_then(toml::Value::as_array)
            .into_iter()
            .flatten()
        {
            match item {
                toml::Value::Table(inner) => out.extend(group_references(inner)),
                item => out.extend(item.as_str().and_then(|text| text.strip_prefix('@'))),
            }
        }
    }
    out
}

/// `table` in its inline form, its keys in [`KEYS`] order: the text reports name it by.
pub(crate) fn written(table: &toml::Table) -> String {
    let mut keys: Vec<&String> = table.keys().collect();
    keys.sort_by_key(|key| KEYS.iter().position(|(known, _)| known == key));
    let fields: Vec<String> = (keys.into_iter())
        .map(|key| format!("{key} = {}", value_form(&table[key])))
        .collect();
    format!("{{ {} }}", fields.join(", "))
}

fn value_form(value: &toml::Value) -> String {
    match value {
        toml::Value::Table(table) => written(table),
        toml::Value::Array(items) => {
            let items: Vec<String> = items.iter().map(value_form).collect();
            format!("[{}]", items.join(", "))
        }
        scalar => scalar.as_str().map_or_else(|| scalar.to_string(), quoted),
    }
}

/// `text` as a TOML basic string.
fn quoted(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(text: &str) -> toml::Table {
        toml::from_str(text).expect("a TOML table")
    }

    #[test]
    fn a_table_is_written_in_key_order() {
        let written = written(&table(
            r#"exclude = [{ names = ["*Host"] }, "pkg.a\"b"]
modules = ["pkg.*"]"#,
        ));
        assert_eq!(
            written,
            r#"{ modules = ["pkg.*"], exclude = [{ names = ["*Host"] }, "pkg.a\"b"] }"#
        );
    }

    #[test]
    fn group_references_reach_the_tables_of_exclude() {
        let t = table(
            r#"modules = ["@a", "pkg"]
exclude = ["@b", { modules = ["@c"] }]
classes = { modules = ["@d"] }"#,
        );
        assert_eq!(group_references(&t), ["d", "a", "b", "c"]);
    }
}
