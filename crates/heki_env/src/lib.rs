//! Environment resolution, `RuntimeProfile`, and Ruff/`t-linter`-compatible `heki` configuration.

mod config_schema;
mod contract_names;
mod contracts;
mod declared;
mod defaults;
pub mod discovery;
mod empty;
pub mod environment;
pub mod flags;
mod fold;
pub mod glob;
mod import_boundary;
pub mod ini;
mod inline_suppressions;
mod layers;
mod levels;
mod markers;
pub mod modes;
pub mod problem;
mod published;
mod pytest_settings;
pub mod regex;
mod ruff;
mod schema;
pub mod segments;
mod selector;
pub mod settings_files;
mod stdlib;

pub use config_schema::config_schema;
pub use contract_names::{NamedTwice, contract_label};
pub use contracts::{
    CallOwnerRule, Contract, EffectBoundaryRule, InvalidationRule, ReadOnlyReturnRule,
    ReadOwnerRule, WalkArgument, WalkEntry, WalkMirrorRule, WalkTable, WriteOwnerRule,
};
pub use declared::{
    Build, Declared, EntryPoint, Locked, PackagesFind, builds_extension_modules,
    normalize_distribution, requirement_name, setup_cfg_builds,
};
pub use defaults::with_defaults;
pub use empty::EmptyContract;
pub use fold::{
    ConfigSources, DefinedAt, EntryPlace, FoldProblem, UnusedDefaults, UnusedGroup, included_files,
    shown_path,
};
pub use import_boundary::ImportBoundaryRule;
pub use inline_suppressions::{
    AllowTable, DeniedTools, EveryTool, InlineSuppressionTable, InlineSuppressionWord,
    InlineSuppressions, SuppressionTool, SuppressionTools, ToolGroup, ToolSet,
};
pub use layers::{Layer, LayerTable, LayersFault};
pub use levels::{BaselineMode, Reasons, UnmatchedEntries, UnusedAllowances};
pub use problem::{Docs, Explain, Problem, RemovedEntry, Setting};
pub use published::{SCHEMA_SITE, published_schema};
pub use pytest_settings::{
    PYTEST_SETTINGS_FILES, TestFiles, pytest_discovery_open, pytest_skips_imported_tests,
};
pub use schema::{RemovedFrom, removed_contract_keys};
pub use selector::{
    AttributeEntry, AttributeTable, CallOwnerTarget, ClassEntry, ClassTable, FunctionEntry,
    FunctionTable, GroupEntry, ImportExclusion, NamesTable, PairTable, PassedTo, ScopeEntry, TESTS,
    names_table_text, takes_function_tables, takes_names_tables,
};
pub use stdlib::is_stdlib_module;

use contracts::ContractTable;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use thiserror::Error;

/// The folder of `heki check` results below the project root, unless `cache-dir` names another.
pub const CACHE_DIR_NAME: &str = ".heki_cache";

/// Target Python minor version driving semantics (PEP 709, PEP 649, PEP 810) and KB projection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PythonVersion {
    pub major: u8,
    pub minor: u8,
}

impl PythonVersion {
    pub const PY311: Self = Self {
        major: 3,
        minor: 11,
    };
    pub const PY312: Self = Self {
        major: 3,
        minor: 12,
    };
    pub const PY313: Self = Self {
        major: 3,
        minor: 13,
    };
    pub const PY314: Self = Self {
        major: 3,
        minor: 14,
    };
    pub const PY315: Self = Self {
        major: 3,
        minor: 15,
    };

    /// The versions heki checks, the oldest first.
    pub const SUPPORTED: [Self; 5] = [
        Self::PY311,
        Self::PY312,
        Self::PY313,
        Self::PY314,
        Self::PY315,
    ];

    pub fn parse_tag(tag: &str) -> Option<Self> {
        Self::SUPPORTED
            .into_iter()
            .find(|version| version.spellings().iter().any(|spelling| spelling == tag))
    }

    /// The two spellings `target-version` reads for the version: `py312` and `3.12`.
    fn spellings(self) -> [String; 2] {
        [self.tag(), format!("{}.{}", self.major, self.minor)]
    }

    /// The regular expression of every spelling [`Self::parse_tag`] reads.
    pub fn tag_pattern() -> String {
        let spellings = Self::SUPPORTED.map(|version| version.spellings().join("|"));
        format!("^({})$", spellings.join("|").replace('.', "\\."))
    }

    /// The `target-version` spelling of the version (`py312`), which [`Self::parse_tag`] reads.
    pub fn tag(self) -> String {
        format!("py{}{}", self.major, self.minor)
    }
}

/// Materialized runtime feature profile (no version branching inside analysis passes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeProfile {
    pub python_version: PythonVersion,
    /// PEP 709 (3.12+): list/set/dict comprehensions are inlined into enclosing frames.
    pub pep709_inlined_comprehensions: bool,
    /// PEP 649 (3.14+): annotations are evaluated lazily in `__annotate__` scopes.
    pub pep649_deferred_annotations: bool,
    /// PEP 810 (3.15+): explicit `lazy import` / `lazy from ... import ...`.
    pub pep810_lazy_imports: bool,
    /// PEP 661 (3.15+): the builtin `sentinel`, whose objects `copy.copy` and `copy.deepcopy` keep.
    pub pep661_builtin_sentinel: bool,
}

impl From<PythonVersion> for RuntimeProfile {
    fn from(v: PythonVersion) -> Self {
        Self {
            python_version: v,
            pep709_inlined_comprehensions: v >= PythonVersion::PY312,
            pep649_deferred_annotations: v >= PythonVersion::PY314,
            pep810_lazy_imports: v >= PythonVersion::PY315,
            pep661_builtin_sentinel: v >= PythonVersion::PY315,
        }
    }
}

/// Diagnostic severity override (matches `t-linter` / `ty`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Error,
    Warning,
}

impl Severity {
    /// The name the configuration and the reports write.
    pub const fn word(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
        }
    }
}

/// `[tool.heki.lint]` section (Ruff + `t-linter` conventions, kebab-case).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct LintConfig {
    /// Unset: the default rules. An empty list selects no rule before
    /// `extend-select`, as in Ruff.
    pub select: Option<Vec<String>>,
    pub extend_select: Vec<String>,
    pub ignore: Vec<String>,
    pub severity: BTreeMap<String, Severity>,
    pub per_file_ignores: BTreeMap<String, Vec<String>>,
    /// `EFF101` / `EFF105` / `EFF106` context relaxation for test code (`test_*.py` and `*_test.py` files, `conftest.py`, and files under
    /// `tests/`). Defaults to `true`; set `false` to check test files (e.g. rule fixtures).
    #[schemars(extend("default" = flags::RELAX_ASYNC_IN_TESTS))]
    pub relax_async_in_tests: Option<bool>,
    /// Whether the rules that report slower code (`EFF102`, `EFF103`, `EFF105`, `DATA101`, and the
    /// `OPT` rules) skip test code, found as `relax-async-in-tests` finds it. Defaults to `true`;
    /// set `false` to report slower code in tests too.
    #[schemars(extend("default" = flags::RELAX_SLOWDOWN_IN_TESTS))]
    pub relax_slowdown_in_tests: Option<bool>,
    /// Whether the rules whose code or name is not selected also show their heuristic
    /// reports (an `EFF101` report of a call only some paths make). It runs no other rule.
    /// Defaults to `false`.
    #[schemars(extend("default" = false))]
    pub heuristic: Option<bool>,
    /// The least severity whose reports make `heki check` fail (exit code 1). Defaults to
    /// `error`: warnings, which a heuristic report and a default rule's report in test code are
    /// unless the configuration makes them fail, are reported without failing the run.
    #[schemars(extend("default" = Severity::Error))]
    pub fail_on: Option<Severity>,
    /// Rules (codes, names, or prefixes, as `select` takes them) and `invalid-syntax`, whose
    /// reports fail the run whatever their tier and in test code too, as `fail = true` does for
    /// the reports of a contract: their severity is `error`.
    pub fail: Vec<String>,
    /// Rules (codes, names, or prefixes, as `select` takes them) whose fixes `--fix`, `--diff`,
    /// and `--unsafe-fixes` do not apply. Their reports are still shown, and the language server
    /// still offers their fixes.
    pub unfixable: Vec<String>,
    /// Report the codes of suppression comments that suppressed no report of a rule that ran,
    /// and the baseline entries that matched no report. Defaults to `false`.
    #[schemars(extend("default" = false))]
    pub report_unused_suppressions: Option<bool>,
    /// Report `# heki: ignore` comments that name no rule. Defaults to `false`.
    #[schemars(extend("default" = false))]
    pub require_suppression_codes: Option<bool>,
    /// Which inline suppression comments are reported: `"allow"` (the default) none, `"report"`
    /// those that suppress heki rules, and a table the comments of the tools its `deny` names,
    /// heki's and other tools', except where an `allow` table allows them.
    #[schemars(extend("default" = InlineSuppressions::default()))]
    pub inline_suppressions: Option<InlineSuppressions>,
    /// What `heki check` does with a path it is given to report on (`--touched`, a file among
    /// PATHS) that names no analyzed file, or a directory among PATHS with no analyzed file below
    /// it: `warning` (the default) names it and goes on, `error` stops the run with exit code 2
    /// before it reports.
    #[schemars(extend("default" = Severity::Warning))]
    pub unmatched_paths: Option<Severity>,
    /// What `heki check` does with a contract entry that matches nothing in the analyzed files.
    /// Unset, a run over the whole project fails on an entry of `targets`, `scopes`,
    /// `importers`, or `producers`, and warns about the others.
    pub unmatched_contract_entries: Option<UnmatchedEntries>,
    /// What `heki check` does with a declared contract it does not check: one whose rule `ignore`
    /// names, one whose importers it cannot all judge, and code that analyzed files import and
    /// `exclude` or an ignore file leaves out. Unset, the first two are warnings and the last is a
    /// note.
    pub unchecked_contracts: Option<UnmatchedEntries>,
    /// `true`: `EFF112` (`set-order-output`) also counts the text of `warnings.warn` as an
    /// output, as it counts the message of a raised exception. Defaults to `false`.
    #[schemars(extend("default" = false))]
    pub set_order_output_warnings: Option<bool>,
    /// `true`: a baseline entry that allows more than the run found (a smaller count, fewer
    /// exact sites, a group of fewer modules) fails `heki check`, as one that matched no report
    /// does. Defaults to `false`: such an entry gets a note.
    #[schemars(extend("default" = false))]
    pub baseline_exact: Option<bool>,
    /// `"required"`: a baseline entry in no group (of a version 4 baseline, whose groups give
    /// reasons) fails `heki check`. Defaults to `"optional"`.
    #[schemars(extend("default" = Reasons::default()))]
    pub baseline_reasons: Option<Reasons>,
    /// `[lint.exceptions]`: where an exception the rules about escaping exceptions follow
    /// (`EFF121`) ends.
    pub exceptions: ExceptionsConfig,
}

