//! What a command says when it cannot do what it was asked (a configuration it cannot read, a
//! rule it does not know, a path that does not exist): the message, where the cause is, what to
//! do about it, the page of the documentation that explains it, and the names it might have
//! meant. The command line prints it in the layout of a report, `--output-format json` as an
//! object, and the language server in its log, so all of them say the same thing.

use crate::{ConfigLayout, HekiConfig};
use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Serialize, Serializer};
use std::borrow::Cow;
use std::ops::Range;
use std::path::{Path, PathBuf};

/// The documentation site (`site_url` in `zensical.toml`).
pub const SITE: &str = "https://heki.koxudaxi.dev/";

/// What each release changed, on the default branch (the binary also prints its own release's
/// section with `heki version --changelog`).
pub const CHANGELOG: &str = "https://github.com/koxudaxi/heki/blob/main/CHANGELOG.md";

/// Where heki's bugs are reported.
pub const ISSUES: &str = "https://github.com/koxudaxi/heki/issues";

macro_rules! docs_pages {
    ($($variant:ident => $path:literal,)*) => {
        /// A page of the documentation, or a section of one, that heki's output points to.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum Docs {
            $($variant,)*
        }

        impl Docs {
            /// Every page and section the output can point to.
            pub const ALL: &'static [Self] = &[$(Self::$variant,)*];

            /// The page below the site root, with the anchor of its section.
            pub const fn path(self) -> &'static str {
                match self {
                    $(Self::$variant => $path,)*
                }
            }
        }
    };
}

docs_pages! {
    Home => "",
    GettingStarted => "getting-started/",
    Configuration => "configuration/",
    CodingAgents => "coding-agents/",
    AgentSkill => "coding-agents/#agent-skill-experimental",
    InstallSkill => "coding-agents/#install-the-skill",
    StopHook => "coding-agents/#a-stop-hook-for-claude-code",
    LlmsTxt => "llms.txt",
    ConfigFiles => "configuration/#where-heki-finds-the-configuration",
    ConfigTables => "configuration/#which-tables-hold-the-settings",
    SourceRoots => "configuration/#module-names-follow-the-source-roots",
    TopLevel => "configuration/#top-level-settings",
    TargetVersion => "configuration/#the-default-target-version",
    RequiredVersion => "configuration/#requiring-a-heki-version",
    CheckedFiles => "configuration/#which-files-are-checked",
    Lint => "configuration/#rule-selection-toolhekilint",
    InlineSuppressions => "configuration/#denying-inline-suppressions",
    Contracts => "configuration/#contracts",
    MigratingContracts => "contracts/migrating/#removed-forms-and-keys",
    ContractNames => "contracts/#naming-a-contract",
    SegmentNames => "contracts/advanced/#one-contract-for-each-package",
    WriteOwners => "configuration/#write-owners",
    ReadOwners => "configuration/#read-owners",
    CallOwners => "configuration/#call-owners",
    EffectBoundaries => "configuration/#effect-boundaries",
    ReadonlyReturns => "configuration/#readonly-returns",
    Invalidation => "configuration/#invalidation",
    ImportBoundaries => "configuration/#import-boundaries",
    WalkMirrors => "configuration/#walk-mirrors",
    Groups => "configuration/#named-groups",
    AllowanceReasons => "configuration/#reasons-for-allowances",
    Include => "configuration/#several-configuration-files",
    Imports => "configuration/#imports-toolhekiimports",
    LibraryTypes => "configuration/#library-types-toolhekilibrary-types",
    Ecosystem => "configuration/#ecosystem-knowledge-toolhekiecosystem",
    LambdaParameters => "contracts/effects/#types-of-the-lambdas-parameters",
    Rules => "rules/",
    DeclareWalls => "adoption/#a-layered-application",
    Baselines => "adoption/#ratchet-baselines",
    BaselineReasons => "adoption/#reasons-for-entries",
    Snapshots => "adoption/#effect-snapshots-mut103",
    Fixes => "fixes/#how-fix-applies-fixes",
    CliCheck => "cli-reference/#heki-check",
    CliServer => "cli-reference/#heki-server",
    CliRule => "cli-reference/#heki-rule",
    CliSnapshot => "cli-reference/#heki-snapshot",
    CliAssumptions => "cli-reference/#heki-assumptions",
    CliInspect => "cli-reference/#heki-inspect",
    CliRecommend => "cli-reference/#heki-recommend",
    CliInit => "cli-reference/#heki-init",
    CliSkillInstall => "cli-reference/#heki-skill-install",
    CliVersion => "cli-reference/#heki-version",
    Inspect => "coding-agents/#what-a-function-does-heki-inspect-experimental",
    InspectProject => "coding-agents/#facts-of-every-function-for-project-tests-experimental",
    InspectWalk => "contracts/walk-mirrors/#listing-the-places-heki-inspect-walk",
    Init => "getting-started/#set-up-a-repository-heki-init",
}

impl Docs {
    pub fn url(self) -> String {
        format!("{SITE}{}", self.path())
    }

    /// The section of the configuration page that describes the table `table` (`lint`,
    /// `write-owners`; empty for the top level).
    pub fn of_table(table: &str) -> Self {
        if table.starts_with("lint.inline-suppressions") {
            return Self::InlineSuppressions;
        }
        let table = table.split('.').next().unwrap_or_default();
        // A defaults table is described with its contract.
        match table.strip_suffix(crate::defaults::SUFFIX).unwrap_or(table) {
            "lint" => Self::Lint,
            "write-owners" => Self::WriteOwners,
            "read-owners" => Self::ReadOwners,
            "call-owners" => Self::CallOwners,
            "effect-boundaries" => Self::EffectBoundaries,
            "readonly-returns" => Self::ReadonlyReturns,
            "invalidation" => Self::Invalidation,
            "import-boundaries" => Self::ImportBoundaries,
            "walk-mirrors" => Self::WalkMirrors,
            "imports" => Self::Imports,
            "library-types" => Self::LibraryTypes,
            "ecosystem" => Self::Ecosystem,
            "lambda-parameters" => Self::LambdaParameters,
            "groups" => Self::Groups,
            "include" => Self::Include,
            _ => Self::TopLevel,
        }
    }

    /// The section that describes the key `key` of the table `table`: a top-level key with a
    /// section of its own has it.
    pub fn of_key(table: &str, key: &str) -> Self {
        match (table, key) {
            ("", "target-version") => Self::TargetVersion,
            ("", "exclude" | "extend-exclude") => Self::CheckedFiles,
            ("", "required-version") => Self::RequiredVersion,
            ("", "src") => Self::SourceRoots,
            ("", "baseline") => Self::Baselines,
            ("", table) => Self::of_table(table),
            ("lint", "inline-suppressions") => Self::InlineSuppressions,
            (table, _) => Self::of_table(table),
        }
    }
}

impl Serialize for Docs {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.url())
    }
}

/// The URL of one of the pages and sections of [`Docs::ALL`].
impl JsonSchema for Docs {
    fn schema_name() -> Cow<'static, str> {
        "Docs".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        let urls: Vec<String> = Self::ALL.iter().map(|d| d.url()).collect();
        json_schema!({
            "description": "The page of the documentation, or the section of one, that explains it.",
            "type": "string",
            "enum": urls,
        })
    }
}

/// The name of the report of a file that does not parse or decode, which is of no rule: the
/// name Ruff and ty give a syntax error. A Python file that is not text in its encoding is a
/// syntax error to Python too.
pub const INVALID_SYNTAX: &str = "invalid-syntax";

