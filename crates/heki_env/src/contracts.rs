//! The contract tables but `[[import-boundaries]]` ([`crate::ImportBoundaryRule`]), as the
//! configuration writes them.

use crate::{
    AttributeEntry, BaselineMode, CallOwnerTarget, ClassEntry, FunctionEntry, HekiConfig,
    ImportBoundaryRule, ScopeEntry, UnusedAllowances, flags, modes,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// `[[tool.heki.write-owners]]` contract for `MUT201`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct WriteOwnerRule {
    pub name: String,
    /// `Class.attr` targets (subclasses included), or selector tables naming members of classes
    /// (`{ classes = { modules = ["pkg.*"] }, attributes = "_[!_]*" }`).
    pub targets: Vec<AttributeEntry>,
    pub allowed_writers: Vec<FunctionEntry>,
    /// The thread lock the writes of the targets hold: `Class.attr`, the lock held in that
    /// attribute of the object a write goes through (`self._lock` for `self._entries`), or the
    /// lock a module global or a class attribute holds (`pkg.state._LOCK`). A write holding it is
    /// allowed, and `allowed-writers` then names the functions that may write without it.
    pub guarded_by: Option<String>,
    /// When set, only writes by these functions (dotted patterns) are reported; `allowed-writers`
    /// stays an exception inside them.
    pub forbidden_writers: Vec<FunctionEntry>,
    /// The help of every `MUT201` report of this contract (`use Store.set_fields() instead`).
    pub message: Option<String>,
    /// Why the contract exists and what may change it: shown with its reports, never judged.
    pub rationale: Option<String>,
    /// Whom to ask about the contract, a team or a channel: shown with its reports, never judged.
    pub owner: Option<String>,
    /// The help of its reports in test code, in place of the whole help: the fixture or factory to
    /// use there.
    pub test_message: Option<String>,
    /// `"allow"` (default) or `"report"`: whether writes that construct the object they write
    /// (allocated in the same call chain, held by nobody else yet) are reported.
    #[schemars(extend("enum" = modes::FRESH_OBJECTS))]
    pub fresh_objects: Option<String>,
    /// `"report"`: also report (`MUT205`) writes of an attribute named like a target on an
    /// object of unknown class, and computed attribute names written on a target class;
    /// `"unique"` (default): as `"report"`, but a write on an object of unknown class only of a
    /// name of the targets' project classes that no project class outside them has, and of a
    /// name no target names, only when a class it would be new to has it; `"ignore"` reports
    /// neither.
    #[schemars(extend("enum" = modes::UNRESOLVED_OWNERS))]
    pub unresolved: Option<String>,
    /// `"lexical"`: a write is judged in the function that holds it; `"call-graph"` (default):
    /// a private helper hands its writes to its callers, and a function that only runs inside
    /// allowed writers is allowed.
    #[schemars(extend("enum" = modes::ATTRIBUTION))]
    pub attribution: Option<String>,
    /// `"allow"`: a write through the receiver of the method it is judged in (`self`, `cls`,
    /// `super()`) is allowed; `"report"` (default) judges it like any other.
    #[schemars(extend("enum" = modes::OWN_RECEIVER))]
    pub own_receiver: Option<String>,
    /// Project protocols, as selector tables (`{ subclasses-of = ["typing.Protocol"] }`) or
    /// class patterns (their subclasses included): a write through a value typed with one that
    /// declares the attribute is allowed.
    pub allowed_protocols: Vec<ClassEntry>,
    /// `true` (default): the reports of this contract make `heki check` fail (exit code 1)
    /// whatever their tier and severity, apart from the ones a baseline or a suppression hides;
    /// `false`: they fail the run only as `lint.fail-on` says.
    #[schemars(extend("default" = true))]
    pub fail: Option<bool>,
    /// `"never"`: the findings of this contract stay out of a Ratchet baseline, as `--update-baseline`
    /// writes it and as a check reads it, and a baseline entry that holds only them is an error;
    /// `"allow"` (default): a baseline records them like any other report.
    #[schemars(extend("default" = BaselineMode::default()))]
    pub baseline: Option<BaselineMode>,
    /// `"warning"` or `"error"`: `heki check` over the whole project reports each entry of the
    /// allowing keys that allowed no access of the targets; `"ignore"` (default) does not.
    #[schemars(extend("default" = UnusedAllowances::default()))]
    pub unused_allowances: Option<UnusedAllowances>,
}