/// `[tool.heki.lint.exceptions]`: settings of the rules that follow an exception to where it
/// ends (`EFF121`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct ExceptionsConfig {
    /// Functions that count as entry points besides the `[project.scripts]` and
    /// `[project.gui-scripts]` the project declares and its `if __name__ == "__main__":` blocks,
    /// by their dotted names, as contracts name them: `"pkg.api.generate"`, `"pkg.cli.App.run"`.
    /// An exception that ends one of them ends the program, or reaches its caller as the error
    /// of the call (a library's public function). Defaults to none.
    pub entries: Vec<String>,
}

impl LintConfig {
    /// `fail-on`, or its default `error`.
    pub fn fail_on_severity(&self) -> Severity {
        self.fail_on.unwrap_or(Severity::Error)
    }

    /// `unmatched-paths`, or its default `warning`.
    pub fn unmatched_paths_severity(&self) -> Severity {
        self.unmatched_paths.unwrap_or(Severity::Warning)
    }

    /// The table `inline-suppressions` stands for ([`InlineSuppressions::table`]): `None` when
    /// it denies no comment.
    pub fn inline_suppression_table(&self) -> Option<InlineSuppressionTable> {
        self.inline_suppressions
            .as_ref()
            .and_then(InlineSuppressions::table)
    }
}

/// A group of `[groups]`: a list of entries, or a table of them with the reason they are
/// listed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum GroupSetting {
    Entries(Vec<GroupEntry>),
    Table(GroupTable),
}

/// A group written as a table.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct GroupTable {
    /// Why the entries are listed: shown wherever one of them is reported.
    pub reason: Option<String>,
    pub entries: Vec<GroupEntry>,
}

impl<'de> Deserialize<'de> for GroupSetting {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::value::{MapAccessDeserializer, SeqAccessDeserializer};

        struct Group;
        impl<'de> serde::de::Visitor<'de> for Group {
            type Value = GroupSetting;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a list of entries, or a table of `entries` and `reason`")
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                seq: A,
            ) -> Result<Self::Value, A::Error> {
                Vec::deserialize(SeqAccessDeserializer::new(seq)).map(GroupSetting::Entries)
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<Self::Value, A::Error> {
                GroupTable::deserialize(MapAccessDeserializer::new(map)).map(GroupSetting::Table)
            }
        }
        deserializer.deserialize_any(Group)
    }
}

/// `[[tool.heki.lambda-parameters]]`: the classes of the parameters of the lambdas that the
/// calls of `passed-to`, in any module, pass to its parameter `parameter`, by position. The
/// types belong to the lambdas, so every contract reads them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct LambdaParameters {
    /// The called class or function by its qualified name, as a passed-to table of `scopes`
    /// names it (`pkg.passes.PassSpec`).
    pub passed_to: String,
    /// The name of the parameter the lambdas are passed to.
    pub parameter: String,
    /// The classes of the lambdas' parameters, by position: a class or protocol as the lambdas'
    /// module names it or by its full dotted name, or `MODULE.GLOB`, any class of `MODULE` whose
    /// name the glob matches; `_` or an empty entry leaves a position as it is.
    pub classes: Vec<String>,
}

impl LambdaParameters {
    /// The passed-to table selecting the lambdas the table types.
    pub fn passed(&self) -> PassedTo {
        PassedTo::new(&self.passed_to, &self.parameter)
    }
}

/// `[tool.heki.imports]`: which imports the import rules count, and which distributions
/// provide the modules they import.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct ImportsConfig {
    /// The timing classes of the imports `IMP101` follows (`"body"`, `"lazy"`, `"function"`,
    /// `"type-checking"`); unset: `["body"]`, the imports that run while a module loads. An empty
    /// list follows none.
    #[schemars(extend("default" = modes::CYCLE_EDGES, "items" = {"type": "string", "enum": modes::TIMING}))]
    pub cycle_edges: Option<Vec<String>>,
    /// The distributions that may provide a module outside the project, by the module (it and
    /// the modules below it): `IMP302` takes them instead of the catalog's and of the
    /// distributions named like the module.
    pub module_distributions: BTreeMap<String, Vec<String>>,
}

/// `[[tool.heki.ecosystem]]` user addition / override of a Layer 2 ecosystem KB entry.
///
/// `effects` holds Execution Effect names exactly as spelled in `kb/ecosystem/*.toml`
/// (snake_case, e.g. `"net"`); `heki_kb` validates them when merging. An override
/// sets the keys it lists (a key left out stays as it is) on the built-in entry for the same `symbol`, whose
/// other keys stay.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct EcosystemOverride {
    pub symbol: String,
    pub effects: Option<Vec<String>>,
    pub async_safe: Option<bool>,
    pub offloads_blocking_arg: Option<u8>,
    pub excluded: Option<bool>,
    pub copy_sanitizer: Option<CopySanitizerSetting>,
    /// The class of the instances the call returns (a factory).
    pub return_type: Option<String>,
    /// `EFF106`: a `with` over an instance of this class, or over the call's result, holds a
    /// synchronous lock or a database transaction.
    pub sync_lock_or_tx: Option<bool>,
    /// `EFF109`: an instance of this class is a lock its holder cannot take again.
    pub non_reentrant_lock: Option<bool>,
    /// `EFF110`: tasks may not be inside this method on one object at once (`"always"`,
    /// `"when_unbound"`, `"unbinds"`, validated by `heki_kb`).
    pub one_at_a_time: Option<String>,
    /// `EFF112`: the call writes an argument, or serializes it into text, in the order of its
    /// elements.
    pub writes_in_order: Option<OrderedOutputSetting>,
    /// A `with` over the result of the call, or over an instance of the class, holds a cancel
    /// scope of the task that enters it until it exits (a task group, a nursery, a timeout).
    pub task_scope: Option<bool>,
    /// The call turns the generator function passed at this argument into a context manager
    /// (`fastapi.Depends(f)`, `contextlib.contextmanager(f)` called by hand).
    pub wraps_generator: Option<ArgSlotSetting>,
    /// `true`: a `with` over the result of the call, or over an instance of the class, sets a
    /// context variable until it exits. `{ reset = ... }`: the call sets a context variable and
    /// returns a token, and the value stays set until the token is passed to `reset`.
    pub context_token: Option<ContextTokenSetting>,
    /// The kind of data value the call returns, or reading the attribute `symbol` gives
    /// (`"json"`: a value a JSON, YAML or TOML loader builds); `false` for none.
    pub data_value: Option<DataValueSetting>,
    /// The call's result keeps a data value's kinds apart (a key or comparator function that
    /// tells `true` from `1`).
    pub data_key: Option<bool>,
    /// What the call gives that changes from call to call or from run to run (`"clock"`: the
    /// time of the call, `"random"`: a random value), forbidden by the effect boundaries that
    /// forbid `nondeterminism`; `false` for nothing.
    pub nondeterminism: Option<NondeterminismSetting>,
    /// The class of what reading the attribute `symbol` names on an instance of a library
    /// class gives (`package.module.Client.chat`); it takes no other key.
    pub attribute_type: Option<String>,
}

/// `data-value`: the kind of data value (`"json"`, validated by `heki_kb`), or `false` for none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum DataValueSetting {
    Flag(bool),
    Kind(String),
}

impl<'de> Deserialize<'de> for DataValueSetting {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl serde::de::Visitor<'_> for Visitor {
            type Value = DataValueSetting;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a kind of data value (`\"json\"`) or `false`")
            }
            fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<Self::Value, E> {
                Ok(DataValueSetting::Flag(v))
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(DataValueSetting::Kind(v.to_owned()))
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

/// `nondeterminism`: what the call gives that changes from run to run (`"clock"` or `"random"`,
/// validated by `heki_kb`), or `false` for nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum NondeterminismSetting {
    Flag(bool),
    Kind(String),
}

impl<'de> Deserialize<'de> for NondeterminismSetting {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl serde::de::Visitor<'_> for Visitor {
            type Value = NondeterminismSetting;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("`\"clock\"`, `\"random\"`, or `false`")
            }
            fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<Self::Value, E> {
                Ok(NondeterminismSetting::Flag(v))
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(NondeterminismSetting::Kind(v.to_owned()))
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

/// `writes-in-order`: the argument written (`arg`, a position not counting the receiver, or
/// `param`, a keyword; with neither, every positional argument) and the keyword argument that
/// sorts the keys of the mappings written first (`sorted-by`), sorting by default when
/// `sorted-by-default` is true.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct OrderedOutputSetting {
    pub arg: Option<u8>,
    pub param: Option<String>,
    pub sorted_by: Option<String>,
    pub sorted_by_default: bool,
}