/// The settings that ask for the reports on suppression comments. Such a report is of no rule
/// and takes its setting as its name.
pub mod suppression_settings {
    pub const REPORT_UNUSED: &str = "report-unused-suppressions";
    pub const REQUIRE_CODES: &str = "require-suppression-codes";
    pub const INLINE: &str = "inline-suppressions";
}

/// The page of the rule named `slug`. A report of no rule has the section that describes it
/// instead: for [`INVALID_SYNTAX`], the section on the files heki checks, which says how to leave
/// a file out, and for the name of a setting of [`suppression_settings`], the section that lists
/// the setting.
pub fn rule_page(slug: &str) -> String {
    use suppression_settings::{INLINE, REPORT_UNUSED, REQUIRE_CODES};
    match slug {
        INVALID_SYNTAX => Docs::CheckedFiles.url(),
        REPORT_UNUSED | REQUIRE_CODES | INLINE => Docs::Lint.url(),
        _ => format!("{SITE}rules/{slug}/"),
    }
}

/// A file, and a position in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Location {
    pub path: PathBuf,
    /// The 1-based line and byte column, when the cause is at one.
    pub position: Option<(u32, u32)>,
}

/// `path`, and `line` and `column` when there is a position.
impl JsonSchema for Location {
    fn schema_name() -> Cow<'static, str> {
        "Location".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "title": Self::schema_name(),
            "description": "A file, and a position in it.",
            "type": "object",
            "properties": {
                "path": {
                    "description": "The file, as `heki check` prints paths.",
                    "type": "string",
                },
                "line": {
                    "description": "The 1-based line, when the cause is at a position.",
                    "type": "integer",
                    "minimum": 0,
                    "format": "uint32",
                },
                "column": {
                    "description": "The 1-based byte column; written with `line`.",
                    "type": "integer",
                    "minimum": 0,
                    "format": "uint32",
                },
            },
            "required": ["path"],
            "additionalProperties": false,
        })
    }
}

impl Serialize for Location {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap as _;
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("path", &self.path.to_string_lossy())?;
        if let Some((line, column)) = self.position {
            map.serialize_entry("line", &line)?;
            map.serialize_entry("column", &column)?;
        }
        map.end()
    }
}

pub use crate::fold::TablePlaces;

/// A value of the configuration, found again in the configuration file to show where it is:
/// the first `value` (an entry of an array, or the whole value) of the key `key` in the table
/// `table` (`lint`, `write-owners`; empty for the top level), in the entry named `entry` of an
/// array of tables (a table without a name is named ``). `None` matches any key or value.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Setting {
    pub table: String,
    pub entry: Option<String>,
    pub key: Option<String>,
    pub value: Option<String>,
}

impl Setting {
    /// A `table.key` context, as contract errors name the key they read.
    pub fn of_context(context: &str, value: Option<&str>) -> Self {
        let (table, key) = context.split_once('.').unwrap_or((context, ""));
        Self {
            table: table.to_owned(),
            entry: None,
            key: (!key.is_empty()).then(|| key.to_owned()),
            value: value.map(str::to_owned),
        }
    }

    /// A target setting from either a `table.key` context or a contract section whose target key
    /// is `targets`.
    pub fn of_target(section: &str, value: &str) -> Self {
        let (table, key) = section.split_once('.').unwrap_or((section, "targets"));
        Self {
            table: table.to_owned(),
            entry: None,
            key: Some(key.to_owned()),
            value: Some(value.to_owned()),
        }
    }
}

/// What a command could not do, and how to fix it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, JsonSchema, thiserror::Error)]
#[error("{message}")]
#[schemars(deny_unknown_fields)]
pub struct Problem {
    /// What went wrong.
    pub message: String,
    /// Where the cause is, when it is in a file: `path`, and `line` and `column` when it is at
    /// a position.
    #[serde(flatten)]
    pub location: Option<Location>,
    /// What to do about it, one step per line.
    pub help: Vec<String>,
    /// The page of the documentation that explains it.
    pub docs: Option<Docs>,
    /// The names it might have meant, the closest first.
    pub candidates: Vec<String>,
    /// Every entry of the configuration it is about, when the help names only the first ones.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub entries: Vec<RemovedEntry>,
    /// The value of the configuration it is about, until [`Problem::locate`] finds it.
    #[serde(skip)]
    #[schemars(skip)]
    pub setting: Option<Setting>,
    /// Restrict [`Problem::locate`] to direct string values or a specific nested dotted field.
    #[serde(skip)]
    #[schemars(skip)]
    value_path: Option<ValuePath>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ValuePath {
    DirectOnly,
    ExcludeOnly,
    Selector {
        field: String,
        path: PathBuf,
        line: u32,
        column: u32,
    },
}

impl Problem {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            ..Self::default()
        }
    }

    pub fn help(mut self, help: impl Into<String>) -> Self {
        self.help.push(help.into());
        self
    }

    pub fn docs(mut self, docs: Docs) -> Self {
        self.docs = Some(docs);
        self
    }

    /// The candidates, with a help line offering the first ones.
    pub fn did_you_mean(mut self, candidates: Vec<String>) -> Self {
        if let Some(line) = did_you_mean(&candidates) {
            self.help.insert(0, line);
        }
        self.candidates = candidates;
        self
    }

    /// `word`, which is none of `names`: the names that look like it, else all of them.
    pub fn one_of<S: AsRef<str>>(self, word: &str, names: &[S]) -> Self {
        let near = nearest(word, names.iter().map(AsRef::as_ref));
        if near.is_empty() {
            let listed: Vec<String> = names.iter().map(|n| format!("`{}`", n.as_ref())).collect();
            let mut problem = self.help(format!("expected one of {}", listed.join(", ")));
            problem.candidates = names.iter().map(|n| n.as_ref().to_owned()).collect();
            problem
        } else {
            self.did_you_mean(near.into_iter().map(str::to_owned).collect())
        }
    }

    pub fn at(mut self, path: &Path, line: u32, column: u32) -> Self {
        self.location = Some(Location {
            path: path.to_path_buf(),
            position: Some((line, column)),
        });
        self
    }

    /// The cause is the file at `path` as a whole.
    pub fn at_file(mut self, path: &Path) -> Self {
        self.location = Some(Location {
            path: path.to_path_buf(),
            position: None,
        });
        self
    }

    pub fn setting(mut self, setting: Setting) -> Self {
        self.setting = Some(setting);
        self
    }

    /// Restrict [`Problem::locate`] to direct string values when `only` is true.
    pub fn direct_only(mut self, only: bool) -> Self {
        self.value_path = only.then_some(ValuePath::DirectOnly);
        self
    }

    /// Restrict [`Problem::locate`] to direct string values and nested `exclude` entries.
    pub fn exclude_only(mut self) -> Self {
        self.value_path = Some(ValuePath::ExcludeOnly);
        self
    }

    /// Resolve [`Problem::locate`] inside the selector table at `(path, line, column)` along
    /// dotted `field`, expanding groups in TOML order before falling back to any other lookup.
    pub fn selector_origin(mut self, path: &Path, line: u32, column: u32, field: &str) -> Self {
        self.value_path = Some(ValuePath::Selector {
            field: field.to_owned(),
            path: path.to_path_buf(),
            line,
            column,
        });
        self
    }

    /// The location of its configuration value: where `config_file`, the file the run read its
    /// configuration from, or a file its `include` lists writes it, else the group a list took
    /// it from.
    pub fn locate(self, config_file: Option<&Path>) -> Self {
        let wanted = self.setting.as_ref().filter(|_| self.location.is_none());
        if let Some(ValuePath::Selector {
            ref field,
            ref path,
            line,
            column,
        }) = self.value_path
            && let Some(main) = config_file
            && let Some(value) = wanted.and_then(|s| s.value.as_deref())
            && let Some((found_path, found_line, found_col)) =
                resolve_selector_origin(main, path, line, column, field, value)
        {
            return self.at(&found_path, found_line, found_col);
        }
        let found = wanted
            .zip(config_file)
            .and_then(|(setting, main)| find_setting_with(main, setting, self.value_path.as_ref()));
        match found {
            Some((path, (line, column))) => self.at(&path, line, column),
            None => self,
        }
    }
}