/// `[[tool.heki.read-owners]]` contract for `MUT203` (the read side of `write-owners`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct ReadOwnerRule {
    pub name: String,
    /// `Class.attr` targets (subclasses included), or selector tables naming members of
    /// classes, as for `WriteOwnerRule`.
    pub targets: Vec<AttributeEntry>,
    pub allowed_readers: Vec<FunctionEntry>,
    /// The thread lock the reads of the targets hold, as `WriteOwnerRule::guarded_by` names
    /// it. A read holding it is allowed, and `allowed-readers` then names the functions that
    /// may read without it.
    pub guarded_by: Option<String>,
    /// When set, only reads by these functions are reported (see `WriteOwnerRule`).
    pub forbidden_readers: Vec<FunctionEntry>,
    /// The help of every `MUT203` report of this contract.
    pub message: Option<String>,
    /// Why the contract exists and what may change it: shown with its reports, never judged.
    pub rationale: Option<String>,
    /// Whom to ask about the contract, a team or a channel: shown with its reports, never judged.
    pub owner: Option<String>,
    /// The help of its reports in test code, in place of the whole help: the fixture or factory to
    /// use there.
    pub test_message: Option<String>,
    /// `"report"`: also report (`MUT206`) reads of an attribute named like a target on an
    /// object of unknown class; `"unique"` (default): only of a name of the targets' project
    /// classes that no project class outside them has, or of an object a caller passes an
    /// instance of a target's class; `"ignore"` does not.
    #[schemars(extend("enum" = modes::UNRESOLVED_OWNERS))]
    pub unresolved: Option<String>,
    /// `"lexical"` or `"call-graph"` (default), as for `WriteOwnerRule`.
    #[schemars(extend("enum" = modes::ATTRIBUTION))]
    pub attribution: Option<String>,
    /// `"allow"` or `"report"` (default), as for `WriteOwnerRule`.
    #[schemars(extend("enum" = modes::OWN_RECEIVER))]
    pub own_receiver: Option<String>,
    /// Project protocols, as for `WriteOwnerRule`: a read through a value typed with one that
    /// declares the attribute is allowed.
    pub allowed_protocols: Vec<ClassEntry>,
    /// `true` (default): the reports of this contract make `heki check` fail (exit code 1)
    /// whatever their tier and severity, apart from the ones a baseline or a suppression hides;
    /// `false`: they fail the run only as `lint.fail-on` says.
    #[schemars(extend("default" = true))]
    pub fail: Option<bool>,
    /// `"never"`: the findings of this contract stay out of a Ratchet baseline, as `--update-baseline`
    /// writes it and as a check reads it, and a baseline entry that holds only them is an error;
    /// `"allow"` (default): a baseline records them like any other report.
    #[schemars(extend("default" = BaselineMode::default()))]
    pub baseline: Option<BaselineMode>,
    /// `"warning"` or `"error"`: `heki check` over the whole project reports each entry of the
    /// allowing keys that allowed no access of the targets; `"ignore"` (default) does not.
    #[schemars(extend("default" = UnusedAllowances::default()))]
    pub unused_allowances: Option<UnusedAllowances>,
}