/// An argument of a call: at position `arg` (not counting the receiver), or passed by the
/// keyword `param`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct ArgSlotSetting {
    pub arg: Option<u8>,
    pub param: Option<String>,
}

/// `context-token`: `true` for a context manager whose `with` sets a context variable until it
/// exits, `false` for none, or a table naming the call that takes back the token the call returns
/// (`{ reset = "opentelemetry.context.detach" }`, validated by `heki_kb`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum ContextTokenSetting {
    Flag(bool),
    Reset(ContextTokenReset),
}

/// `context-token = { reset = ... }`: what takes the token back, a method of the call's receiver
/// by its name (`"reset"`) or a function by its dotted path (`"opentelemetry.context.detach"`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct ContextTokenReset {
    pub reset: String,
}

impl<'de> Deserialize<'de> for ContextTokenSetting {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = ContextTokenSetting;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("`true`, `false`, or a table with `reset`")
            }
            fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<Self::Value, E> {
                Ok(ContextTokenSetting::Flag(v))
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<Self::Value, A::Error> {
                let reset = ContextTokenReset::deserialize(
                    serde::de::value::MapAccessDeserializer::new(map),
                )?;
                Ok(ContextTokenSetting::Reset(reset))
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

/// `copy-sanitizer`: the depth of the copy the call returns (`"shallow"` / `"deep"`, validated
/// by `heki_kb`), or `true` for a shallow copy and `false` for none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum CopySanitizerSetting {
    Flag(bool),
    Depth(String),
}

/// The keys whose entries name a contract of `kind` without `name`: the first that is not empty.
/// An import boundary without `importers` is named by `layers`, `independent` or `entry-packages`.
pub(crate) fn subject_keys(kind: &str) -> &'static [&'static str] {
    match kind {
        "effect-boundaries" => &["scopes"],
        "import-boundaries" => &["importers", "layers", "independent", "entry-packages"],
        "readonly-returns" => &["producers"],
        _ => &["targets"],
    }
}

/// Top-level `[tool.heki]` or `heki.toml` configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct HekiConfig {
    /// The Python version heki checks for, `py312` or `3.12`, from 3.11 to 3.15. Unset: the
    /// oldest supported version `project.requires-python` allows, else 3.12.
    #[schemars(extend("pattern" = PythonVersion::tag_pattern()))]
    pub target_version: Option<String>,
    /// A PEP 440 specifier the running heki must satisfy (`>=0.2.6`). An older heki
    /// refuses the file before it reads any other key.
    pub required_version: Option<String>,
    pub exclude: Option<Vec<String>>,
    pub extend_exclude: Vec<String>,
    /// Source roots: project-relative directories whose files are named
    /// relative to them. Unset: heki detects them.
    pub src: Option<Vec<String>>,
    /// Where the configuration writes each `src` entry, in the order of `src`, so a message
    /// about an entry points at it. Empty when the places are not known.
    #[serde(skip)]
    pub src_places: Vec<EntryPlace>,
    pub baseline: Option<PathBuf>,
    /// The cache folder of `heki check`, relative to the project root (`.heki_cache` when
    /// unset); `--cache-dir` and `HEKI_CACHE_DIR` override it.
    #[schemars(extend("default" = CACHE_DIR_NAME))]
    pub cache_dir: Option<PathBuf>,
    pub lint: LintConfig,
    pub write_owners: Vec<WriteOwnerRule>,
    pub read_owners: Vec<ReadOwnerRule>,
    pub call_owners: Vec<CallOwnerRule>,
    pub readonly_returns: Vec<ReadOnlyReturnRule>,
    pub invalidation: Vec<InvalidationRule>,
    pub effect_boundaries: Vec<EffectBoundaryRule>,
    pub import_boundaries: Vec<ImportBoundaryRule>,
    pub walk_mirrors: Vec<WalkMirrorRule>,
    /// The `<contract>-defaults` tables of the main file, their groups expanded. The loaders
    /// have folded each into the tables of its contract, so the contracts above hold the
    /// effective values. A table a tool adds to the configuration afterwards takes them through
    /// [`with_defaults`].
    pub write_owners_defaults: Option<WriteOwnerRule>,
    pub read_owners_defaults: Option<ReadOwnerRule>,
    pub call_owners_defaults: Option<CallOwnerRule>,
    pub readonly_returns_defaults: Option<ReadOnlyReturnRule>,
    pub invalidation_defaults: Option<InvalidationRule>,
    pub effect_boundaries_defaults: Option<EffectBoundaryRule>,
    pub import_boundaries_defaults: Option<ImportBoundaryRule>,
    pub walk_mirrors_defaults: Option<WalkMirrorRule>,
    pub imports: ImportsConfig,
    /// `[tool.heki.library-types]`: the environment library declarations are read from.
    pub library_types: environment::LibraryTypesConfig,
    pub ecosystem: Vec<EcosystemOverride>,
    /// The classes of the parameters of the lambdas passed to a parameter of a callable, by the
    /// callable and the parameter, in the order of the files and their tables.
    pub lambda_parameters: Vec<LambdaParameters>,
    /// Further files of contract tables, their defaults tables, `lambda-parameters` tables, and
    /// groups, relative to this file.
    pub include: Vec<String>,
    /// Named lists of entries: an entry `@name` of a list of a contract, a defaults table, or
    /// another group stands for the group's entries. The loaders write them out.
    pub groups: BTreeMap<String, GroupSetting>,
    /// What the loaders read besides this file, and where the contract entries come from (not
    /// a `[tool.heki]` key).
    #[serde(skip)]
    pub sources: ConfigSources,
    /// The contracts written without `name`, by kind and position among those of the kind:
    /// the loaders name each by the first entry of its subject key (not a `[tool.heki]` key).
    #[serde(skip)]
    pub derived_names: BTreeSet<(&'static str, usize)>,
    /// The version `project.requires-python` of the project's `pyproject.toml` selects
    /// ([`requires_python_lower_bound`]): the `target-version` default (read by the loaders,
    /// not a `[tool.heki]` key).
    #[serde(skip)]
    pub requires_python: Option<RequiresPython>,
    /// `project.name` of the project's `pyproject.toml` (read by the loaders, not a
    /// `[tool.heki]` key): the `<project-name>` source root of the detected layout.
    #[serde(skip)]
    pub project_name: Option<String>,
    /// The workspace tables of the project's `pyproject.toml` and `hatch.toml` (read by the
    /// loaders, not a `[tool.heki]` key): their members are detected source roots.
    #[serde(skip)]
    pub workspaces: Vec<WorkspaceMembers>,
    /// What the project's `pyproject.toml` declares about its distribution ([`Declared`]; read
    /// by the loaders, not a `[tool.heki]` key).
    #[serde(skip)]
    pub declared: Option<Declared>,
    /// What the project's `pyproject.toml` (and the `hatch.toml` beside it) says about the build
    /// of its distribution ([`Build`]; read by the loaders, not a `[tool.heki]` key). `None`
    /// without a `pyproject.toml`.
    #[serde(skip)]
    pub build: Option<Build>,
    /// The test files the project's pytest settings name ([`TestFiles::read`]; read at the
    /// project root, not a `[tool.heki]` key).
    #[serde(skip)]
    pub test_files: TestFiles,
    /// Whether heki was set up in the project: the configuration was read from a file that holds
    /// heki settings, any file but a `pyproject.toml`, or the `[tool.heki]` table of one (read by
    /// the loaders, not a `[tool.heki]` key). A `pyproject.toml` without the table leaves it
    /// `false`, as no configuration file does.
    #[serde(skip)]
    pub configured: bool,
}

/// The members one workspace table lists (`[tool.uv.workspace]`, the `workspace` of a Hatch
/// environment, `[tool.pdm.workspace]`): directories given as globs relative to the project
/// root (`packages/*`), less the ones an `exclude` glob matches.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkspaceMembers {
    pub members: Vec<String>,
    pub exclude: Vec<String>,
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("cannot read the configuration file `{}`: {cause}", path.display())]
    Io {
        path: PathBuf,
        cause: std::io::Error,
    },
    #[error("the configuration file is not valid TOML: {message}")]
    Syntax {
        path: PathBuf,
        position: Option<(u32, u32)>,
        message: String,
    },
    /// A key its table does not have.
    #[error("unknown key `{key}` in {}", problem::table_name(*layout, table))]
    UnknownKey {
        path: PathBuf,
        layout: ConfigLayout,
        position: Option<(u32, u32)>,
        table: String,
        key: String,
        /// The keys below the key, when it opens a table.
        keys_inside: Box<[String]>,
        /// What to write instead of a removed key, when that depends on the values around it.
        instead: Box<[String]>,
    },
    /// A value of the wrong type, or not one the key takes.
    #[error("{}{message}", key.as_ref().map(|(table, key)| format!("invalid `{key}` in {}: ", problem::table_name(*layout, table))).unwrap_or_default())]
    Value {
        path: PathBuf,
        layout: ConfigLayout,
        position: Option<(u32, u32)>,
        /// The table and key of the value, when the error has a position.
        key: Option<(String, String)>,
        message: String,
    },
    #[error("`[tool.heki]` outside a `pyproject.toml`")]
    ToolTable {
        path: PathBuf,
        position: Option<(u32, u32)>,
    },
    #[error("`{key}` at the top level of a `pyproject.toml`")]
    TopLevelSetting {
        path: PathBuf,
        key: String,
        position: Option<(u32, u32)>,
    },
    /// `required-version` names a heki release this one is not.
    #[error("this is heki {running}, but the configuration requires `{required}`")]
    RequiredVersion {
        path: PathBuf,
        position: Option<(u32, u32)>,
        required: String,
        running: &'static str,
    },
    #[error("invalid `src` entry `{entry}`: {reason}")]
    SourceRoot {
        path: PathBuf,
        entry: String,
        reason: &'static str,
    },
    /// The included files or the groups do not fold into one configuration.
    #[error("{problem}")]
    Fold {
        path: PathBuf,
        position: Option<(u32, u32)>,
        problem: FoldProblem,
    },
    /// Two contracts of a kind with one name, the one at `position` without `name`.
    #[error("two `{}` contracts are named `{}`", .named.kind, .named.name)]
    SameName {
        path: PathBuf,
        position: Option<(u32, u32)>,
        named: Box<NamedTwice>,
    },
    /// A key of a contract or a defaults table that takes one of a few words ([`modes`]), with
    /// another value.
    #[error("unknown `{key}` value `{value}` in {table} (expected {})", modes::listed(.words))]
    UnknownMode {
        table: modes::ModeTable,
        key: &'static str,
        value: String,
        words: &'static [&'static str],
    },
    /// A key that takes one of a few words, with a value heki now spells another way
    /// ([`modes::RENAMED_MODES`]).
    #[error("`{key}` value `{value}` in {table} is renamed")]
    RenamedMode {
        table: modes::ModeTable,
        key: &'static str,
        value: &'static str,
        now: &'static str,
    },
    /// The `layers` or `independent` of an import boundary, with a key they replace or too few
    /// entries.
    #[error("{fault} in import-boundaries `{name}`")]
    Layers { name: String, fault: LayersFault },
    /// A contract that no code can break ([`empty`]), at its table.
    #[error("{contract}")]
    Empty {
        path: PathBuf,
        position: Option<(u32, u32)>,
        contract: EmptyContract,
    },
    /// The `{name}` segments of a contract table.
    #[error("{0}")]
    Segments(Box<segments::ContractNames>),
}