fn resolve_selector_origin(
    main: &Path,
    path: &Path,
    line: u32,
    column: u32,
    field: &str,
    value: &str,
) -> Option<(PathBuf, u32, u32)> {
    let mut wanted = std::collections::HashMap::new();
    wanted.insert(path.to_path_buf(), vec![(line, column)]);
    let wanted_values: std::collections::HashSet<&str> = [value].into_iter().collect();
    let root = main.parent().unwrap_or(main);
    let places = TablePlaces::open(main, root, &wanted, &wanted_values)?;
    let first = places.resolve(path, line, column, field, value).first()?;
    Some((first.path.clone(), first.place.line, first.column))
}

/// Where `main`, a configuration file, or a file its `include` lists writes `setting`, else the
/// group a list took it from: the file, and the line and column.
pub fn find_setting(main: &Path, setting: &Setting) -> Option<(PathBuf, (u32, u32))> {
    find_setting_with(main, setting, None)
}

fn find_setting_with(
    main: &Path,
    setting: &Setting,
    value_path: Option<&ValuePath>,
) -> Option<(PathBuf, (u32, u32))> {
    (find_settings_with(main, setting, value_path)
        .into_iter()
        .next())
    .or_else(|| crate::fold::group_origin(main, setting))
}

/// Every place `main` and the files its `include` lists write `setting`, in their order: one for
/// each table that writes it. A contract without `name` is named by its subject
/// ([`crate::HekiConfig::derived_names`]), which no table writes, so an entry name that no table
/// has is looked for in the tables without one.
pub fn find_settings(main: &Path, setting: &Setting) -> Vec<(PathBuf, (u32, u32))> {
    find_settings_with(main, setting, None)
}

fn find_settings_with(
    main: &Path,
    setting: &Setting,
    value_path: Option<&ValuePath>,
) -> Vec<(PathBuf, (u32, u32))> {
    let Some(entry) = setting.entry.as_deref().filter(|e| !e.is_empty()) else {
        return settings_in_files(
            main,
            setting,
            EntryMatch::of(setting.entry.as_deref()),
            value_path,
        );
    };
    let table = Setting {
        key: None,
        value: None,
        ..setting.clone()
    };
    if !settings_in_files(main, &table, EntryMatch::Exact(entry), value_path).is_empty() {
        return settings_in_files(main, setting, EntryMatch::Exact(entry), value_path);
    }
    let derived = EntryMatch::Derived(entry);
    if !settings_in_files(main, &table, derived, value_path).is_empty() {
        return settings_in_files(main, setting, derived, value_path);
    }
    settings_in_files(main, setting, EntryMatch::Unnamed, value_path)
}

/// [`find_settings`] of the tables named as `setting` says, searching every file's explicit
/// tables before falling back to defaults tables. For `lint.inline-suppressions.allow.scopes`,
/// nested lookups descend only into `exclude`.
fn settings_in_files(
    main: &Path,
    setting: &Setting,
    entry: EntryMatch<'_>,
    value_path: Option<&ValuePath>,
) -> Vec<(PathBuf, (u32, u32))> {
    let included = crate::included_files(main);
    let docs: Vec<(
        PathBuf,
        String,
        ConfigLayout,
        Option<toml_edit::Document<String>>,
    )> = std::iter::once((main.to_path_buf(), ConfigLayout::of(main)))
        .chain(included.into_iter().map(|p| (p, ConfigLayout::TopLevel)))
        .map(|(path, layout)| {
            let text = crate::settings_files::read(&path).unwrap_or_default();
            let doc = toml_edit::Document::parse(text.clone()).ok();
            (path, text, layout, doc)
        })
        .collect();
    let main_root = docs.first().and_then(|(_, _, layout, doc)| {
        doc.as_ref()
            .and_then(|d| settings_root(d.as_table(), *layout))
    });
    type Locator = fn(
        &toml_edit::Table,
        ConfigLayout,
        Option<&dyn toml_edit::TableLike>,
        &Setting,
        EntryMatch<'_>,
        Option<&ValuePath>,
    ) -> Vec<Range<usize>>;
    let collect = |locate: Locator| {
        docs.iter()
            .flat_map(|(path, text, layout, doc)| {
                doc.as_ref().map_or_else(Vec::new, |doc| {
                    (locate(
                        doc.as_table(),
                        *layout,
                        main_root,
                        setting,
                        entry,
                        value_path,
                    )
                    .into_iter())
                    .map(|at| (path.clone(), line_column(text, at.start)))
                    .collect::<Vec<_>>()
                })
            })
            .collect::<Vec<_>>()
    };
    let explicit = collect(locate_explicit);
    if !explicit.is_empty() || setting.key.is_none() {
        return explicit;
    }
    collect(locate_defaults)
}

fn entry_matches(
    entry: EntryMatch<'_>,
    table: &str,
    t: &dyn toml_edit::TableLike,
    file_defaults: Option<&dyn toml_edit::TableLike>,
    main_defaults: Option<&dyn toml_edit::TableLike>,
) -> bool {
    let named = t.get("name").or_else(|| t.get("passed-to"));
    let is_unnamed = named.is_none_or(|n| n.as_str() == Some(""));
    match entry {
        EntryMatch::Any => true,
        EntryMatch::Exact(name) => named.map_or(Some(""), toml_edit::Item::as_str) == Some(name),
        EntryMatch::Unnamed => is_unnamed,
        EntryMatch::Derived(name) => {
            is_unnamed
                && table_derived_name(table, t, file_defaults, main_defaults).as_deref()
                    == Some(name)
        }
    }
}

/// An entry of the configuration written in a form heki no longer reads, and how it is written
/// now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct RemovedEntry {
    /// The key that lists it, as `table.key` (`write-owners.allowed-writers`).
    pub key: String,
    /// The entry as it is written.
    pub entry: String,
    /// The entries to write in its place.
    pub instead: Vec<String>,
    /// How what `instead` selects differs from what the entry selected, when no entry of the
    /// key selects the same: `instead` is then the closest spelling.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub differs: Option<String>,
    /// Where it is written, when the configuration says.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub place: Option<crate::EntryPlace>,
}

/// An error that says what to do about it.
pub trait Explain {
    fn explain(&self) -> Problem;
}

impl Explain for Problem {
    fn explain(&self) -> Problem {
        self.clone()
    }
}

/// "did you mean `a` or `b`?" for the first two of `candidates`.
fn did_you_mean(candidates: &[String]) -> Option<String> {
    let quoted: Vec<String> = candidates
        .iter()
        .take(2)
        .map(|c| format!("`{c}`"))
        .collect();
    (!quoted.is_empty()).then(|| format!("did you mean {}?", quoted.join(" or ")))
}

/// The candidates that look like `word`, the closest first: at most three, each as similar as
/// `clap` requires for its own suggestions (a Jaro similarity above 0.7, ignoring case).
pub fn nearest<'c>(word: &str, candidates: impl IntoIterator<Item = &'c str>) -> Vec<&'c str> {
    let word = word.to_lowercase();
    let mut scored: Vec<(f64, &str)> = candidates
        .into_iter()
        .map(|c| (strsim::jaro(&word, &c.to_lowercase()), c))
        .filter(|(score, _)| *score > 0.7)
        .collect();
    scored.sort_by(|a, b| b.0.total_cmp(&a.0));
    scored.into_iter().take(3).map(|(_, c)| c).collect()
}