/// `[[tool.heki.call-owners]]` contract for `MUT204`: who may call a function or method, or
/// construct a class (the call side of `write-owners` / `read-owners`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct CallOwnerRule {
    pub name: String,
    /// Project functions, methods (`Class.method`, overrides in subclasses included), or classes
    /// (constructing them), as dotted names or globs. A selector table, as `allowed-callers`
    /// takes it, makes each function it selects a target (a table reading a `source`: the methods its rows name).
    pub targets: Vec<CallOwnerTarget>,
    pub allowed_callers: Vec<FunctionEntry>,
    /// When set, only calls by these functions are reported (see `WriteOwnerRule`).
    pub forbidden_callers: Vec<FunctionEntry>,
    /// The help of every `MUT204` report of this contract.
    pub message: Option<String>,
    /// Why the contract exists and what may change it: shown with its reports, never judged.
    pub rationale: Option<String>,
    /// Whom to ask about the contract, a team or a channel: shown with its reports, never judged.
    pub owner: Option<String>,
    /// The help of its reports in test code, in place of the whole help: the fixture or factory to
    /// use there.
    pub test_message: Option<String>,
    /// `"report"`: also report (`MUT207`) calls of a method named like a target on an object
    /// of unknown class; `"unique"` (default): only of a name of the targets' project classes
    /// that no project class outside them has, or on an object a caller passes an instance of a
    /// target's class; `"ignore"` does not.
    #[schemars(extend("enum" = modes::UNRESOLVED_OWNERS))]
    pub unresolved: Option<String>,
    /// `false`: a class target names the class itself (constructing a subclass is no call of
    /// it); `true` (default) covers its subclasses. `Class.method` targets cover the method's
    /// overrides either way.
    #[schemars(extend("default" = flags::SUBCLASSES))]
    pub subclasses: Option<bool>,
    /// `"calls"`: a reference to a target that hands it on to be called later (`[decide]`,
    /// `return decide`, `partial(decide)`, `field(default_factory=Rule)`) counts as a call of
    /// it; `"calls-and-bases"` also a class statement naming a class target among its bases;
    /// `"all"` also every other use of a target's value (`Keys.of(...)`, `isinstance(x,
    /// Keys)`); `"ignore"` (default) none of them.
    #[schemars(extend("enum" = modes::REFERENCES))]
    pub references: Option<String>,
    /// `"lexical"` or `"call-graph"` (default), as for `WriteOwnerRule`.
    #[schemars(extend("enum" = modes::ATTRIBUTION))]
    pub attribution: Option<String>,
    /// `"allow"` or `"report"` (default), as for `WriteOwnerRule`: a call of a method bound to
    /// the receiver of the method it is judged in.
    #[schemars(extend("enum" = modes::OWN_RECEIVER))]
    pub own_receiver: Option<String>,
    /// `"allow"` (default): the targets may call each other, as the operation they make up is
    /// checked where it is called; `"report"`: each target is judged like the one target of a
    /// contract with the same keys, so a call of one target by another is reported.
    #[schemars(extend("enum" = modes::TARGETS_CALL_EACH_OTHER))]
    pub targets_call_each_other: Option<String>,
    /// Project protocols, as for `WriteOwnerRule`: a call through a value typed with one that
    /// declares the method is allowed.
    pub allowed_protocols: Vec<ClassEntry>,
    /// `true` (default): the reports of this contract make `heki check` fail (exit code 1)
    /// whatever their tier and severity, apart from the ones a baseline or a suppression hides;
    /// `false`: they fail the run only as `lint.fail-on` says.
    #[schemars(extend("default" = true))]
    pub fail: Option<bool>,
    /// `"never"`: the findings of this contract stay out of a Ratchet baseline, as `--update-baseline`
    /// writes it and as a check reads it, and a baseline entry that holds only them is an error;
    /// `"allow"` (default): a baseline records them like any other report.
    #[schemars(extend("default" = BaselineMode::default()))]
    pub baseline: Option<BaselineMode>,
    /// `"warning"` or `"error"`: `heki check` over the whole project reports each entry of the
    /// allowing keys that allowed no access of the targets; `"ignore"` (default) does not.
    #[schemars(extend("default" = UnusedAllowances::default()))]
    pub unused_allowances: Option<UnusedAllowances>,
}