impl Explain for ConfigError {
    fn explain(&self) -> Problem {
        let problem = Problem::new(self.to_string());
        let at = |problem: Problem, path: &Path, position: &Option<(u32, u32)>| {
            position.map_or(problem.clone(), |(line, column)| {
                problem.at(path, line, column)
            })
        };
        match self {
            Self::Io { .. } => problem
                .help("pass an existing file to `--config`, or run heki where heki.toml or pyproject.toml is readable")
                .docs(Docs::ConfigFiles),
            Self::Syntax { path, position, .. } => at(problem, path, position)
                .help("heki reads its settings from this file: fix the TOML here, or name another file with `--config`")
                .docs(Docs::ConfigFiles),
            Self::UnknownKey {
                path,
                layout,
                position,
                table,
                key,
                keys_inside,
                instead,
            } => schema::explain_unknown_key(
                at(problem, path, position),
                *layout,
                (table, key),
                keys_inside,
                instead,
            ),
            Self::Value {
                path,
                layout,
                position,
                key,
                ..
            } => {
                let mut problem = at(problem, path, position);
                let help = key.as_ref().and_then(|(t, k)| schema::value_help(*layout, t, k));
                problem.help.extend(help);
                problem.docs(key.as_ref().map_or(Docs::ConfigTables, |(t, k)| Docs::of_key(t, k)))
            }
            Self::RequiredVersion {
                path,
                position,
                required,
                ..
            } => at(problem, path, position)
                .help(format!(
                    "install a heki that satisfies `{required}` (`pip install --upgrade heki`), or change `required-version` in this file"
                ))
                .docs(Docs::RequiredVersion),
            Self::ToolTable { path, position } => at(problem, path, position)
                .help("only a `pyproject.toml` holds the settings under `tool.heki`; this file holds them at the top level: write `[lint]` and `[[write-owners]]`, not `[tool.heki.lint]`")
                .docs(Docs::ConfigTables),
            Self::TopLevelSetting { path, key, position } => {
                let header = crate::schema::pyproject_header(key)
                    .map_or_else(String::new, |header| format!(", as `{header}`"));
                at(problem, path, position)
                    .help(format!("a `pyproject.toml` holds heki's settings under `[tool.heki]`: move `{key}` into `[tool.heki]`{header}"))
                    .docs(Docs::ConfigTables)
            }
            Self::Fold {
                path,
                position,
                problem: fold,
            } => fold.explain(at(problem, path, position)),
            Self::SameName {
                path,
                position,
                named,
            } => {
                let NamedTwice { kind, other, .. } = &**named;
                let other = other
                    .as_ref()
                    .map_or_else(String::new, |at| format!(", as the contract at {at} is"));
                at(problem, path, position)
                    .help(format!(
                        "this contract has no `name`, so it is named by the first entry of `{}` and the count of the others{other}: give one of them a `name`",
                        subject_keys(kind)[0]
                    ))
                    .docs(Docs::ContractNames)
            }
            Self::UnknownMode {
                table,
                key,
                value,
                words,
            } => {
                let near = problem::nearest(value, words.iter().copied());
                let setting = table.setting(key, value);
                problem
                    .did_you_mean(near.into_iter().map(str::to_owned).collect())
                    .docs(Docs::of_table(&setting.table))
                    .setting(setting)
            }
            Self::RenamedMode {
                table,
                key,
                value,
                now,
            } => {
                let setting = table.setting(key, value);
                problem
                    .help(format!(
                        "`\"{value}\"` is now `\"{now}\"`, which counts the same uses"
                    ))
                    .docs(Docs::of_table(&setting.table))
                    .setting(setting)
            }
            Self::Layers { name, fault } => fault.explain(name, problem),
            Self::Empty {
                path,
                position,
                contract,
            } => contract.explain(at(problem, path, position)),
            Self::Segments(names) => names.explain(problem),
            Self::SourceRoot { path, entry, .. } => problem
                .help("list directories relative to the project root: `src = [\"src\"]`")
                .docs(Docs::SourceRoots)
                .setting(Setting {
                    key: Some("src".to_owned()),
                    value: Some(entry.clone()),
                    ..Setting::default()
                })
                .locate(Some(path)),
        }
    }
}

/// The project-relative POSIX form of a `src` entry (`./lib/` -> `lib`; `.`, the project root
/// itself, -> the empty string), or why it names no directory of the project: it must be
/// relative to the project root, stay inside it, and name directories, not globs.
pub fn source_root(entry: &str) -> Result<String, &'static str> {
    let mut parts: Vec<&str> = Vec::new();
    for c in Path::new(entry).components() {
        match c {
            std::path::Component::Normal(part) => {
                let part = part.to_str().ok_or("the path is not valid UTF-8")?;
                if part.contains(['*', '?', '[', ']', '{', '}']) {
                    return Err("globs are not accepted yet: list the directories");
                }
                parts.push(part);
            }
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                return Err("the directory is outside the project root");
            }
            std::path::Component::RootDir | std::path::Component::Prefix(_) => {
                return Err("the path must be relative to the project root");
            }
        }
    }
    Ok(parts.join("/"))
}

/// Which tables of a configuration file hold the settings, by the file's name (as Ruff reads
/// `pyproject.toml` and `ruff.toml`): a `pyproject.toml` holds them in `[tool.heki]`, its other
/// tables belong to the packaging standards and other tools; any other file (`heki.toml`,
/// `.heki.toml`, a `--config` file) holds them at its top level and nothing else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigLayout {
    PyProject,
    TopLevel,
}

impl ConfigLayout {
    pub fn of(path: &Path) -> Self {
        if path.file_name().is_some_and(|n| n == "pyproject.toml") {
            Self::PyProject
        } else {
            Self::TopLevel
        }
    }

