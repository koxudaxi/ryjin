//! The words the contract keys that take one of a few take. The first word of each table is the
//! default: a contract that leaves the key out gets it. The reader checks the key in every
//! contract and every defaults table against its table ([`check`]), so a rule reads only these
//! words ([`value`]), and the configuration's JSON Schema lists the same words as `enum` with
//! that default. The other keys with a fixed set of words or a fixed default state them here
//! too.

use crate::defaults::SUFFIX;
use crate::{ConfigError, HekiConfig, Setting};
use std::fmt;

/// `unresolved` of a boundary (`effect-boundaries`, `import-boundaries`):
/// whether what heki cannot judge is reported.
pub const UNRESOLVED: &[&str] = &["ignore", "report"];

/// `unresolved` of an ownership contract (`write-owners`, `read-owners`, `call-owners`): whether
/// writes, reads, or calls heki cannot tie to a class are reported, with `unique` an access on
/// an object of unknown class only under a name no project class outside the targets has.
pub const UNRESOLVED_OWNERS: &[&str] = &["unique", "ignore", "report"];

/// `fresh-objects`: whether writes that construct the object they write are a violation.
pub const FRESH_OBJECTS: &[&str] = &["allow", "report"];

/// `references`: what a call contract counts as a call of a target besides calling it.
pub const REFERENCES: &[&str] = &["ignore", "calls", "calls-and-bases", "all"];

/// The mode values renamed, by key: each old value with the one that means the same now.
pub const RENAMED_MODES: &[(&str, &str, &str)] = &[("references", "reads", "all")];

/// `attribution`: which function an access is judged in.
pub const ATTRIBUTION: &[&str] = &["call-graph", "lexical"];

/// `targets-call-each-other`: whether the targets of a call contract may call each other.
pub const TARGETS_CALL_EACH_OTHER: &[&str] = &["allow", "report"];

/// `own-receiver`: whether a call or write through the receiver of the method itself is judged.
pub const OWN_RECEIVER: &[&str] = &["report", "allow"];

/// `reach`: what an import boundary judges, each statement or what a module loads.
pub const REACH: &[&str] = &["statement", "import-time", "all"];

/// `type-checking`: whether imports under `TYPE_CHECKING` count.
pub const TYPE_CHECKING: &[&str] = &["ignore", "report"];

/// `module-reads`: whether a read of a loaded module counts as an import.
pub const MODULE_READS: &[&str] = &["ignore", "report"];

/// `imports.cycle-edges`: when an import runs, the classes `IMP101` follows. The names of
/// `heki_effect::imports::Timing`.
pub const TIMING: [&str; 4] = ["body", "lazy", "function", "type-checking"];

/// `imports.cycle-edges` left out: the imports that run while a module loads. An explicit empty
/// list follows none.
pub const CYCLE_EDGES: [&str; 1] = [TIMING[0]];

/// A key of a contract that takes one of a few words, and the value a contract writes.
pub(crate) struct Mode<'c> {
    pub(crate) key: &'static str,
    pub(crate) words: &'static [&'static str],
    pub(crate) value: Option<&'c str>,
}

impl<'c> Mode<'c> {
    pub(crate) fn new(
        key: &'static str,
        words: &'static [&'static str],
        value: &'c Option<String>,
    ) -> Self {
        Self {
            key,
            words,
            value: value.as_deref(),
        }
    }

    /// Why the value is none of the words: renamed, or unknown.
    fn fault(&self, table: impl FnOnce() -> ModeTable) -> Option<ConfigError> {
        let value = self.value.filter(|v| !self.words.contains(v))?;
        let renamed =
            (RENAMED_MODES.iter()).find(|(key, old, _)| *key == self.key && *old == value);
        Some(match renamed {
            Some(&(key, old, now)) => ConfigError::RenamedMode {
                table: table(),
                key,
                value: old,
                now,
            },
            None => ConfigError::UnknownMode {
                table: table(),
                key: self.key,
                value: value.to_owned(),
                words: self.words,
            },
        })
    }
}

/// The table that writes a value of a key that takes one of a few words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModeTable {
    /// A contract of the kind, by its name: its own value, or the one it takes from a defaults
    /// table.
    Contract { kind: &'static str, name: String },
    /// The defaults table of the kind.
    Defaults { kind: &'static str },
}

impl ModeTable {
    /// The setting that holds `value` of `key` in the table, which an error points at.
    pub(crate) fn setting(&self, key: &str, value: &str) -> Setting {
        let (table, entry) = match self {
            Self::Contract { kind, name } => ((*kind).to_owned(), Some(name.clone())),
            Self::Defaults { kind } => (format!("{kind}{SUFFIX}"), None),
        };
        Setting {
            table,
            entry,
            key: Some(key.to_owned()),
            value: Some(value.to_owned()),
        }
    }
}

impl fmt::Display for ModeTable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Contract { kind, name } => write!(f, "{kind} `{name}`"),
            Self::Defaults { kind } => write!(f, "{kind}{SUFFIX}"),
        }
    }
}

/// `words` as an error lists them: `` `a` or `b` ``, `` `a`, `b`, or `c` ``.
pub(crate) fn listed(words: &[&str]) -> String {
    let quoted: Vec<String> = words.iter().map(|w| format!("`{w}`")).collect();
    let (last, rest) = quoted.split_last().expect("a key takes two words or more");
    if let [first] = rest {
        format!("{first} or {last}")
    } else {
        format!("{}, or {last}", rest.join(", "))
    }
}

/// The word a contract's key that takes one of `words` has: `value`, which the reader checked
/// ([`check`]), else the first, the default.
pub fn value(value: Option<&str>, words: &'static [&'static str]) -> &'static str {
    (value.and_then(|v| words.iter().find(|w| **w == v))).map_or(words[0], |w| w)
}

/// Every key that takes one of a few words, in every contract of `config` and in every
/// defaults table of its files ([`HekiConfig::defaults_tables`]), whatever rules run: a value a
/// contract takes from a defaults table is said in the contract, and a defaults table is
/// checked by itself too, so a value every contract overrides is an error as well.
pub(crate) fn check(config: &HekiConfig) -> Result<(), ConfigError> {
    for (kind, name, modes) in config.contract_modes() {
        let table = || ModeTable::Contract {
            kind,
            name: name.to_owned(),
        };
        if let Some(fault) = modes.iter().find_map(|mode| mode.fault(table)) {
            return Err(fault);
        }
    }
    let defaults = config.defaults_tables();
    for (kind, _, modes) in defaults.contract_modes() {
        let table = || ModeTable::Defaults { kind };
        if let Some(fault) = modes.iter().find_map(|mode| mode.fault(table)) {
            return Err(fault);
        }
    }
    Ok(())
}