/// `[[tool.heki.effect-boundaries]]` contract for `EFF201`: effects that must not be reached,
/// directly or through calls, from the functions of `scopes`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct EffectBoundaryRule {
    pub name: String,
    /// Modules, classes, or functions (dotted patterns) whose code is checked, function tables
    /// (`{ modules = ["pkg.*"], exclude = ["pkg.settings"] }`), each selecting the code nested
    /// in what it selects, and passed-to tables naming the functions and lambdas calls pass.
    pub scopes: Vec<ScopeEntry>,
    /// Entries (patterns or function tables) whose code every entry of `scopes` leaves out, with
    /// the code nested in it, as the `exclude` of a table of `scopes` does. An `@name` entry
    /// stands for the entries of a group.
    pub exclude: Vec<FunctionEntry>,
    /// Forbidden effects: `pure` for all but `blocking`, `io` (with `net`, `db`, `fs`, `subprocess`),
    /// `spawns`, `global-state`, `unknown`, `mutates-params`, `reads-environment` (`-variables`),
    /// `writes-environment-variables`, `import-probes`, `nondeterminism`, `blocking` (with `sleep`,
    /// `blocking-net`, `blocking-db`, `blocking-fs`, `blocking-subprocess`, `blocking-sync`).
    pub forbid: Vec<String>,
    /// `Class.attr` entries whose writes the boundary forbids, unless `allow-writes` names them,
    /// attribute tables naming members as a `write-owners` target does, and names of modules,
    /// dotted (`pkg.state.REGISTRY`) or in a table of module names
    /// (`{ modules = ["pkg.*"], names = ["REGISTRY"] }`).
    pub forbid_writes: Vec<AttributeEntry>,
    /// `Class.attr` entries and attribute tables whose reads the boundary forbids, unless
    /// `allow-reads` names them, names of modules as for `forbid-writes`, or attributes of
    /// modules outside the project by their full name (`sys.platform`).
    pub forbid_reads: Vec<AttributeEntry>,
    /// Functions, methods, or classes (construction) the boundary forbids calling, as for
    /// `call-owners` targets without an argument list, or functions and classes outside the
    /// project by their full name (`os.getenv`).
    pub forbid_calls: Vec<String>,
    /// `Class.attr` writes and attribute tables the boundary allows of those `forbid-writes`
    /// names, and names of modules as `forbid-writes` writes them.
    pub allow_writes: Vec<AttributeEntry>,
    /// `Class.attr` reads and attribute tables the boundary allows of those `forbid-reads`
    /// names, and names of modules as `forbid-reads` writes them.
    pub allow_reads: Vec<AttributeEntry>,
    /// Callees (dotted patterns, or function tables) whose effects are allowed: calls of them are
    /// no `forbid-calls` violation, and paths through them are not followed.
    pub allow_calls: Vec<FunctionEntry>,
    /// `"allow"` (default) or `"report"`, as for `write-owners`: whether writes that construct
    /// the object they write count as writes of the boundary.
    #[schemars(extend("enum" = modes::FRESH_OBJECTS))]
    pub fresh_objects: Option<String>,
    /// `"calls"`, `"calls-and-bases"`, `"all"`, or `"ignore"` (default), as for `call-owners`:
    /// whether a reference handing a `forbid-calls` entry on (or using it otherwise) counts as a
    /// call of it.
    #[schemars(extend("enum" = modes::REFERENCES))]
    pub references: Option<String>,
    /// `"report"`: also report what the boundary cannot judge in its scopes' reach: a call heki
    /// cannot resolve, a function it does not model or whose body only a stub declares, a write
    /// of an attribute `forbid-writes` names on an object of unknown class, and a read of one
    /// `forbid-reads` names on such an object or under a name computed at run time. `"ignore"`
    /// (default) does not.
    #[schemars(extend("enum" = modes::UNRESOLVED))]
    pub unresolved: Option<String>,
    /// The help of every `EFF201` report of this contract.
    pub message: Option<String>,
    /// Why the contract exists and what may change it: shown with its reports, never judged.
    pub rationale: Option<String>,
    /// Whom to ask about the contract, a team or a channel: shown with its reports, never judged.
    pub owner: Option<String>,
    /// The help of its reports in test code, in place of the whole help: the fixture or factory to
    /// use there.
    pub test_message: Option<String>,
    /// `true` (default): the reports of this contract make `heki check` fail (exit code 1)
    /// whatever their tier and severity, apart from the ones a baseline or a suppression hides;
    /// `false`: they fail the run only as `lint.fail-on` says.
    #[schemars(extend("default" = true))]
    pub fail: Option<bool>,
    /// `"never"`: the findings of this contract stay out of a Ratchet baseline, as `--update-baseline`
    /// writes it and as a check reads it, and a baseline entry that holds only them is an error;
    /// `"allow"` (default): a baseline records them like any other report.
    #[schemars(extend("default" = BaselineMode::default()))]
    pub baseline: Option<BaselineMode>,
    /// `"warning"` or `"error"`: `heki check` over the whole project reports each entry of the
    /// allowing keys that allowed no effect the boundary forbids; `"ignore"` (default) does not.
    #[schemars(extend("default" = UnusedAllowances::default()))]
    pub unused_allowances: Option<UnusedAllowances>,
}