    /// The table that holds the settings: `tool.heki` in a `pyproject.toml`, none (the top
    /// level) in any other file.
    pub const fn table_prefix(self) -> Option<&'static str> {
        match self {
            Self::PyProject => Some("tool.heki"),
            Self::TopLevel => None,
        }
    }

    /// The configuration in `text`, the contents of `path`, of the project rooted at `root`. A
    /// setting is never ignored: an unknown key, a `[tool.heki]` table outside a
    /// `pyproject.toml`, and a setting at the top level of a `pyproject.toml` are errors.
    ///
    /// A `pyproject.toml` holds its own project metadata. Any other file takes it from the
    /// project's `pyproject.toml` at `root`, so the same file gives the same configuration
    /// wherever it sits.
    ///
    /// The configuration is folded into one ([`fold`]): the files `include` lists join it, each
    /// `@name` entry stands for the entries of its group, and a `<contract>-defaults` table
    /// gives the keys its contract's tables leave out. The contracts of the configuration
    /// returned are the folded tables, and its errors name the file and line as written.
    pub fn parse(self, path: &Path, text: &str, root: &Path) -> Result<HekiConfig, ConfigError> {
        let lambda_tables = |error| fold::with_lambda_tables(error, self, path, text, root);
        let doc = Self::syntax(path, text).map_err(lambda_tables)?;
        let written = self
            .read_parsed(path, text, &doc, root)
            .map_err(lambda_tables)?;
        // The syntax tree is handed on to the fold, which reads the main file's includes and
        // tables from it.
        let files = fold::read_files(self, path, text, Some(doc), root).map_err(lambda_tables)?;
        let folded = fold::fold(&files, root)?;
        let mut config = match folded.text {
            None => HekiConfig {
                sources: folded.sources,
                ..written
            },
            Some(text) => HekiConfig {
                groups: written.groups,
                sources: folded.sources,
                configured: written.configured,
                ..self.read(path, &text, root)?
            },
        };
        // A contract without `name` is named by its subject as the configuration writes it.
        if let Err(same) = config.name_contracts() {
            return Err(same.error(&config.sources, path));
        }
        modes::check(&config)?;
        layers::check(&config)?;
        empty::check(&config)?;
        segments::check(&config)?;
        Ok(config)
    }

    /// The configuration of `text` as written: the defaults tables are read, not yet applied.
    fn read(self, path: &Path, text: &str, root: &Path) -> Result<HekiConfig, ConfigError> {
        self.read_parsed(path, text, &Self::syntax(path, text)?, root)
    }

    /// The syntax tree of `text`, the contents of `path`.
    fn syntax(path: &Path, text: &str) -> Result<toml_edit::Document<String>, ConfigError> {
        toml_edit::Document::parse(text.to_owned()).map_err(|e| ConfigError::Syntax {
            path: path.to_path_buf(),
            position: e.span().map(|s| problem::line_column(text, s.start)),
            message: e.message().trim().replace('\n', "; "),
        })
    }

    /// [`Self::read`] of `text` with its syntax tree `doc`.
    fn read_parsed(
        self,
        path: &Path,
        text: &str,
        doc: &toml_edit::Document<String>,
        root: &Path,
    ) -> Result<HekiConfig, ConfigError> {
        schema::check_keys(self, path, text, doc.as_table())?;
        let toml_error = |cause: toml::de::Error| {
            let offset = cause.span().map(|s| s.start);
            let key = offset.and_then(|offset| {
                let root = problem::settings_root(doc.as_table(), self)?;
                schema::key_at("", root, offset)
            });
            ConfigError::Value {
                path: path.to_path_buf(),
                layout: self,
                position: offset.map(|o| problem::line_column(text, o)),
                key,
                message: cause.message().to_owned(),
            }
        };
        let mut config = match self {
            Self::PyProject => {
                let wrapper: PyProjectWrapper = toml::from_str(text).map_err(toml_error)?;
                let workspaces = wrapper.workspaces(path);
                let table: toml::Table = toml::from_str(text).map_err(toml_error)?;
                let mut cfg = HekiConfig {
                    requires_python: wrapper.requires_python(),
                    project_name: wrapper.project_name(),
                    workspaces,
                    declared: Declared::of(&table),
                    build: Some(Build::of(&table, hatch_toml(path).as_ref())),
                    configured: wrapper.tool.heki.is_some(),
                    ..wrapper.tool.heki.unwrap_or_default()
                };
                ruff::inherit_excludes(&mut cfg, &table);
                cfg.with_source_roots(path)
            }
            Self::TopLevel => {
                let mut cfg: HekiConfig = toml::from_str(text).map_err(toml_error)?;
                let pyproject = root.join("pyproject.toml");
                if let Some((w, t)) = project_pyproject(&pyproject)? {
                    ruff::inherit_excludes(&mut cfg, &t);
                    cfg.requires_python = w.requires_python();
                    cfg.project_name = w.project_name();
                    cfg.declared = Declared::of(&t);
                    cfg.build = Some(Build::of(&t, hatch_toml(&pyproject).as_ref()));
                    cfg.workspaces = w.workspaces(&pyproject);
                } else {
                    cfg.workspaces = PyProjectWrapper::default().workspaces(&pyproject);
                }
                cfg.configured = true;
                cfg.with_source_roots(path)
            }
        }?;
        inline_suppressions::check(&config.lint, self, path, text, doc.as_table())?;
        let place = |line| EntryPlace {
            file: path
                .strip_prefix(root)
                .unwrap_or(path)
                .display()
                .to_string(),
            line,
            group: None,
            reason: None,
        };
        config.src_places = self.src_lines(doc, text).into_iter().map(place).collect();
        Ok(config)
    }

    /// The line of each entry of the `src` setting in `text`.
    fn src_lines(self, doc: &toml_edit::Document<String>, text: &str) -> Vec<u32> {
        let table = match self.table_prefix() {
            Some(prefix) => prefix
                .split('.')
                .try_fold(doc.as_table(), |t, key| t.get(key)?.as_table()),
            None => Some(doc.as_table()),
        };
        let entries = table.and_then(|t| t.get("src")?.as_array());
        entries
            .into_iter()
            .flatten()
            .filter_map(|v| v.span())
            .map(|s| problem::line_column(text, s.start).0)
            .collect()
    }
}

#[derive(Debug, Default, Deserialize)]
struct PyProjectWrapper {
    #[serde(default)]
    tool: ToolSection,
    #[serde(default)]
    project: ProjectSection,
}

/// Kept as raw values: a malformed entry only loses what heki infers from it.
#[derive(Debug, Default, Deserialize)]
struct ProjectSection {
    name: Option<toml::Value>,
    #[serde(rename = "requires-python")]
    requires_python: Option<toml::Value>,
}

impl PyProjectWrapper {
    fn requires_python(&self) -> Option<RequiresPython> {
        let spec = self.project.requires_python.as_ref()?.as_str()?;
        requires_python_lower_bound(spec)
    }

    fn project_name(&self) -> Option<String> {
        self.project.name.as_ref()?.as_str().map(str::to_owned)
    }

    /// The workspace tables of this `pyproject.toml` (at `path`) and of the `hatch.toml` next
    /// to it: uv's, every Hatch environment's (`[tool.hatch.envs.<env>]`, `[envs.<env>]` in
    /// `hatch.toml`), and PDM's. A malformed table only loses its members.
    fn workspaces(&self, path: &Path) -> Vec<WorkspaceMembers> {
        let hatch_toml = hatch_toml(path);
        let hatch_envs = [self.tool.hatch.as_ref(), hatch_toml.as_ref()]
            .into_iter()
            .flatten()
            .filter_map(|hatch| hatch.get("envs")?.as_table())
            .flat_map(|envs| envs.values())
            .filter_map(|env| env.get("workspace"));
        let uv = self.tool.uv.as_ref().and_then(|uv| uv.get("workspace"));
        let pdm = self.tool.pdm.as_ref().and_then(|pdm| pdm.get("workspace"));
        uv.into_iter()
            .chain(hatch_envs)
            .chain(pdm)
            .map(WorkspaceMembers::of)
            .filter(|w| !w.members.is_empty())
            .collect()
    }
}

/// The `hatch.toml` beside the `pyproject.toml` at `path`, parsed: `None` when there is none or
/// it does not parse.
fn hatch_toml(path: &Path) -> Option<toml::Value> {
    toml::from_str(&settings_files::read(&path.parent()?.join("hatch.toml")).ok()?).ok()
}

impl WorkspaceMembers {
    /// The `members` and `exclude` of a workspace table. A member is a path string, or a Hatch
    /// table naming it by `path` (`{path = "packages/core", features = ["dev"]}`).
    fn of(table: &toml::Value) -> Self {
        let paths = |key: &str| -> Vec<String> {
            table
                .get(key)
                .and_then(toml::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|entry| entry.as_str().or_else(|| entry.get("path")?.as_str()))
                .map(str::to_owned)
                .collect()
        };
        Self {
            members: paths("members"),
            exclude: paths("exclude"),
        }
    }
}

/// The packaging metadata of the project's `pyproject.toml` and its tables as a whole, read
/// without `[tool.heki]`: the file next to a `heki.toml` does not hold the settings, so
/// nothing in its `[tool.heki]` (an unknown key, a wrong type) removes what the rest of the file
/// declares. A missing file is no metadata; a file that is not TOML is an error, because every
/// fact heki infers from it would otherwise vanish without a word. A malformed entry of the
/// metadata itself only loses what heki infers from it.
fn project_pyproject(
    pyproject: &Path,
) -> Result<Option<(PyProjectWrapper, toml::Table)>, ConfigError> {
    let Ok(text) = settings_files::read(pyproject) else {
        return Ok(None);
    };
    let mut table: toml::Table = toml::from_str(&text).map_err(|e| ConfigError::Syntax {
        path: pyproject.to_path_buf(),
        position: e.span().map(|s| problem::line_column(&text, s.start)),
        message: e.message().trim().replace('\n', "; "),
    })?;
    if let Some(tool) = table.get_mut("tool").and_then(toml::Value::as_table_mut) {
        tool.remove("heki");
    }
    let wrapper = table.clone().try_into().ok();
    Ok(wrapper.map(|wrapper| (wrapper, table)))
}

/// The Python version a `requires-python` specifier selects as the `target-version` default,
/// and how it relates to the versions the specifier allows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequiresPython {
    pub version: PythonVersion,
    pub fit: RequiresPythonFit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequiresPythonFit {
    /// `version` is the oldest minor version the specifier allows.
    Oldest,
    /// The specifier allows older minor versions, which heki does not support, from the one
    /// given (`None` when it sets no lower bound): `version` is the oldest supported one it
    /// allows.
    OlderUnsupported(Option<PythonVersion>),
    /// The specifier allows no supported minor version: `version` is the supported one nearest
    /// to those it allows.
    Nearest,
}