/// The 1-based line and byte column of byte `offset` of `text`.
pub fn line_column(text: &str, offset: usize) -> (u32, u32) {
    let before = &text[..offset.min(text.len())];
    let line = before.matches('\n').count() + 1;
    let column = before.len() - before.rfind('\n').map_or(0, |i| i + 1) + 1;
    (to_u32(line), to_u32(column))
}

/// The byte offsets at which the lines of a text start, so each position of the text is found
/// without scanning the text before it again.
pub struct LineStarts(Vec<usize>);

impl LineStarts {
    pub fn of(text: &str) -> Self {
        let newlines = text.match_indices('\n').map(|(i, _)| i + 1);
        Self(std::iter::once(0).chain(newlines).collect())
    }

    /// [`line_column`] of `offset` in the text these starts are of.
    pub fn line_column(&self, text: &str, offset: usize) -> (u32, u32) {
        let offset = offset.min(text.len());
        let line = self.0.partition_point(|start| *start <= offset);
        (to_u32(line), to_u32(offset - self.0[line - 1] + 1))
    }
}

fn to_u32(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

#[derive(Clone, Copy)]
enum EntryMatch<'a> {
    Any,
    Exact(&'a str),
    Derived(&'a str),
    Unnamed,
}

impl<'a> EntryMatch<'a> {
    fn of(entry: Option<&'a str>) -> Self {
        match entry {
            None => Self::Any,
            Some("") => Self::Unnamed,
            Some(name) => Self::Exact(name),
        }
    }
}

/// The spans of `setting` in the configuration `text`, one for each table that writes it: in its
/// own tables, else, for a key an entry of a contract leaves to its defaults, in the contract's
/// defaults table.
#[cfg(test)]
fn locate_settings(text: &str, layout: ConfigLayout, setting: &Setting) -> Vec<Range<usize>> {
    let Ok(doc) = toml_edit::Document::parse(text) else {
        return Vec::new();
    };
    let entry = EntryMatch::of(setting.entry.as_deref());
    let main_root = settings_root(doc.as_table(), layout);
    let found = locate_explicit(doc.as_table(), layout, main_root, setting, entry, None);
    // Only a key can be defaulted: a setting without one is not found in the defaults.
    if !found.is_empty() || setting.key.is_none() {
        return found;
    }
    locate_defaults(doc.as_table(), layout, main_root, setting, entry, None)
}

fn locate_explicit(
    doc: &toml_edit::Table,
    layout: ConfigLayout,
    main_root: Option<&dyn toml_edit::TableLike>,
    setting: &Setting,
    entry: EntryMatch<'_>,
    value_path: Option<&ValuePath>,
) -> Vec<Range<usize>> {
    let Some(root) = settings_root(doc, layout) else {
        return Vec::new();
    };
    locate_in(root, main_root, &setting.table, entry, setting, value_path)
}

fn locate_defaults(
    doc: &toml_edit::Table,
    layout: ConfigLayout,
    main_root: Option<&dyn toml_edit::TableLike>,
    setting: &Setting,
    _entry: EntryMatch<'_>,
    value_path: Option<&ValuePath>,
) -> Vec<Range<usize>> {
    let Some(root) = settings_root(doc, layout) else {
        return Vec::new();
    };
    let defaults = match setting.table.split_once('.') {
        Some((kind, rest)) => format!("{kind}{}.{rest}", crate::defaults::SUFFIX),
        None => format!("{}{}", setting.table, crate::defaults::SUFFIX),
    };
    locate_in(
        root,
        main_root,
        &defaults,
        EntryMatch::Any,
        setting,
        value_path,
    )
}

/// The span of the key and value of `setting` in each of the tables of `table` that writes it,
/// filtered by `entry`: its `name`, the `passed-to` of a table without one (a `lambda-parameters`
/// table), or its derived subject name.
fn locate_in(
    root: &dyn toml_edit::TableLike,
    main_root: Option<&dyn toml_edit::TableLike>,
    table: &str,
    entry: EntryMatch<'_>,
    setting: &Setting,
    value_path: Option<&ValuePath>,
) -> Vec<Range<usize>> {
    let mut tables = vec![root];
    for part in table.split('.').filter(|p| !p.is_empty()) {
        tables = tables
            .into_iter()
            .filter_map(|t| t.get(part))
            .flat_map(table_items)
            .collect();
    }
    let nested_filter = match value_path {
        Some(ValuePath::DirectOnly) => NestedFilter::DirectOnly,
        Some(ValuePath::ExcludeOnly) => NestedFilter::ExcludeOnly,
        Some(ValuePath::Selector { field, .. }) => NestedFilter::Field(field),
        None if setting.key.is_none() && table != "walk-mirrors" => NestedFilter::ExcludeOnly,
        None if table == crate::inline_suppressions::ALLOW_TABLE
            && setting.key.as_deref() == Some("scopes") =>
        {
            NestedFilter::ExcludeOnly
        }
        None if (table == "import-boundaries"
            || table == format!("import-boundaries{}", crate::defaults::SUFFIX))
            && setting.key.as_deref() == Some("exclude")
            && matches!(
                setting.value.as_deref(),
                Some("<stdlib>" | "<project>" | "<third-party>" | "<private>")
            ) =>
        {
            NestedFilter::SkipImported
        }
        None => NestedFilter::All,
    };
    let defaults_key = format!("{table}{}", crate::defaults::SUFFIX);
    let file_defaults = root
        .get(&defaults_key)
        .and_then(toml_edit::Item::as_table_like);
    let main_defaults = main_root
        .and_then(|r| r.get(&defaults_key))
        .and_then(toml_edit::Item::as_table_like);
    tables
        .into_iter()
        .filter(|t| entry_matches(entry, table, *t, file_defaults, main_defaults))
        .filter_map(|t| {
            let keys: Vec<&str> = t.iter().map(|(k, _)| k).collect();
            keys.into_iter()
                .filter(|k| setting.key.as_deref().is_none_or(|wanted| wanted == *k))
                .find_map(|k| {
                    let (key, item) = t.get_key_value(k)?;
                    match &setting.value {
                        None => key.span(),
                        Some(value) => value_span(item, value, nested_filter),
                    }
                })
        })
        .collect()
}

fn table_derived_name(
    table: &str,
    item: &dyn toml_edit::TableLike,
    file_defaults: Option<&dyn toml_edit::TableLike>,
    main_defaults: Option<&dyn toml_edit::TableLike>,
) -> Option<String> {
    if !HekiConfig::CONTRACT_KEYS.contains(&table) {
        return None;
    }
    if table == "walk-mirrors" {
        let home = item
            .get("home")
            .or_else(|| file_defaults.and_then(|d| d.get("home")))
            .or_else(|| main_defaults.and_then(|d| d.get("home")));
        let name = home
            .and_then(|h| {
                h.as_str()
                    .or_else(|| h.get("function").and_then(toml_edit::Item::as_str))
            })
            .unwrap_or("walk-mirrors");
        return Some(name.to_owned());
    }
    let Some((first, len)) = crate::subject_keys(table)
        .iter()
        .filter_map(|key| {
            item.get(key)
                .or_else(|| file_defaults.and_then(|d| d.get(key)))
                .or_else(|| main_defaults.and_then(|d| d.get(key)))
        })
        .find_map(subject_head_and_len)
    else {
        return Some(table.to_owned());
    };
    let mut entries = Vec::with_capacity(len);
    entries.push(first);
    entries.resize_with(len, String::new);
    Some(crate::contract_names::derived_name(table, &entries))
}

fn subject_head_and_len(subject: &toml_edit::Item) -> Option<(String, usize)> {
    if let Some(arr) = subject.as_array() {
        let first = arr.get(0)?;
        let text = if let Some(s) = first.as_str() {
            s.to_owned()
        } else {
            let table = edit_table_to_toml(first.as_inline_table()?)?;
            crate::selector::written(&table)
        };
        return Some((text, arr.len()));
    }
    let tables = subject.as_array_of_tables()?;
    let first = edit_table_to_toml(tables.get(0)?)?;
    Some((crate::selector::written(&first), tables.len()))
}

fn edit_table_to_toml(table: &dyn toml_edit::TableLike) -> Option<toml::Table> {
    let mut out = toml::Table::new();
    for (k, item) in table.iter() {
        let val = if let Some(v) = item.as_value() {
            edit_value_to_toml(v)?
        } else if let Some(t) = item.as_table() {
            toml::Value::Table(edit_table_to_toml(t)?)
        } else {
            let tables = item.as_array_of_tables()?;
            let items = tables
                .iter()
                .map(|t| edit_table_to_toml(t).map(toml::Value::Table))
                .collect::<Option<Vec<_>>>()?;
            toml::Value::Array(items)
        };
        out.insert(k.to_owned(), val);
    }
    Some(out)
}

fn edit_value_to_toml(value: &toml_edit::Value) -> Option<toml::Value> {
    if let Some(s) = value.as_str() {
        Some(toml::Value::String(s.to_owned()))
    } else if let Some(b) = value.as_bool() {
        Some(toml::Value::Boolean(b))
    } else if let Some(arr) = value.as_array() {
        let items = arr
            .iter()
            .map(edit_value_to_toml)
            .collect::<Option<Vec<_>>>()?;
        Some(toml::Value::Array(items))
    } else {
        Some(toml::Value::Table(edit_table_to_toml(
            value.as_inline_table()?,
        )?))
    }
}

/// The table that holds the settings in a file of `layout`.
pub(crate) fn settings_root(
    doc: &toml_edit::Table,
    layout: ConfigLayout,
) -> Option<&dyn toml_edit::TableLike> {
    match layout.table_prefix() {
        Some(_) => doc.get("tool")?.get("heki")?.as_table_like(),
        None => Some(doc),
    }
}

/// The tables an item holds: itself, or each table of an array of tables.
pub(crate) fn table_items(item: &toml_edit::Item) -> Vec<&dyn toml_edit::TableLike> {
    (tables_at(item).into_iter()).map(|(t, _)| t).collect()
}

/// [`table_items`], each with the offset where it starts: its header, or its `{` when inline.
pub(crate) fn tables_at(item: &toml_edit::Item) -> Vec<(&dyn toml_edit::TableLike, Option<usize>)> {
    let start = |span: Option<Range<usize>>| span.map(|s| s.start);
    if let Some(array) = item.as_array_of_tables() {
        return array
            .iter()
            .map(|t| (t as &dyn toml_edit::TableLike, start(t.span())))
            .collect();
    }
    if let Some(array) = item.as_array() {
        return array
            .iter()
            .filter_map(|v| v.as_inline_table())
            .map(|t| (t as &dyn toml_edit::TableLike, start(t.span())))
            .collect();
    }
    let at = |t: &toml_edit::Table| start(t.span());
    (item.as_table_like().into_iter())
        .map(|t| (t, item.as_table().and_then(at)))
        .collect()
}

#[derive(Clone, Copy)]
enum NestedFilter<'a> {
    All,
    DirectOnly,
    ExcludeOnly,
    SkipImported,
    Field(&'a str),
}

/// The span of `value` in `item`, preferring a direct string element of an array over a value
/// inside an inline table element of the same array.
fn value_span(
    item: &toml_edit::Item,
    value: &str,
    filter: NestedFilter<'_>,
) -> Option<Range<usize>> {
    if let NestedFilter::Field(path) = filter {
        let parts: Vec<&str> = path.split('.').filter(|p| !p.is_empty()).collect();
        return follow_field_item(item, value, &parts);
    }
    if let Some(item) = item.as_value() {
        let direct = direct_value_span(item, value);
        return match filter {
            NestedFilter::DirectOnly => direct,
            NestedFilter::ExcludeOnly => direct
                .into_iter()
                .chain(nested_value_span(item, value, filter))
                .min_by_key(|span| span.start),
            _ => direct.or_else(|| nested_value_span(item, value, filter)),
        };
    }
    if matches!(filter, NestedFilter::DirectOnly) {
        return None;
    }
    if let Some(tables) = item.as_array_of_tables() {
        return tables
            .iter()
            .find_map(|t| table_value_span(t, value, filter));
    }
    table_value_span(item.as_table()?, value, filter)
}

fn follow_field_item(item: &toml_edit::Item, value: &str, path: &[&str]) -> Option<Range<usize>> {
    let Some((&key, rest)) = path.split_first() else {
        return value_span(item, value, NestedFilter::DirectOnly);
    };
    if let Some(tables) = item.as_array_of_tables() {
        return tables
            .iter()
            .find_map(|t| follow_field_item(t.get(key)?, value, rest));
    }
    if let Some(table) = item.as_table() {
        return follow_field_item(table.get(key)?, value, rest);
    }
    follow_field_value(item.as_value()?, value, key, rest)
}

fn follow_field_value(
    item: &toml_edit::Value,
    value: &str,
    key: &str,
    rest: &[&str],
) -> Option<Range<usize>> {
    if let Some(array) = item.as_array() {
        return array
            .iter()
            .find_map(|v| follow_field_value(v, value, key, rest));
    }
    let target = item.as_inline_table()?.get(key)?;
    match rest.split_first() {
        None => direct_value_span(target, value),
        Some((&next, tail)) => follow_field_value(target, value, next, tail),
    }
}

fn table_value_span(
    table: &dyn toml_edit::TableLike,
    value: &str,
    filter: NestedFilter<'_>,
) -> Option<Range<usize>> {
    let next = if matches!(filter, NestedFilter::ExcludeOnly) {
        NestedFilter::ExcludeOnly
    } else {
        NestedFilter::All
    };
    table
        .iter()
        .filter(|(k, _)| match filter {
            NestedFilter::All | NestedFilter::DirectOnly | NestedFilter::Field(_) => true,
            NestedFilter::ExcludeOnly => *k == crate::selector::EXCLUDE,
            NestedFilter::SkipImported => *k != "imported",
        })
        .find_map(|(_, item)| value_span(item, value, next))
}

fn direct_value_span(item: &toml_edit::Value, value: &str) -> Option<Range<usize>> {
    if item.as_str() == Some(value) {
        return item.span();
    }
    item.as_array()?
        .iter()
        .find(|v| v.as_str() == Some(value))
        .and_then(toml_edit::Value::span)
}

fn nested_value_span(
    item: &toml_edit::Value,
    value: &str,
    filter: NestedFilter<'_>,
) -> Option<Range<usize>> {
    if let Some(array) = item.as_array() {
        return array
            .iter()
            .find_map(|v| nested_value_span(v, value, filter));
    }
    table_value_span(item.as_inline_table()?, value, filter)
}

/// Whether the setting `table` is an array of tables (`[[tool.heki.write-owners]]`): a contract
/// kind, `ecosystem`, `lambda-parameters`, and the allow tables of `lint.inline-suppressions`.
pub(crate) fn holds_tables(table: &str) -> bool {
    HekiConfig::CONTRACT_KEYS.contains(&table)
        || table == "ecosystem"
        || table == "lambda-parameters"
        || table == crate::inline_suppressions::ALLOW_TABLE
}

/// The name a configuration file writes `table` with: `[tool.heki.lint]` in a `pyproject.toml`,
/// `[lint]` in a `heki.toml`; `[tool.heki]` or "the top level" for the top level.
pub fn table_name(layout: ConfigLayout, table: &str) -> String {
    let (open, close) = if holds_tables(table) {
        ("[[", "]]")
    } else {
        ("[", "]")
    };
    match (layout.table_prefix(), table) {
        (Some(prefix), "") => format!("[{prefix}]"),
        (None, "") => "the top level".to_owned(),
        (Some(prefix), table) => format!("{open}{prefix}.{table}{close}"),
        (None, table) => format!("{open}{table}{close}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nearest_names_look_like_the_word() {
        let codes = ["MUT101", "MUT119", "EFF101", "OPT101"];
        assert_eq!(nearest("MUT999", codes), ["MUT119"]);
        assert_eq!(nearest("mut101", codes)[0], "MUT101");
        assert!(nearest("zzz", codes).is_empty());
        let keys = ["select", "extend-select", "ignore"];
        assert_eq!(nearest("selct", keys)[0], "select");
    }

    #[test]
    fn did_you_mean_offers_two() {
        assert_eq!(did_you_mean(&[]), None);
        let three = ["a", "b", "c"].map(str::to_owned);
        assert_eq!(
            did_you_mean(&three).as_deref(),
            Some("did you mean `a` or `b`?")
        );
    }

    #[test]
    fn line_columns_are_one_based() {
        assert_eq!(line_column("ab\ncd", 0), (1, 1));
        assert_eq!(line_column("ab\ncd", 4), (2, 2));
        assert_eq!(line_column("ab", 9), (1, 3));
        for text in ["ab\ncd", "ab\n", "\n\nx", ""] {
            let starts = LineStarts::of(text);
            for offset in 0..text.len() + 3 {
                assert_eq!(
                    starts.line_column(text, offset),
                    line_column(text, offset),
                    "{text:?} at {offset}"
                );
            }
        }
    }

    #[test]
    fn settings_are_found_in_their_tables() {
        let text = "[tool.heki.lint]\nselect = [\"EFF\", \"MUT999\"]\n\n[[tool.heki.write-owners]]\nname = \"a\"\ntargets = [\"x\"]\n\n[[tool.heki.write-owners]]\nname = \"b\"\ntargets = [\"x\"]\n";
        let at = |table: &str, entry: Option<&str>, key: Option<&str>, value: Option<&str>| {
            let setting = Setting {
                table: table.to_owned(),
                entry: entry.map(str::to_owned),
                key: key.map(str::to_owned),
                value: value.map(str::to_owned),
            };
            (locate_settings(text, ConfigLayout::PyProject, &setting).first())
                .map(|span| line_column(text, span.start))
        };
        assert_eq!(
            at("lint", None, Some("select"), Some("MUT999")),
            Some((2, 18))
        );
        assert_eq!(at("lint", None, Some("select"), None), Some((2, 1)));
        assert_eq!(
            at("write-owners", Some("b"), Some("targets"), Some("x")),
            Some((10, 12))
        );
        assert_eq!(at("write-owners", None, None, Some("x")), Some((6, 12)));
        assert_eq!(at("lint", None, Some("ignore"), None), None);
        assert_eq!(at("missing", None, None, None), None);
        let inline = "lint = { select = \"EFF\" }\necosystem = [{ symbol = \"m.f\" }]\n";
        let found = |setting: &Setting| {
            (locate_settings(inline, ConfigLayout::TopLevel, setting).first())
                .map(|span| line_column(inline, span.start))
        };
        assert_eq!(
            found(&Setting::of_context("lint.select", Some("EFF"))),
            Some((1, 19))
        );
        assert_eq!(
            found(&Setting::of_context("ecosystem.symbol", Some("m.f"))),
            Some((2, 25))
        );
        assert_eq!(
            found(&Setting::of_context("ecosystem", None)),
            Some((2, 16))
        );
        assert!(locate_settings("[", ConfigLayout::TopLevel, &Setting::default()).is_empty());
        assert!(
            locate_settings("x = 1\n", ConfigLayout::PyProject, &Setting::default()).is_empty()
        );
        let selector = "\
[[tool.heki.call-owners]]
targets = [\"pkg.m.Store.save\"]
allowed-callers = [
  { modules = [\"pkg.[bad\"], exclude = [
    \"pkg.m:run\"
  ] }
]

[[tool.heki.write-owners]]
targets = [\"pkg.m.Store.data\"]

[[tool.heki.write-owners.allowed-writers]]
modules = [\"pkg.[also-bad\"]

[[tool.heki.write-owners]]
name = \"dotted\"

[[tool.heki.write-owners.targets]]
classes.modules = [\"shop\"]
classes.exclude = [\"shop:run\"]
key = \"shop:run\"

[[tool.heki.effect-boundaries]]
scopes = [{ modules = [\"shop.core\"] }, \"shop.core\"]
";
        let in_selector = |context: &str, value: &str| {
            let setting = Setting::of_context(context, Some(value));
            (locate_settings(selector, ConfigLayout::PyProject, &setting).first())
                .map(|span| line_column(selector, span.start))
        };
        assert_eq!(
            in_selector("call-owners.allowed-callers", "pkg.[bad"),
            Some((4, 16))
        );
        assert_eq!(
            in_selector("call-owners.allowed-callers", "pkg.m:run"),
            Some((5, 5))
        );
        assert_eq!(
            in_selector("write-owners.allowed-writers", "pkg.[also-bad"),
            Some((13, 12))
        );
        assert_eq!(
            in_selector("write-owners.targets", "shop:run"),
            Some((20, 20))
        );
        assert_eq!(
            in_selector("effect-boundaries.scopes", "shop.core"),
            Some((24, 40))
        );
        let defaulted = "\
[import-boundaries-defaults]
exclude = [{ importer = \"app\", imported = \"pkg.parse\" }]

[[import-boundaries]]
name = \"no-parse-module\"
importers = [\"app\"]
forbid-imports = [\"pkg.lex\"]
";
        let setting = Setting {
            table: "import-boundaries.exclude".to_owned(),
            entry: None,
            key: Some("imported".to_owned()),
            value: Some("pkg.parse".to_owned()),
        };
        assert_eq!(
            locate_settings(defaulted, ConfigLayout::TopLevel, &setting)
                .first()
                .map(|span| line_column(defaulted, span.start)),
            Some((2, 43))
        );
    }

    #[test]
    fn find_settings_scopes_defaults_selectors_and_derived_names() {
        let dir = std::env::temp_dir().join(format!("heki_find_settings_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let main = dir.join("heki.toml");
        let extra = dir.join("extra.toml");
        std::fs::write(
            &main,
            "include = [\"extra.toml\"]

[call-owners-defaults]
allowed-callers = [\"pkg.[bad\"]

[[call-owners]]
targets = [\"pkg.m.Store.save\"]
allowed-callers = [{ modules = [\"pkg.[bad\"] }]

[[write-owners]]
targets = [{ classes = 'Model.fields[\"a:b:c\"]', attributes = \"data\" }]
allowed-writers = [\"app\"]

[[write-owners]]
targets = ['Model.fields[\"a:b:c\"]']
allowed-writers = [\"app\"]

[effect-boundaries-defaults]
allow-writes = [\"pkg.x\"]

[[effect-boundaries]]
scopes = [\"app.f\"]
",
        )
        .unwrap();
        std::fs::write(
            &extra,
            "[[effect-boundaries]]
scopes = [\"app.g\"]
allow-writes = [\"pkg.y\"]
forbid-writes = [\"pkg.z\"]
",
        )
        .unwrap();
        let caller = Setting::of_context("call-owners.allowed-callers", Some("pkg.[bad"));
        assert_eq!(find_setting(&main, &caller), Some((main.clone(), (8, 33))));
        let target = Setting::of_context("write-owners.targets", Some("Model.fields[\"a:b:c\"]"));
        assert_eq!(find_setting(&main, &target), Some((main.clone(), (11, 24))));
        let allow_writes = Setting {
            table: "effect-boundaries".to_owned(),
            entry: Some("app.f".to_owned()),
            key: Some("allow-writes".to_owned()),
            value: None,
        };
        assert_eq!(
            find_setting(&main, &allow_writes),
            Some((main.clone(), (19, 1)))
        );
        let derived_extra = dir.join("derived.toml");
        std::fs::write(
            &derived_extra,
            "[[effect-boundaries]]
scopes = [\"app.f\", { modules = [\"app\"] }]
allow-writes = [\"pkg.a\"]

[[effect-boundaries]]
scopes = [{ modules = [\"app\"], deep = true, nested = { ok = true } }]
allow-writes = [\"pkg.d\"]

[[effect-boundaries]]
allow-writes = [\"pkg.t\"]

[[effect-boundaries.scopes]]
modules = [\"app.t\"]

[[effect-boundaries.scopes.exclude]]
modules = [\"app.u\"]

[[effect-boundaries]]
scopes = [\"app.f\", \"app.g\", { modules = [\"app\"] }]
allow-writes = [\"pkg.b\"]

[[effect-boundaries]]
name = \"\"
scopes = [\"app.h\"]
unresolved = \"blah\"

[[effect-boundaries]]
scopes = [{ modules = [\"pkg.parse\"] }]

[[effect-boundaries]]
scopes = [\"pkg.parse\"]
",
        )
        .unwrap();
        let derived_sel = Setting {
            table: "effect-boundaries".to_owned(),
            entry: Some("app.f +1".to_owned()),
            key: Some("allow-writes".to_owned()),
            value: None,
        };
        assert_eq!(
            find_setting(&derived_extra, &derived_sel),
            Some((derived_extra.clone(), (3, 1)))
        );
        let inline_sel = Setting {
            table: "effect-boundaries".to_owned(),
            entry: Some("{ deep = true, nested = { ok = true }, modules = [\"app\"] }".to_owned()),
            key: Some("allow-writes".to_owned()),
            value: None,
        };
        assert_eq!(
            find_setting(&derived_extra, &inline_sel),
            Some((derived_extra.clone(), (7, 1)))
        );
        let table_sel = Setting {
            table: "effect-boundaries".to_owned(),
            entry: Some(
                "{ modules = [\"app.t\"], exclude = [{ modules = [\"app.u\"] }] }".to_owned(),
            ),
            key: Some("allow-writes".to_owned()),
            value: None,
        };
        assert_eq!(
            find_setting(&derived_extra, &table_sel),
            Some((derived_extra.clone(), (10, 1)))
        );
        let fallback_field = dir.join("fallback_field.toml");
        std::fs::write(
            &fallback_field,
            "[[effect-boundaries]]
scopes = [{ modules = [\"shop.core\"], exclude = [\"shop.core\"] }]

[[effect-boundaries]]
scopes = [{ exclude = [{ classes = \"shop.core\" }] }]
",
        )
        .unwrap();
        let inline_fallback = Problem::new("ambig")
            .setting(Setting::of_context(
                "effect-boundaries.scopes",
                Some("shop.core"),
            ))
            .selector_origin(&fallback_field, 999, 1, "exclude")
            .locate(Some(&fallback_field));
        assert_eq!(
            inline_fallback.location.and_then(|l| l.position),
            Some((2, 49))
        );
        let nested_fallback = Problem::new("ambig")
            .setting(Setting::of_context(
                "effect-boundaries.scopes",
                Some("shop.core"),
            ))
            .selector_origin(&fallback_field, 999, 1, "exclude.classes")
            .locate(Some(&fallback_field));
        assert_eq!(
            nested_fallback.location.and_then(|l| l.position),
            Some((5, 36))
        );
        let aot_fallback = dir.join("aot_fallback.toml");
        std::fs::write(
            &aot_fallback,
            "[[effect-boundaries]]
[[effect-boundaries.scopes]]
[[effect-boundaries.scopes.exclude]]
classes = \"shop.core\"
",
        )
        .unwrap();
        let aot_loc = Problem::new("ambig")
            .setting(Setting::of_context(
                "effect-boundaries.scopes",
                Some("shop.core"),
            ))
            .selector_origin(&aot_fallback, 999, 1, "exclude.classes")
            .locate(Some(&aot_fallback));
        assert_eq!(aot_loc.location.and_then(|l| l.position), Some((4, 11)));
        let dotted_fallback = dir.join("dotted_fallback.toml");
        std::fs::write(
            &dotted_fallback,
            "[[write-owners]]
[[write-owners.targets]]
classes.modules = [\"shop\"]
classes.exclude = [\"shop.core\"]

[[write-owners]]
[[write-owners.targets]]
[write-owners.targets.classes]
exclude = [\"shop.core\"]
",
        )
        .unwrap();
        let dotted_loc = Problem::new("ambig")
            .setting(Setting::of_context(
                "write-owners.targets",
                Some("shop.core"),
            ))
            .selector_origin(&dotted_fallback, 999, 1, "classes.exclude")
            .locate(Some(&dotted_fallback));
        assert_eq!(dotted_loc.location.and_then(|l| l.position), Some((4, 20)));
        let header_fallback = dir.join("header_fallback.toml");
        std::fs::write(
            &header_fallback,
            "[[write-owners]]
[[write-owners.targets]]
[write-owners.targets.classes]
exclude = [\"shop.core\"]
",
        )
        .unwrap();
        let header_loc = Problem::new("ambig")
            .setting(Setting::of_context(
                "write-owners.targets",
                Some("shop.core"),
            ))
            .selector_origin(&header_fallback, 999, 1, "classes.exclude")
            .locate(Some(&header_fallback));
        assert_eq!(header_loc.location.and_then(|l| l.position), Some((4, 12)));
        let invalid_target_cfg = dir.join("invalid_target.toml");
        std::fs::write(
            &invalid_target_cfg,
            "[[write-owners]]
targets = [{ classes = \"pkg.m.Store\", attributes = \"fields\" }]
allowed-writers = [\"app\"]

[[write-owners]]
targets = [\"fields\"]
allowed-writers = [\"app\"]
",
        )
        .unwrap();
        let inv_prob = Problem::new("invalid")
            .setting(Setting::of_target("write-owners", "fields"))
            .exclude_only()
            .locate(Some(&invalid_target_cfg));
        assert_eq!(inv_prob.location.and_then(|l| l.position), Some((6, 12)));
        let inv_other_key = dir.join("invalid_target_other_key.toml");
        std::fs::write(
            &inv_other_key,
            "[[write-owners]]
allowed-writers = [{ modules = [\"app\"], exclude = [\"bad\"] }]
targets = [\"bad\"]
",
        )
        .unwrap();
        let inv_other_prob = Problem::new("invalid")
            .setting(Setting::of_target("write-owners", "bad"))
            .exclude_only()
            .locate(Some(&inv_other_key));
        assert_eq!(
            inv_other_prob.location.and_then(|l| l.position),
            Some((3, 12))
        );
        let inv_setting = Setting {
            table: "write-owners".to_owned(),
            entry: None,
            key: None,
            value: Some("fields".to_owned()),
        };
        assert_eq!(
            find_setting(&invalid_target_cfg, &inv_setting),
            Some((invalid_target_cfg.clone(), (6, 12)))
        );
        let nested_allow_cfg = dir.join("nested_allow.toml");
        std::fs::write(
            &nested_allow_cfg,
            "[[lint.inline-suppressions.allow]]
tools = [\"type-checkers\"]
scopes = [{ modules = [\"pkg\"], exclude = [
  { names = [\"f{,.*}\"], exclude = [
    \"f{,.*}\"
  ] }
] }]
",
        )
        .unwrap();
        let allow_setting = Setting {
            table: "lint.inline-suppressions.allow".to_owned(),
            entry: None,
            key: Some("scopes".to_owned()),
            value: Some("f{,.*}".to_owned()),
        };
        assert_eq!(
            find_setting(&nested_allow_cfg, &allow_setting),
            Some((nested_allow_cfg.clone(), (5, 5)))
        );
        let empty_name = Setting {
            table: "effect-boundaries".to_owned(),
            entry: Some("app.h".to_owned()),
            key: Some("unresolved".to_owned()),
            value: Some("blah".to_owned()),
        };
        assert_eq!(
            find_setting(&derived_extra, &empty_name),
            Some((derived_extra.clone(), (25, 14)))
        );
        let ambig = Problem::new("ambig")
            .setting(Setting::of_context(
                "effect-boundaries.scopes",
                Some("pkg.parse"),
            ))
            .direct_only(true)
            .locate(Some(&derived_extra));
        assert_eq!(ambig.location.and_then(|l| l.position), Some((31, 11)));
        let fallback_unnamed = Setting {
            table: "effect-boundaries".to_owned(),
            entry: Some("no-such-name".to_owned()),
            key: Some("allow-writes".to_owned()),
            value: None,
        };
        assert_eq!(
            find_setting(&derived_extra, &fallback_unnamed),
            Some((derived_extra.clone(), (3, 1)))
        );
        let non_contract = Setting {
            table: "ecosystem".to_owned(),
            entry: Some("missing".to_owned()),
            key: None,
            value: None,
        };
        assert_eq!(find_setting(&derived_extra, &non_contract), None);
        let empty_subj = dir.join("empty_subj.toml");
        std::fs::write(
            &empty_subj,
            "[[effect-boundaries]]
name = \"\"
scopes = [\"app.f\"]
allow-writes = [\"pkg.a\"]
forbid-writes = [\"pkg.b\"]

[[effect-boundaries]]
scopes = []
allow-writes = [\"pkg.c\"]

[[walk-mirrors]]
home = \"app.walk_a\"
mirrors = [\"app.m1\"]

[[walk-mirrors]]
home = { function = \"app.walk_b\" }
missing = \"x\"
",
        )
        .unwrap();
        let empty_sel = Setting {
            table: "effect-boundaries".to_owned(),
            entry: Some("effect-boundaries".to_owned()),
            key: Some("allow-writes".to_owned()),
            value: None,
        };
        assert_eq!(
            find_setting(&empty_subj, &empty_sel),
            Some((empty_subj.clone(), (9, 1)))
        );
        let mirror_sel = Setting {
            table: "walk-mirrors".to_owned(),
            entry: Some("app.walk_b".to_owned()),
            key: Some("home".to_owned()),
            value: None,
        };
        assert_eq!(
            find_setting(&empty_subj, &mirror_sel),
            Some((empty_subj.clone(), (16, 1)))
        );
        let derived_extra_toml = dir.join("derived_extra_toml.toml");
        std::fs::write(
            &derived_extra_toml,
            "[[ecosystem]]
symbol = \"x.y\"

[[write-owners]]
allowed-writers = [\"app\"]
[[write-owners.targets]]
attributes = \"*\"
[write-owners.targets.classes]
modules = [\"app\"]

[[effect-boundaries]]
forbid = [\"log\"]
scopes = [{ modules = [\"app\"], exclude = [{ modules = [\"app.x\"] }, { extra = 1 }] }]
",
        )
        .unwrap();
        let non_contract_tbl = Setting {
            table: "ecosystem".to_owned(),
            entry: Some("missing".to_owned()),
            key: None,
            value: None,
        };
        assert_eq!(
            find_setting(&derived_extra_toml, &non_contract_tbl),
            Some((derived_extra_toml.clone(), (2, 1)))
        );
        let subtable_derived = Setting {
            table: "write-owners".to_owned(),
            entry: Some("no-such-derived".to_owned()),
            key: Some("allowed-writers".to_owned()),
            value: None,
        };
        assert_eq!(
            find_setting(&derived_extra_toml, &subtable_derived),
            Some((derived_extra_toml.clone(), (5, 1)))
        );
        let nested_inline_derived = Setting {
            table: "effect-boundaries".to_owned(),
            entry: Some("no-such-boundary".to_owned()),
            key: Some("forbid".to_owned()),
            value: None,
        };
        assert_eq!(
            find_setting(&derived_extra_toml, &nested_inline_derived),
            Some((derived_extra_toml.clone(), (12, 1)))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tables_are_named_as_the_file_writes_them() {
        assert_eq!(table_name(ConfigLayout::PyProject, ""), "[tool.heki]");
        assert_eq!(table_name(ConfigLayout::TopLevel, ""), "the top level");
        assert_eq!(
            table_name(ConfigLayout::PyProject, "lint"),
            "[tool.heki.lint]"
        );
        assert_eq!(
            table_name(ConfigLayout::TopLevel, "write-owners"),
            "[[write-owners]]"
        );
    }

    #[test]
    fn docs_name_the_section_of_each_key() {
        for (table, key, docs) in [
            ("", "target-version", Docs::TargetVersion),
            ("", "extend-exclude", Docs::CheckedFiles),
            ("", "baseline", Docs::Baselines),
            ("", "write-owners", Docs::WriteOwners),
            ("read-owners", "targets", Docs::ReadOwners),
            ("call-owners", "targets", Docs::CallOwners),
            ("effect-boundaries", "forbid", Docs::EffectBoundaries),
            ("readonly-returns", "deep", Docs::ReadonlyReturns),
            ("invalidation", "invalidators", Docs::Invalidation),
            ("import-boundaries", "reach", Docs::ImportBoundaries),
            ("imports", "cycle-edges", Docs::Imports),
            ("library-types", "python", Docs::LibraryTypes),
            ("lint.severity", "MUT101", Docs::Lint),
        ] {
            assert_eq!(Docs::of_key(table, key), docs, "{table}.{key}");
        }
        assert_eq!(Docs::of_key("", "src"), Docs::SourceRoots);
        assert_eq!(Docs::of_key("", "lint"), Docs::Lint);
        assert_eq!(Docs::of_key("", "nope"), Docs::TopLevel);
        assert_eq!(
            Docs::of_key("ecosystem.writes-in-order", "arg"),
            Docs::Ecosystem
        );
        assert_eq!(
            serde_json::to_value(Docs::Lint).unwrap(),
            "https://heki.koxudaxi.dev/configuration/#rule-selection-toolhekilint"
        );
        let problem = Problem::new("m").at(Path::new("a/b.toml"), 1, 2);
        let json = serde_json::to_value(&problem).unwrap();
        assert_eq!(
            (&json["path"], &json["line"]),
            (&"a/b.toml".into(), &1.into())
        );
        let file = serde_json::to_value(Problem::new("m").at_file(Path::new("b"))).unwrap();
        assert_eq!((&file["path"], file.get("line")), (&"b".into(), None));
    }
}