/// `[[tool.heki.readonly-returns]]` contract for `MUT202`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct ReadOnlyReturnRule {
    pub name: String,
    pub producers: Vec<String>,
    pub deep: bool,
    /// The help of every `MUT202` report of this contract, before heki's own.
    pub message: Option<String>,
    /// Why the contract exists and what may change it: shown with its reports, never judged.
    pub rationale: Option<String>,
    /// Whom to ask about the contract, a team or a channel: shown with its reports, never judged.
    pub owner: Option<String>,
    /// The help of its reports in test code, in place of the whole help: the fixture or factory to
    /// use there.
    pub test_message: Option<String>,
    /// `true` (default): the reports of this contract make `heki check` fail (exit code 1)
    /// whatever their tier and severity, apart from the ones a baseline or a suppression hides;
    /// `false`: they fail the run only as `lint.fail-on` says.
    #[schemars(extend("default" = true))]
    pub fail: Option<bool>,
    /// `"never"`: the findings of this contract stay out of a Ratchet baseline, as `--update-baseline`
    /// writes it and as a check reads it, and a baseline entry that holds only them is an error;
    /// `"allow"` (default): a baseline records them like any other report.
    #[schemars(extend("default" = BaselineMode::default()))]
    pub baseline: Option<BaselineMode>,
}

/// `[[tool.heki.invalidation]]` contract for `MUT208`: a write to one of `targets` must be
/// followed, on every path to a normal return, by a call that reaches one of `invalidators`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct InvalidationRule {
    pub name: String,
    /// `Class.attr` targets whose writes must be announced (subclasses included).
    pub targets: Vec<String>,
    /// Functions or methods (dotted patterns) whose call announces the change.
    pub invalidators: Vec<FunctionEntry>,
    /// Functions (dotted patterns) that may write the targets without the announcement: the
    /// owner's operations, which announce or batch the change themselves.
    pub allowed_writers: Vec<FunctionEntry>,
    /// The help of every `MUT208` report of this contract.
    pub message: Option<String>,
    /// Why the contract exists and what may change it: shown with its reports, never judged.
    pub rationale: Option<String>,
    /// Whom to ask about the contract, a team or a channel: shown with its reports, never judged.
    pub owner: Option<String>,
    /// The help of its reports in test code, in place of the whole help: the fixture or factory to
    /// use there.
    pub test_message: Option<String>,
    /// `true` (default): the reports of this contract make `heki check` fail (exit code 1)
    /// whatever their tier and severity, apart from the ones a baseline or a suppression hides;
    /// `false`: they fail the run only as `lint.fail-on` says.
    #[schemars(extend("default" = true))]
    pub fail: Option<bool>,
    /// `"never"`: the findings of this contract stay out of a Ratchet baseline, as `--update-baseline`
    /// writes it and as a check reads it, and a baseline entry that holds only them is an error;
    /// `"allow"` (default): a baseline records them like any other report.
    #[schemars(extend("default" = BaselineMode::default()))]
    pub baseline: Option<BaselineMode>,
    /// `"warning"` or `"error"`: `heki check` over the whole project reports each entry of
    /// `allowed-writers` that let no write go unannounced; `"ignore"` (default) does not.
    #[schemars(extend("default" = UnusedAllowances::default()))]
    pub unused_allowances: Option<UnusedAllowances>,
}

/// `[[tool.heki.walk-mirrors]]` contract for `MUT209`: each of `mirrors` must reach every place
/// of a document that the walk `home` reaches.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct WalkMirrorRule {
    pub name: String,
    /// The home walk: a function, or a walk table. Required.
    pub home: Option<WalkEntry>,
    /// The functions, or walk tables, that must each reach what the home reaches.
    pub mirrors: Vec<WalkEntry>,
    /// Functions where the home's walk ends (function patterns or function tables): heki does
    /// not follow into them, and only the places the home hands to them are compared. Empty:
    /// every place the home reads is compared.
    pub ends_at: Vec<FunctionEntry>,
    /// Places a mirror leaves out on purpose, each a list of keys from the document's root, `*`
    /// standing for any key or item (`["paths", "*", "*", "servers"]`). A place ignores the
    /// places below it.
    pub ignore: Vec<Vec<String>>,
    /// The help of every `MUT209` report of this contract.
    pub message: Option<String>,
    /// Why the contract exists and what may change it: shown with its reports, never judged.
    pub rationale: Option<String>,
    /// Whom to ask about the contract, a team or a channel: shown with its reports, never judged.
    pub owner: Option<String>,
    /// The help of its reports in test code, in place of the whole help: the fixture or factory to
    /// use there.
    pub test_message: Option<String>,
    /// `true` (default): the reports of this contract make `heki check` fail (exit code 1)
    /// whatever their tier and severity, apart from the ones a baseline or a suppression hides;
    /// `false`: they fail the run only as `lint.fail-on` says.
    #[schemars(extend("default" = true))]
    pub fail: Option<bool>,
    /// `"never"`: the findings of this contract stay out of a Ratchet baseline, as `--update-baseline`
    /// writes it and as a check reads it, and a baseline entry that holds only them is an error;
    /// `"allow"` (default): a baseline records them like any other report.
    #[schemars(extend("default" = BaselineMode::default()))]
    pub baseline: Option<BaselineMode>,
}