/// The Python version a PEP 440 `requires-python` specifier selects: the oldest supported
/// minor version (3.11–3.15) one of whose releases satisfies every clause (exclusions and
/// patch-level bounds included: `>=3.11, !=3.11.*` selects 3.12). A specifier admitting only
/// older or newer releases selects the nearest end (`>=3.9, <3.11` → 3.11, `>=3.16` → 3.15).
/// `None` (the default version) when it cannot be parsed, admits nothing, or sets no lower
/// bound and admits the default 3.12 (`<4`).
pub fn requires_python_lower_bound(spec: &str) -> Option<RequiresPython> {
    let clauses = spec
        .split(',')
        .map(VersionClause::parse)
        .collect::<Option<Vec<_>>>()?;
    let admits_minor = |major: u8, minor: u8| {
        // A clause changes its verdict only at the patch levels it names: their neighbours
        // stand for every release in between.
        let mut patches = vec![0u32];
        for c in &clauses {
            if c.release.first() == Some(&u32::from(major))
                && c.release.get(1) == Some(&u32::from(minor))
            {
                let p = c.release.get(2).copied().unwrap_or(0);
                patches.extend([p.saturating_sub(1), p, p.saturating_add(1)]);
            }
        }
        let release = |p: u32| [u32::from(major), u32::from(minor), p];
        patches
            .iter()
            .any(|&p| clauses.iter().all(|c| c.admits(&release(p))))
    };
    let supported = PythonVersion::SUPPORTED;
    let has_lower_bound = clauses.iter().any(|c| {
        matches!(
            c.op,
            VersionOp::Ge | VersionOp::Gt | VersionOp::Eq | VersionOp::Compatible
        )
    });
    if !has_lower_bound && admits_minor(3, 12) {
        return None;
    }
    let (major, minor) = (2..=4u8)
        .flat_map(|major| (0..=40u8).map(move |minor| (major, minor)))
        .find(|&(major, minor)| admits_minor(major, minor))?;
    let oldest = PythonVersion { major, minor };
    if let Some(version) = supported
        .into_iter()
        .find(|v| admits_minor(v.major, v.minor))
    {
        let fit = if version == oldest {
            RequiresPythonFit::Oldest
        } else {
            RequiresPythonFit::OlderUnsupported(has_lower_bound.then_some(oldest))
        };
        return Some(RequiresPython { version, fit });
    }
    let version = if (major, minor) < (3, 11) {
        PythonVersion::PY311
    } else {
        PythonVersion::PY315
    };
    Some(RequiresPython {
        version,
        fit: RequiresPythonFit::Nearest,
    })
}

