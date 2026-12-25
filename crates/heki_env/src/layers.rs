//! The `layers` and `independent` of an import boundary: the entries of the lists, and what the
//! rest of the contract must leave out.

use crate::problem::{Docs, Problem};
use crate::segments::first_name;
use crate::selector::{globs, written};
use crate::{ConfigError, HekiConfig, ImportBoundaryRule, Setting};
use serde::de::{Error as _, value::MapAccessDeserializer};
use serde::{Deserialize, Serialize};

/// The keys whose entries are [`Layer`]s.
pub(crate) const LAYERS: &str = "layers";
pub(crate) const INDEPENDENT: &str = "independent";

/// Whether the entries of `key` are [`Layer`]s.
pub(crate) fn holds_layers(key: &str) -> bool {
    [LAYERS, INDEPENDENT].contains(&key)
}

/// The key of the module patterns of a table that writes one layer.
const MODULES: &str = "modules";

/// A layer, or one entry of `independent`: a module pattern, or a table of the module patterns
/// whose modules are one layer. An `@name` entry is one layer too, the entries of the group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum Layer {
    Module(String),
    Modules(LayerTable),
}

/// The module patterns of one layer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct LayerTable {
    /// Module names and globs. An `@name` entry stands for the entries of a group.
    #[schemars(length(min = 1))]
    pub modules: Vec<String>,
    /// The table in its inline form ([`written`]).
    #[serde(skip)]
    text: String,
}

impl Layer {
    /// The entry as reports name it: the pattern, or the table in its inline form.
    pub fn text(&self) -> &str {
        match self {
            Self::Module(pattern) => pattern,
            Self::Modules(table) => &table.text,
        }
    }

    /// The module patterns of the layer.
    pub fn patterns(&self) -> &[String] {
        match self {
            Self::Module(pattern) => std::slice::from_ref(pattern),
            Self::Modules(table) => &table.modules,
        }
    }
}

impl<'de> Deserialize<'de> for Layer {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Entry;
        impl<'de> serde::de::Visitor<'de> for Entry {
            type Value = Layer;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a module pattern, or a table with `modules`")
            }

            fn visit_str<E: serde::de::Error>(self, pattern: &str) -> Result<Self::Value, E> {
                Ok(Layer::Module(pattern.to_owned()))
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<Self::Value, A::Error> {
                let table = toml::Table::deserialize(MapAccessDeserializer::new(map))?;
                (layer_table(&table).map(Layer::Modules)).map_err(A::Error::custom)
            }
        }
        deserializer.deserialize_any(Entry)
    }
}

/// `table` read as the table of one layer, or why it is none.
pub(crate) fn layer_table(table: &toml::Table) -> Result<LayerTable, String> {
    if let Some(key) = table.keys().find(|key| *key != MODULES) {
        return Err(format!(
            "unknown key `{key}` in a table of modules, which takes `{MODULES}`"
        ));
    }
    let modules = globs(table, MODULES)?;
    if modules.is_empty() {
        return Err(format!("a table of modules takes `{MODULES}`"));
    }
    Ok(LayerTable {
        modules,
        text: written(table),
    })
}

/// The table that writes the `@name` entry `text` of a list of layers: the group is one layer,
/// and not a layer for each of its entries.
pub(crate) fn of_group(text: &str) -> toml::Table {
    let modules = toml::Value::Array(vec![text.into()]);
    toml::Table::from_iter([(MODULES.to_owned(), modules)])
}

/// Why the `layers` or `independent` of a contract say nothing heki can judge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayersFault {
    /// The key of the list.
    list: &'static str,
    fault: Fault,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fault {
    /// The contract sets this key too, which says itself what the list says.
    Beside(&'static str),
    /// Fewer entries than two, and none that a name makes one for each value.
    Few(usize),
}

impl LayersFault {
    fn of(rule: &ImportBoundaryRule) -> Option<Self> {
        let (list, entries) = rule.apart()?;
        let beside = [
            (INDEPENDENT, list == LAYERS && rule.independent.is_some()),
            ("importers", rule.importers.is_some()),
            ("forbid-imports", !rule.forbid_imports.is_empty()),
            ("entry-packages", !rule.entry_packages.is_empty()),
            ("relative-imports", !rule.relative_imports.is_empty()),
        ];
        let patterns = || entries.iter().flat_map(Layer::patterns);
        let named = list == INDEPENDENT && patterns().any(|p| first_name(p).is_some());
        let fault = (beside.into_iter().find(|(_, set)| *set))
            .map(|(key, _)| Fault::Beside(key))
            .or_else(|| (entries.len() < 2 && !named).then_some(Fault::Few(entries.len())))?;
        Some(Self { list, fault })
    }

    /// The error of the contract `name`, `problem` holding its first line.
    pub(crate) fn explain(self, name: &str, problem: Problem) -> Problem {
        let list = self.list;
        let (help, key) = match self.fault {
            Fault::Beside(key) => (
                format!(
                    "`{list}` says which modules the contract judges and what they may not \
                     import: remove `{key}`, or write it in a table of its own"
                ),
                key,
            ),
            Fault::Few(_) if list == LAYERS => (
                "list two layers or more, the top one first: `layers = [\"pkg.api.*\", \
                 \"pkg.store.*\"]`"
                    .to_owned(),
                list,
            ),
            Fault::Few(_) => (
                "list two entries or more, whose modules do not import each other: \
                 `independent = [\"pkg.billing.*\", \"pkg.sales.*\"]`"
                    .to_owned(),
                list,
            ),
        };
        problem
            .help(help)
            .docs(Docs::ImportBoundaries)
            .setting(Setting {
                table: "import-boundaries".to_owned(),
                entry: Some(name.to_owned()),
                key: Some(key.to_owned()),
                value: None,
            })
    }
}

impl std::fmt::Display for LayersFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let list = self.list;
        let one = if list == LAYERS { "layer" } else { "entry" };
        match self.fault {
            Fault::Beside(key) => write!(f, "`{key}` beside `{list}`"),
            Fault::Few(0) => write!(f, "no {one} in `{list}`"),
            Fault::Few(_) => write!(f, "only one {one} in `{list}`"),
        }
    }
}

/// The contracts of `config` whose `layers` or `independent` heki cannot judge.
pub(crate) fn check(config: &HekiConfig) -> Result<(), ConfigError> {
    let fault = (config.import_boundaries.iter())
        .find_map(|rule| Some((LayersFault::of(rule)?, rule.name.clone())));
    fault.map_or(Ok(()), |(fault, name)| {
        Err(ConfigError::Layers { name, fault })
    })
}