impl WalkMirrorRule {
    /// The name of the contract when the configuration gives none: its home's function.
    pub(crate) fn derived_name(&self) -> String {
        (self.home.as_ref()).map_or_else(|| "walk-mirrors".to_owned(), |h| h.function().to_owned())
    }
}

/// A walk of a `walk-mirrors` contract: a function whose first parameter (after `self` or `cls`)
/// holds the root of the document, or a table saying more.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum WalkEntry {
    Function(String),
    Table(WalkTable),
}

impl WalkEntry {
    /// The dotted name of the function.
    pub fn function(&self) -> &str {
        match self {
            Self::Function(name) => name,
            Self::Table(table) => &table.function,
        }
    }

    /// The table of the walk, its defaults filled in for a function written alone.
    pub fn table(&self) -> WalkTable {
        match self {
            Self::Function(name) => WalkTable {
                function: name.clone(),
                ..WalkTable::default()
            },
            Self::Table(table) => table.clone(),
        }
    }
}

impl<'de> Deserialize<'de> for WalkEntry {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::value::MapAccessDeserializer;

        struct Entry;
        impl<'de> serde::de::Visitor<'de> for Entry {
            type Value = WalkEntry;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a function's dotted name, or a walk table")
            }

            fn visit_str<E: serde::de::Error>(self, name: &str) -> Result<Self::Value, E> {
                Ok(WalkEntry::Function(name.to_owned()))
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<Self::Value, A::Error> {
                WalkTable::deserialize(MapAccessDeserializer::new(map)).map(WalkEntry::Table)
            }
        }
        deserializer.deserialize_any(Entry)
    }
}

/// A walk table of a `walk-mirrors` contract.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct WalkTable {
    /// The function's dotted name.
    pub function: String,
    /// The parameter that holds the document; unset: the first one after `self` or `cls`.
    pub document: Option<String>,
    /// The place of the document that parameter holds, as a list of keys; empty: the root.
    pub at: Vec<String>,
    /// Constants the function is called with, by parameter name: a parameter left out has its
    /// default when it has one, and any value otherwise.
    pub arguments: BTreeMap<String, WalkArgument>,
}

/// A constant of the `arguments` of a walk table: a list stands for a set of values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum WalkArgument {
    Bool(bool),
    Int(i64),
    Str(String),
    Set(Vec<WalkArgument>),
}

/// What the tables of every kind say of their contract.
pub trait Contract {
    fn name(&self) -> &str;
    fn message(&self) -> Option<&str>;
    fn rationale(&self) -> Option<&str>;
    fn owner(&self) -> Option<&str>;
    fn test_message(&self) -> Option<&str>;
    /// Whether its reports fail the run whatever their tier and severity.
    fn fails(&self) -> bool;
    fn baseline(&self) -> BaselineMode;
}

macro_rules! contract {
    ($($table:ty),+ $(,)?) => {$(
        impl Contract for $table {
            fn name(&self) -> &str {
                &self.name
            }

            fn message(&self) -> Option<&str> {
                self.message.as_deref()
            }

            fn rationale(&self) -> Option<&str> {
                stated(&self.rationale)
            }

            fn owner(&self) -> Option<&str> {
                stated(&self.owner)
            }

            fn test_message(&self) -> Option<&str> {
                stated(&self.test_message)
            }

            fn fails(&self) -> bool {
                self.fail.unwrap_or(true)
            }

            fn baseline(&self) -> BaselineMode {
                self.baseline.unwrap_or_default()
            }
        }
    )+};
}