/// The version of this heki (`workspace.package.version`).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Whether `version` satisfies the PEP 440 specifier `spec` (`>=0.2.6, <0.3`), compared on release
/// segments; `None` when `spec` is not a specifier. Every clause is an operator and a release of
/// digits and dots (`==1.2.*` allowed): a pre-, post-, or development-release suffix or trailing
/// text is refused, since the comparison would silently drop it.
pub fn version_satisfies(spec: &str, version: &str) -> Option<bool> {
    let clauses = spec
        .split(',')
        .map(VersionClause::parse_release)
        .collect::<Option<Vec<_>>>()?;
    let release = VersionClause::parse(&format!("=={version}"))?.release;
    Some(clauses.iter().all(|c| c.admits(&release)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VersionOp {
    /// `===`: arbitrary equality, compared here as `==`.
    Eq,
    Ne,
    Ge,
    Gt,
    Le,
    Lt,
    /// `~=`.
    Compatible,
}

/// One clause of a version specifier, compared on release segments (pre-, post-, and
/// development-release suffixes do not move a release across a minor version).
#[derive(Debug)]
struct VersionClause {
    op: VersionOp,
    release: Vec<u32>,
    /// `== 3.11.*` / `!= 3.11.*`: a prefix match.
    wildcard: bool,
}

impl VersionClause {
    fn parse(clause: &str) -> Option<Self> {
        let clause = clause.trim();
        let (op, rest) = [
            ("===", VersionOp::Eq),
            ("~=", VersionOp::Compatible),
            ("==", VersionOp::Eq),
            ("!=", VersionOp::Ne),
            (">=", VersionOp::Ge),
            ("<=", VersionOp::Le),
            (">", VersionOp::Gt),
            ("<", VersionOp::Lt),
        ]
        .into_iter()
        .find_map(|(text, op)| clause.strip_prefix(text).map(|rest| (op, rest.trim())))?;
        let (version, wildcard) = match rest.strip_suffix(".*") {
            Some(v) => (v, true),
            None => (rest, false),
        };
        if wildcard && !matches!(op, VersionOp::Eq | VersionOp::Ne) {
            return None;
        }
        let digits = version
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .map_or(version, |end| &version[..end]);
        let release = digits
            .trim_end_matches('.')
            .split('.')
            .map(|part| part.parse().ok())
            .collect::<Option<Vec<u32>>>()?;
        let compatible_needs_two = op == VersionOp::Compatible && release.len() < 2;
        (!compatible_needs_two).then_some(Self {
            op,
            release,
            wildcard,
        })
    }

    /// A clause whose version is a release and nothing else (`>= 3.12`, `== 3.12.*`): `None` for
    /// a pre-, post-, development-release or local suffix and for a malformed release (`3.12.`),
    /// which `parse` would read as another release.
    fn parse_release(clause: &str) -> Option<Self> {
        let parsed = Self::parse(clause)?;
        let version = (clause.trim())
            .trim_start_matches(['=', '!', '~', '<', '>'])
            .trim();
        let release = version.strip_suffix(".*").unwrap_or(version);
        (release.split('.'))
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
            .then_some(parsed)
    }

    fn admits(&self, version: &[u32]) -> bool {
        let segment = |r: &[u32], i: usize| r.get(i).copied().unwrap_or(0);
        let compare = |r: &[u32]| {
            (0..version.len().max(r.len()))
                .map(|i| segment(version, i).cmp(&segment(r, i)))
                .find(|o| o.is_ne())
                .unwrap_or(std::cmp::Ordering::Equal)
        };
        let prefix = |r: &[u32]| (0..r.len()).all(|i| segment(version, i) == r[i]);
        let equal = if self.wildcard {
            prefix(&self.release)
        } else {
            compare(&self.release).is_eq()
        };
        match self.op {
            VersionOp::Eq => equal,
            VersionOp::Ne => !equal,
            VersionOp::Ge => compare(&self.release).is_ge(),
            VersionOp::Gt => compare(&self.release).is_gt(),
            VersionOp::Le => compare(&self.release).is_le(),
            VersionOp::Lt => compare(&self.release).is_lt(),
            VersionOp::Compatible => {
                compare(&self.release).is_ge() && prefix(&self.release[..self.release.len() - 1])
            }
        }
    }
}

/// The tables of other tools are kept as raw values, like [`ProjectSection`].
#[derive(Debug, Default, Deserialize)]
struct ToolSection {
    heki: Option<HekiConfig>,
    uv: Option<toml::Value>,
    hatch: Option<toml::Value>,
    pdm: Option<toml::Value>,
}

impl HekiConfig {
    /// The top-level keys of the configuration (`[tool.heki]` of a `pyproject.toml`).
    pub const KEYS: &'static [&'static str] = &[
        "target-version",
        "required-version",
        "exclude",
        "extend-exclude",
        "src",
        "baseline",
        "cache-dir",
        "lint",
        "write-owners",
        "read-owners",
        "call-owners",
        "readonly-returns",
        "invalidation",
        "effect-boundaries",
        "import-boundaries",
        "walk-mirrors",
        "write-owners-defaults",
        "read-owners-defaults",
        "call-owners-defaults",
        "readonly-returns-defaults",
        "invalidation-defaults",
        "effect-boundaries-defaults",
        "import-boundaries-defaults",
        "walk-mirrors-defaults",
        "imports",
        "library-types",
        "ecosystem",
        "lambda-parameters",
        "include",
        "groups",
    ];

    /// The keys of the contracts, each an array of tables (docs/configuration.md, "Contracts").
    pub const CONTRACT_KEYS: &'static [&'static str] = &[
        "write-owners",
        "read-owners",
        "call-owners",
        "effect-boundaries",
        "readonly-returns",
        "invalidation",
        "import-boundaries",
        "walk-mirrors",
    ];

    /// The keys that take one of a few words of each contract, by kind and name.
    fn contract_modes(&self) -> impl Iterator<Item = (&'static str, &str, Vec<modes::Mode<'_>>)> {
        fn of<'c, T: ContractTable>(
            kind: &'static str,
            tables: &'c [T],
        ) -> impl Iterator<Item = (&'static str, &'c str, Vec<modes::Mode<'c>>)> {
            tables.iter().map(move |t| (kind, t.name(), t.modes()))
        }
        (of("write-owners", &self.write_owners))
            .chain(of("read-owners", &self.read_owners))
            .chain(of("call-owners", &self.call_owners))
            .chain(of("effect-boundaries", &self.effect_boundaries))
            .chain(of("import-boundaries", &self.import_boundaries))
    }

    /// The `<kind>-defaults` tables of every file of the configuration, each read as a contract
    /// of its kind with its groups written out, in file order, and where they and their entries
    /// are written ([`Self::sources`]). A check of what the contracts write reads them as it
    /// reads the contracts, so a value no contract takes from its defaults table is checked
    /// too.
    pub fn defaults_tables(&self) -> HekiConfig {
        let Some((text, sources)) = self.sources.defaults() else {
            return Self::default();
        };
        // The text holds the tables the reader read and checked, groups written out, so it
        // reads back.
        Self {
            sources: sources.clone(),
            ..toml::from_str(text).unwrap_or_default()
        }
    }

    /// The `<kind>-defaults` tables of [`Self::defaults_tables`] as written, by kind: each with
    /// the keys it writes, also those written with the value a table without them holds
    /// (`deep = false`, `allowed-callers = []`).
    pub fn defaults_written(&self) -> toml::Table {
        (self.sources.defaults())
            .and_then(|(text, _)| toml::from_str(text).ok())
            .unwrap_or_default()
    }

    /// Load a configuration file ([`ConfigLayout`]) of the project rooted at `root`: the
    /// `[tool.heki]` table of a `pyproject.toml` (empty config when absent), the top-level keys of
    /// any other file.
    pub fn load_from_file(path: &Path, root: &Path) -> Result<Self, ConfigError> {
        let text = settings_files::read(path).map_err(|cause| ConfigError::Io {
            path: path.to_path_buf(),
            cause,
        })?;
        ConfigLayout::of(path).parse(path, &text, root)
    }

    /// The configuration of `path` with its `src` entries in their project-relative form
    /// ([`source_root`]).
    fn with_source_roots(mut self, path: &Path) -> Result<Self, ConfigError> {
        if let Some(entries) = &mut self.src {
            for entry in entries {
                *entry = source_root(entry).map_err(|reason| ConfigError::SourceRoot {
                    path: path.to_path_buf(),
                    entry: entry.clone(),
                    reason,
                })?;
            }
        }
        Ok(self)
    }

    /// Resolve `RuntimeProfile` from `target-version`, else the version
    /// `project.requires-python` selects, else Python 3.12.
    pub fn runtime_profile(&self) -> RuntimeProfile {
        let ver = self
            .target_version
            .as_deref()
            .and_then(PythonVersion::parse_tag)
            .or(self.requires_python.map(|r| r.version))
            .unwrap_or(PythonVersion::PY312);
        RuntimeProfile::from(ver)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ruff_and_tlinter_compatible_config() {
        let raw = r#"
[tool.heki]
target-version = "py315"
extend-exclude = ["generated"]
baseline = "heki-baseline.toml"

[tool.heki.lint]
select = ["EFF", "DATA", "MUT", "OPT"]
extend-select = ["EFF105"]
ignore = ["MUT101"]

[tool.heki.lint.severity]
MUT101 = "warning"

[tool.heki.lint.per-file-ignores]
"tests/**" = ["EFF101"]

[[tool.heki.write-owners]]
name = "generation-store"
targets = ["pkg.model.DataModel.fields"]
allowed-writers = ["pkg.parser.generation.*"]
forbidden-writers = ["pkg.render.*"]
message = "use Store.set_fields() instead"
fail = true
fresh-objects = "report"
unresolved = "report"
attribution = "lexical"

[[tool.heki.read-owners]]
name = "reference-children"
targets = ["Reference.children"]
allowed-readers = ["*GenerationIndex*"]
forbidden-readers = ["pkg.parser.*"]
message = "read children through GenerationIndex instead"
unresolved = "report"
attribution = "call-graph"
own-receiver = "allow"
allowed-protocols = ["*Host"]

[[tool.heki.call-owners]]
name = "reference-mutators"
targets = ["DataType.replace_reference", "FinalFacts"]
allowed-callers = ["pkg.parser.generation.*"]
forbidden-callers = ["pkg.parser.*"]
message = "use a GenerationStore operation instead"
unresolved = "ignore"
subclasses = false
references = "calls-and-bases"
attribution = "lexical"
own-receiver = "report"
targets-call-each-other = "report"

[[tool.heki.readonly-returns]]
name = "shared-schema"
producers = ["pkg.parser.SchemaGraphBuilder.schema"]
deep = true

[[tool.heki.invalidation]]
name = "graph-index"
targets = ["DataType.data_types"]
invalidators = ["GenerationStore.note_changed_models"]
allowed-writers = ["pkg.parser.generation.*"]
message = "announce the change to the store"

[[tool.heki.effect-boundaries]]
name = "pure-render"
scopes = ["*.render"]
exclude = ["pkg.legacy"]
forbid = ["blocking", "import-probes"]
forbid-writes = ["DataModel.*"]
forbid-reads = ["DataType.*"]
forbid-calls = ["FinalFacts"]
allow-writes = ["DataModel.base_classes"]
allow-reads = ["DataType.is_optional"]
allow-calls = ["pkg.logging.*"]
message = "render must not mutate model state"
fresh-objects = "allow"
references = "calls"
"#;
        let wrapper: PyProjectWrapper = toml::from_str(raw).unwrap();
        let cfg = wrapper.tool.heki.unwrap();
        assert!(cfg.runtime_profile().pep810_lazy_imports);
        assert_eq!(cfg.lint.severity.get("MUT101"), Some(&Severity::Warning));
        assert_eq!(cfg.write_owners.len(), 1);
        assert_eq!(cfg.write_owners[0].forbidden_writers, ["pkg.render.*"]);
        assert_eq!(cfg.write_owners[0].fresh_objects.as_deref(), Some("report"));
        assert_eq!(cfg.write_owners[0].unresolved.as_deref(), Some("report"));
        assert_eq!(cfg.write_owners[0].attribution.as_deref(), Some("lexical"));
        assert_eq!(
            cfg.write_owners[0].message.as_deref(),
            Some("use Store.set_fields() instead")
        );
        assert_eq!(cfg.write_owners[0].fail, Some(true));
        assert_eq!(
            cfg.read_owners[0],
            ReadOwnerRule {
                name: "reference-children".into(),
                targets: vec!["Reference.children".into()],
                allowed_readers: vec!["*GenerationIndex*".into()],
                guarded_by: None,
                forbidden_readers: vec!["pkg.parser.*".into()],
                message: Some("read children through GenerationIndex instead".into()),
                unresolved: Some("report".into()),
                attribution: Some("call-graph".into()),
                own_receiver: Some("allow".into()),
                allowed_protocols: vec!["*Host".into()],
                ..Default::default()
            }
        );
        assert_eq!(
            cfg.call_owners[0],
            CallOwnerRule {
                name: "reference-mutators".into(),
                targets: vec!["DataType.replace_reference".into(), "FinalFacts".into()],
                allowed_callers: vec!["pkg.parser.generation.*".into()],
                forbidden_callers: vec!["pkg.parser.*".into()],
                message: Some("use a GenerationStore operation instead".into()),
                unresolved: Some("ignore".into()),
                subclasses: Some(false),
                references: Some("calls-and-bases".into()),
                attribution: Some("lexical".into()),
                own_receiver: Some("report".into()),
                targets_call_each_other: Some("report".into()),
                allowed_protocols: Vec::new(),
                ..Default::default()
            }
        );
        assert_eq!(
            cfg.effect_boundaries[0],
            EffectBoundaryRule {
                name: "pure-render".into(),
                scopes: vec!["*.render".into()],
                exclude: vec!["pkg.legacy".into()],
                forbid: vec!["blocking".into(), "import-probes".into()],
                forbid_writes: vec!["DataModel.*".into()],
                forbid_reads: vec!["DataType.*".into()],
                forbid_calls: vec!["FinalFacts".into()],
                allow_writes: vec!["DataModel.base_classes".into()],
                allow_reads: vec!["DataType.is_optional".into()],
                allow_calls: vec!["pkg.logging.*".into()],
                message: Some("render must not mutate model state".into()),
                fresh_objects: Some("allow".into()),
                references: Some("calls".into()),
                unresolved: None,
                ..Default::default()
            }
        );
        assert!(cfg.readonly_returns[0].deep);
        assert_eq!(
            cfg.invalidation[0],
            InvalidationRule {
                name: "graph-index".into(),
                targets: vec!["DataType.data_types".into()],
                invalidators: vec!["GenerationStore.note_changed_models".into()],
                allowed_writers: vec!["pkg.parser.generation.*".into()],
                message: Some("announce the change to the store".into()),
                ..Default::default()
            }
        );
        assert!(cfg.ecosystem.is_empty());
        assert_eq!(cfg.lint.relax_async_in_tests, None);
    }

    #[test]
    fn requires_python_selects_the_oldest_admitted_supported_version() {
        let v = |minor| Some(PythonVersion { major: 3, minor });
        for (spec, expected) in [
            (">=3.11", v(11)),
            (">= 3.11.2, <4", v(11)),
            (">3.11", v(11)),
            (">3.11.20", v(11)),
            ("==3.11.*", v(11)),
            ("==3.11.5", v(11)),
            ("===3.13.1", v(13)),
            (">=3.8", v(11)),
            (">=3", v(11)),
            ("~=3.12", v(12)),
            ("~=3.12.4", v(12)),
            (">=3.11, !=3.11.*", v(12)),
            (">=3.11,!=3.11.*,!=3.12.*", v(13)),
            (">=3.12.0rc1", v(12)),
            ("!=3.12.*", v(11)),
            ("<3.12", v(11)),
            ("<=3.11.0", v(11)),
            (">=3.9, <3.11", v(11)),
            ("<3.11", v(11)),
            (">=3.16", v(15)),
            (">=4", v(15)),
            // No lower bound and the default admitted: the default.
            ("<3.14", None),
            ("<4", None),
            ("!=3.11.*", None),
            // Nothing admitted, or not a specifier.
            (">=3.12, <3.12", None),
            (">=3.11.4, <3.11.2", None),
            (">=three", None),
            (">=3.*", None),
            ("~=3", None),
            ("3.11", None),
        ] {
            assert_eq!(
                requires_python_lower_bound(spec).map(|r| r.version),
                expected,
                "{spec:?}"
            );
        }
    }

    #[test]
    fn requires_python_says_how_the_selected_version_fits() {
        let v = |minor| PythonVersion { major: 3, minor };
        for (spec, expected) in [
            (">=3.11", RequiresPythonFit::Oldest),
            (">=3.11, !=3.11.*", RequiresPythonFit::Oldest),
            (">=3.10", RequiresPythonFit::OlderUnsupported(Some(v(10)))),
            (">3.9.5", RequiresPythonFit::OlderUnsupported(Some(v(9)))),
            (
                ">=3.10, !=3.11.*",
                RequiresPythonFit::OlderUnsupported(Some(v(10))),
            ),
            ("<3.12", RequiresPythonFit::OlderUnsupported(None)),
            (">=3.9, <3.11", RequiresPythonFit::Nearest),
            (">=3.16", RequiresPythonFit::Nearest),
        ] {
            assert_eq!(
                requires_python_lower_bound(spec).map(|r| r.fit),
                Some(expected),
                "{spec:?}"
            );
        }
    }

    #[test]
    fn load_from_file_reads_pyproject_and_heki_toml() {
        let dir = std::env::temp_dir().join(format!("heki_env_cfg_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let py = dir.join("pyproject.toml");
        std::fs::write(&py, "[tool.heki.lint]\nrelax-async-in-tests = false\n").unwrap();
        let cfg = HekiConfig::load_from_file(&py, &dir).unwrap();
        assert_eq!(cfg.lint.relax_async_in_tests, Some(false));
        let heki = dir.join("custom.toml");
        std::fs::write(&heki, "target-version = \"py313\"\n").unwrap();
        assert_eq!(
            HekiConfig::load_from_file(&heki, &dir)
                .unwrap()
                .target_version
                .as_deref(),
            Some("py313")
        );
        std::fs::write(&heki, "target-version = [\n").unwrap();
        assert!(matches!(
            HekiConfig::load_from_file(&heki, &dir),
            Err(ConfigError::Syntax { .. })
        ));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn parses_ecosystem_overrides_kebab_case() {
        let raw = r#"
[tool.heki]
target-version = "py312"

[[tool.heki.ecosystem]]
symbol = "mypkg.http.fetch"
effects = ["blocking_net", "unpooled_client_alloc"]

[[tool.heki.ecosystem]]
symbol = "mypkg.workers.in_thread"
async-safe = true
offloads-blocking-arg = 0

[[tool.heki.ecosystem]]
symbol = "mypkg.log.trace"
excluded = true

[[tool.heki.ecosystem]]
symbol = "mypkg.model.Model.clone"
copy-sanitizer = true

[[tool.heki.ecosystem]]
symbol = "mypkg.model.Model.detach"
copy-sanitizer = "deep"

[[tool.heki.ecosystem]]
symbol = "mypkg.db.open"
return-type = "sqlite3.Connection"

[[tool.heki.ecosystem]]
symbol = "mypkg.db.Store.transaction"
effects = []
sync-lock-or-tx = true

[[tool.heki.ecosystem]]
symbol = "mypkg.sync.Mutex"
non-reentrant-lock = true

[[tool.heki.ecosystem]]
symbol = "mypkg.wire.Channel.recv"
one-at-a-time = "always"

[[tool.heki.ecosystem]]
symbol = "mypkg.out.dump"
writes-in-order = { arg = 0, param = "data", sorted-by = "sort_keys" }

[[tool.heki.ecosystem]]
symbol = "mypkg.tasks.Session"
task-scope = true

[[tool.heki.ecosystem]]
symbol = "mypkg.web.Provide"
wraps-generator = { arg = 0, param = "dependency" }

[[tool.heki.ecosystem]]
symbol = "mypkg.trace.span"
context-token = true

[[tool.heki.ecosystem]]
symbol = "mypkg.trace.activate"
context-token = { reset = "mypkg.trace.deactivate" }

[[tool.heki.ecosystem]]
symbol = "mypkg.trace.Tracer.span"
context-token = false

[[tool.heki.ecosystem]]
symbol = "mypkg.kinds.Schema.default"
data-value = "json"

[[tool.heki.ecosystem]]
symbol = "json.loads"
data-value = false

[[tool.heki.ecosystem]]
symbol = "mypkg.kinds.key"
data-key = true
"#;
        let wrapper: PyProjectWrapper = toml::from_str(raw).unwrap();
        let cfg = wrapper.tool.heki.unwrap();
        assert_eq!(
            cfg.ecosystem,
            vec![
                EcosystemOverride {
                    symbol: "mypkg.http.fetch".into(),
                    effects: Some(vec!["blocking_net".into(), "unpooled_client_alloc".into()]),
                    ..EcosystemOverride::default()
                },
                EcosystemOverride {
                    symbol: "mypkg.workers.in_thread".into(),
                    async_safe: Some(true),
                    offloads_blocking_arg: Some(0),
                    ..EcosystemOverride::default()
                },
                EcosystemOverride {
                    symbol: "mypkg.log.trace".into(),
                    excluded: Some(true),
                    ..EcosystemOverride::default()
                },
                EcosystemOverride {
                    symbol: "mypkg.model.Model.clone".into(),
                    copy_sanitizer: Some(CopySanitizerSetting::Flag(true)),
                    ..EcosystemOverride::default()
                },
                EcosystemOverride {
                    symbol: "mypkg.model.Model.detach".into(),
                    copy_sanitizer: Some(CopySanitizerSetting::Depth("deep".into())),
                    ..EcosystemOverride::default()
                },
                EcosystemOverride {
                    symbol: "mypkg.db.open".into(),
                    return_type: Some("sqlite3.Connection".into()),
                    ..EcosystemOverride::default()
                },
                EcosystemOverride {
                    symbol: "mypkg.db.Store.transaction".into(),
                    effects: Some(Vec::new()),
                    sync_lock_or_tx: Some(true),
                    ..EcosystemOverride::default()
                },
                EcosystemOverride {
                    symbol: "mypkg.sync.Mutex".into(),
                    non_reentrant_lock: Some(true),
                    ..EcosystemOverride::default()
                },
                EcosystemOverride {
                    symbol: "mypkg.wire.Channel.recv".into(),
                    one_at_a_time: Some("always".into()),
                    ..EcosystemOverride::default()
                },
                EcosystemOverride {
                    symbol: "mypkg.out.dump".into(),
                    writes_in_order: Some(OrderedOutputSetting {
                        arg: Some(0),
                        param: Some("data".into()),
                        sorted_by: Some("sort_keys".into()),
                        sorted_by_default: false,
                    }),
                    ..EcosystemOverride::default()
                },
                EcosystemOverride {
                    symbol: "mypkg.tasks.Session".into(),
                    task_scope: Some(true),
                    ..EcosystemOverride::default()
                },
                EcosystemOverride {
                    symbol: "mypkg.web.Provide".into(),
                    wraps_generator: Some(ArgSlotSetting {
                        arg: Some(0),
                        param: Some("dependency".into()),
                    }),
                    ..EcosystemOverride::default()
                },
                EcosystemOverride {
                    symbol: "mypkg.trace.span".into(),
                    context_token: Some(ContextTokenSetting::Flag(true)),
                    ..EcosystemOverride::default()
                },
                EcosystemOverride {
                    symbol: "mypkg.trace.activate".into(),
                    context_token: Some(ContextTokenSetting::Reset(ContextTokenReset {
                        reset: "mypkg.trace.deactivate".into(),
                    })),
                    ..EcosystemOverride::default()
                },
                EcosystemOverride {
                    symbol: "mypkg.trace.Tracer.span".into(),
                    context_token: Some(ContextTokenSetting::Flag(false)),
                    ..EcosystemOverride::default()
                },
                EcosystemOverride {
                    symbol: "mypkg.kinds.Schema.default".into(),
                    data_value: Some(DataValueSetting::Kind("json".into())),
                    ..EcosystemOverride::default()
                },
                EcosystemOverride {
                    symbol: "json.loads".into(),
                    data_value: Some(DataValueSetting::Flag(false)),
                    ..EcosystemOverride::default()
                },
                EcosystemOverride {
                    symbol: "mypkg.kinds.key".into(),
                    data_key: Some(true),
                    ..EcosystemOverride::default()
                },
            ]
        );
    }

    /// `HekiConfig::KEYS` names every setting (the literal lists every field).
    #[test]
    fn keys_name_every_setting() {
        let all = HekiConfig {
            target_version: Some(String::new()),
            required_version: Some(String::new()),
            cache_dir: Some(PathBuf::new()),
            exclude: Some(Vec::new()),
            extend_exclude: Vec::new(),
            src: Some(Vec::new()),
            src_places: Vec::new(),
            baseline: Some(PathBuf::new()),
            lint: LintConfig::default(),
            write_owners: Vec::new(),
            read_owners: Vec::new(),
            call_owners: Vec::new(),
            readonly_returns: Vec::new(),
            invalidation: Vec::new(),
            effect_boundaries: Vec::new(),
            import_boundaries: Vec::new(),
            walk_mirrors: Vec::new(),
            write_owners_defaults: Some(WriteOwnerRule::default()),
            read_owners_defaults: Some(ReadOwnerRule::default()),
            call_owners_defaults: Some(CallOwnerRule::default()),
            readonly_returns_defaults: Some(ReadOnlyReturnRule::default()),
            invalidation_defaults: Some(InvalidationRule::default()),
            effect_boundaries_defaults: Some(EffectBoundaryRule::default()),
            import_boundaries_defaults: Some(ImportBoundaryRule::default()),
            walk_mirrors_defaults: Some(WalkMirrorRule::default()),
            imports: ImportsConfig::default(),
            library_types: environment::LibraryTypesConfig {
                python: Some(PathBuf::from(".venv")),
                discover_python: true,
            },
            ecosystem: Vec::new(),
            lambda_parameters: Vec::new(),
            include: Vec::new(),
            groups: BTreeMap::new(),
            sources: ConfigSources::default(),
            derived_names: BTreeSet::new(),
            requires_python: None,
            project_name: None,
            workspaces: Vec::new(),
            declared: None,
            build: None,
            test_files: TestFiles::default(),
            configured: true,
        };
        let table = toml::Table::try_from(&all).unwrap();
        let mut keys: Vec<&str> = table.keys().map(String::as_str).collect();
        let mut expected = HekiConfig::KEYS.to_vec();
        keys.sort_unstable();
        expected.sort_unstable();
        assert_eq!(keys, expected);
    }

    #[test]
    fn parses_ecosystem_overrides_from_heki_toml() {
        let raw = r#"
[[ecosystem]]
symbol = "mypkg.db.run_query"
effects = ["blocking_db", "db_query"]
"#;
        let cfg: HekiConfig = toml::from_str(raw).unwrap();
        assert_eq!(cfg.ecosystem.len(), 1);
        assert_eq!(cfg.ecosystem[0].symbol, "mypkg.db.run_query");
        assert_eq!(
            cfg.ecosystem[0].effects,
            Some(vec!["blocking_db".into(), "db_query".into()])
        );
        assert_eq!(cfg.ecosystem[0].async_safe, None);
        assert_eq!(cfg.ecosystem[0].offloads_blocking_arg, None);
    }
}