contract!(
    WriteOwnerRule,
    ReadOwnerRule,
    CallOwnerRule,
    EffectBoundaryRule,
    ReadOnlyReturnRule,
    InvalidationRule,
    ImportBoundaryRule,
    WalkMirrorRule,
);

/// The text of a key: a table that writes an empty one takes back the text of its defaults table.
fn stated(text: &Option<String>) -> Option<&str> {
    text.as_deref().filter(|text| !text.is_empty())
}

impl HekiConfig {
    /// The contract at `index` among the tables of `kind`, one of [`Self::CONTRACT_KEYS`].
    pub fn contract(&self, kind: &str, index: usize) -> Option<&dyn Contract> {
        fn at<T: Contract>(tables: &[T], index: usize) -> Option<&dyn Contract> {
            tables.get(index).map(|table| table as &dyn Contract)
        }
        match kind {
            "write-owners" => at(&self.write_owners, index),
            "read-owners" => at(&self.read_owners, index),
            "call-owners" => at(&self.call_owners, index),
            "effect-boundaries" => at(&self.effect_boundaries, index),
            "invalidation" => at(&self.invalidation, index),
            "import-boundaries" => at(&self.import_boundaries, index),
            "walk-mirrors" => at(&self.walk_mirrors, index),
            _ => at(&self.readonly_returns, index),
        }
    }
}

/// A contract table with keys that take one of a few words, as the reader checks them.
pub(crate) trait ContractTable: Contract {
    /// The keys that take one of a few words, with the words and the values.
    fn modes(&self) -> Vec<modes::Mode<'_>>;
}

impl ContractTable for WriteOwnerRule {
    fn modes(&self) -> Vec<modes::Mode<'_>> {
        use modes::Mode;
        vec![
            Mode::new("fresh-objects", modes::FRESH_OBJECTS, &self.fresh_objects),
            Mode::new("unresolved", modes::UNRESOLVED_OWNERS, &self.unresolved),
            Mode::new("attribution", modes::ATTRIBUTION, &self.attribution),
            Mode::new("own-receiver", modes::OWN_RECEIVER, &self.own_receiver),
        ]
    }
}

impl ContractTable for ReadOwnerRule {
    fn modes(&self) -> Vec<modes::Mode<'_>> {
        use modes::Mode;
        vec![
            Mode::new("unresolved", modes::UNRESOLVED_OWNERS, &self.unresolved),
            Mode::new("attribution", modes::ATTRIBUTION, &self.attribution),
            Mode::new("own-receiver", modes::OWN_RECEIVER, &self.own_receiver),
        ]
    }
}

impl ContractTable for CallOwnerRule {
    fn modes(&self) -> Vec<modes::Mode<'_>> {
        use modes::Mode;
        vec![
            Mode::new("unresolved", modes::UNRESOLVED_OWNERS, &self.unresolved),
            Mode::new("references", modes::REFERENCES, &self.references),
            Mode::new("attribution", modes::ATTRIBUTION, &self.attribution),
            Mode::new("own-receiver", modes::OWN_RECEIVER, &self.own_receiver),
            Mode::new(
                "targets-call-each-other",
                modes::TARGETS_CALL_EACH_OTHER,
                &self.targets_call_each_other,
            ),
        ]
    }
}

impl ContractTable for EffectBoundaryRule {
    fn modes(&self) -> Vec<modes::Mode<'_>> {
        use modes::Mode;
        vec![
            Mode::new("fresh-objects", modes::FRESH_OBJECTS, &self.fresh_objects),
            Mode::new("references", modes::REFERENCES, &self.references),
            Mode::new("unresolved", modes::UNRESOLVED, &self.unresolved),
        ]
    }
}

impl ContractTable for ImportBoundaryRule {
    fn modes(&self) -> Vec<modes::Mode<'_>> {
        use modes::Mode;
        vec![
            Mode::new("type-checking", modes::TYPE_CHECKING, &self.type_checking),
            Mode::new("reach", modes::REACH, &self.reach),
            Mode::new("unresolved", modes::UNRESOLVED, &self.unresolved),
            Mode::new("module-reads", modes::MODULE_READS, &self.module_reads),
        ]
    }
}
