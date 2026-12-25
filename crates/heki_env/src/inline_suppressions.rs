//! `lint.inline-suppressions`: which inline suppression comments, heki's and those of other
//! tools, a project denies, and where it allows some of them.

use crate::problem::{line_column, settings_root, tables_at};
use crate::selector::FunctionEntry;
use crate::{ConfigError, ConfigLayout};
use serde::de::IntoDeserializer as _;
use serde::{Deserialize, Serialize};
use std::path::Path;

/// A tool whose inline suppression comments heki reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SuppressionTool {
    Heki,
    Noqa,
    Ruff,
    Flake8,
    Pylint,
    Bandit,
    TypeIgnore,
    Mypy,
    Pyright,
    Ty,
    Pyrefly,
    Coverage,
}

/// What the comments of a tool silence, which the report on one says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ToolGroup {
    Heki,
    Linters,
    TypeCheckers,
    Coverage,
}

impl SuppressionTool {
    pub const ALL: [Self; 12] = [
        Self::Heki,
        Self::Noqa,
        Self::Ruff,
        Self::Flake8,
        Self::Pylint,
        Self::Bandit,
        Self::TypeIgnore,
        Self::Mypy,
        Self::Pyright,
        Self::Ty,
        Self::Pyrefly,
        Self::Coverage,
    ];

    pub const fn group(self) -> ToolGroup {
        match self {
            Self::Heki => ToolGroup::Heki,
            Self::Noqa | Self::Ruff | Self::Flake8 | Self::Pylint | Self::Bandit => {
                ToolGroup::Linters
            }
            Self::TypeIgnore | Self::Mypy | Self::Pyright | Self::Ty | Self::Pyrefly => {
                ToolGroup::TypeCheckers
            }
            Self::Coverage => ToolGroup::Coverage,
        }
    }

    /// Whether a comment of the tool can name codes: a coverage pragma and `# flake8: noqa`
    /// never do, so `codes` cannot allow them.
    pub const fn names_codes(self) -> bool {
        !matches!(self, Self::Coverage | Self::Flake8)
    }

    const fn bit(self) -> u16 {
        1 << self as u16
    }
}

/// A name `deny` and `tools` take: a tool, or a group of tools.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "kebab-case")]
pub enum SuppressionTools {
    Heki,
    Noqa,
    Ruff,
    Flake8,
    Pylint,
    Bandit,
    TypeIgnore,
    Mypy,
    Pyright,
    Ty,
    Pyrefly,
    Coverage,
    Linters,
    TypeCheckers,
    All,
}

impl SuppressionTools {
    /// The tools the name covers.
    pub fn tools(self) -> ToolSet {
        let tool = match self {
            Self::Heki => SuppressionTool::Heki,
            Self::Noqa => SuppressionTool::Noqa,
            Self::Ruff => SuppressionTool::Ruff,
            Self::Flake8 => SuppressionTool::Flake8,
            Self::Pylint => SuppressionTool::Pylint,
            Self::Bandit => SuppressionTool::Bandit,
            Self::TypeIgnore => SuppressionTool::TypeIgnore,
            Self::Mypy => SuppressionTool::Mypy,
            Self::Pyright => SuppressionTool::Pyright,
            Self::Ty => SuppressionTool::Ty,
            Self::Pyrefly => SuppressionTool::Pyrefly,
            Self::Coverage => SuppressionTool::Coverage,
            Self::Linters => return ToolSet::of_group(ToolGroup::Linters),
            Self::TypeCheckers => return ToolSet::of_group(ToolGroup::TypeCheckers),
            Self::All => return ToolSet::ALL,
        };
        ToolSet(tool.bit())
    }
}

/// A set of tools.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct ToolSet(u16);

impl ToolSet {
    pub const NONE: Self = Self(0);
    pub const ALL: Self = Self((1 << SuppressionTool::ALL.len()) - 1);
    pub const HEKI: Self = Self(SuppressionTool::Heki.bit());

    fn of_group(group: ToolGroup) -> Self {
        (SuppressionTool::ALL.into_iter())
            .filter(|t| t.group() == group)
            .fold(Self::NONE, |set, t| Self(set.0 | t.bit()))
    }

    /// The tools `names` cover together.
    pub fn of(names: &[SuppressionTools]) -> Self {
        (names.iter()).fold(Self::NONE, |set, name| Self(set.0 | name.tools().0))
    }

    pub const fn contains(self, tool: SuppressionTool) -> bool {
        self.0 & tool.bit() != 0
    }

    pub const fn intersects(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// The tools of the set, in the order of [`SuppressionTool::ALL`].
    pub fn iter(self) -> impl Iterator<Item = SuppressionTool> {
        SuppressionTool::ALL
            .into_iter()
            .filter(move |t| self.contains(*t))
    }
}

/// `lint.inline-suppressions`: one word, or the table that denies the comments of the tools it
/// names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum InlineSuppressions {
    Word(InlineSuppressionWord),
    Table(InlineSuppressionTable),
}

impl Default for InlineSuppressions {
    fn default() -> Self {
        Self::Word(InlineSuppressionWord::Allow)
    }
}

/// The words `lint.inline-suppressions` takes.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum InlineSuppressionWord {
    /// No comment is reported.
    #[default]
    Allow,
    /// Every comment that suppresses heki rules is reported, as `deny = ["heki"]` does: the
    /// exceptions belong in the baseline.
    Report,
}

impl<'de> Deserialize<'de> for InlineSuppressions {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = InlineSuppressions;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(
                    "`\"allow\"`, `\"report\"`, or a table of `deny`, `allow`, and `message`",
                )
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                InlineSuppressionWord::deserialize(v.into_deserializer())
                    .map(InlineSuppressions::Word)
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<Self::Value, A::Error> {
                InlineSuppressionTable::deserialize(serde::de::value::MapAccessDeserializer::new(
                    map,
                ))
                .map(InlineSuppressions::Table)
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

impl InlineSuppressions {
    /// The table the setting stands for: none for `"allow"`, `deny = ["heki"]` for `"report"`.
    pub fn table(&self) -> Option<InlineSuppressionTable> {
        match self {
            Self::Word(InlineSuppressionWord::Allow) => None,
            Self::Word(InlineSuppressionWord::Report) => Some(InlineSuppressionTable {
                deny: Some(DeniedTools::Names(vec![SuppressionTools::Heki])),
                ..InlineSuppressionTable::default()
            }),
            Self::Table(table) => Some(table.clone()),
        }
    }
}

/// `lint.inline-suppressions` written as a table: every comment of a tool `deny` covers is
/// reported, unless an `allow` table allows it where it is.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct InlineSuppressionTable {
    /// The tools and groups whose comments are denied: `"all"`, or a list of names. Defaults to
    /// `"all"`.
    #[schemars(extend("default" = "all"))]
    pub deny: Option<DeniedTools>,
    /// The help of every report, in place of the default one: what to do instead of the comment.
    pub message: Option<String>,
    /// Where the comments of some tools are allowed, and with which codes.
    pub allow: Vec<AllowTable>,
}

impl InlineSuppressionTable {
    /// The tools `deny` covers.
    pub fn denied(&self) -> ToolSet {
        match &self.deny {
            None | Some(DeniedTools::All(_)) => ToolSet::ALL,
            Some(DeniedTools::Names(names)) => ToolSet::of(names),
        }
    }
}

/// `deny`: every tool, or the tools and groups a list names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum DeniedTools {
    All(EveryTool),
    Names(Vec<SuppressionTools>),
}

/// `"all"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum EveryTool {
    All,
}

impl<'de> Deserialize<'de> for DeniedTools {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::value::SeqAccessDeserializer;

        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = DeniedTools;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("`\"all\"` or a list of tools and groups")
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                EveryTool::deserialize(v.into_deserializer()).map(DeniedTools::All)
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                seq: A,
            ) -> Result<Self::Value, A::Error> {
                Vec::deserialize(SeqAccessDeserializer::new(seq)).map(DeniedTools::Names)
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

/// `[[lint.inline-suppressions.allow]]`: the comments of `tools` allowed in `scopes`, with the
/// `codes` it lists.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct AllowTable {
    /// Where the comments are allowed, written as the `allowed-*` entries of a contract name
    /// places: a module (with its body), a class, or a function, with what is nested in it, or a
    /// function table of `modules`, `names`, and `exclude`
    /// (`{ modules = ["pkg.legacy"], exclude = ["pkg.legacy.<module>"] }`). Without it,
    /// everywhere.
    #[serde(default)]
    #[schemars(length(min = 1))]
    pub scopes: Option<Vec<FunctionEntry>>,
    /// The tools and groups whose comments the table allows.
    #[schemars(length(min = 1))]
    pub tools: Vec<SuppressionTools>,
    /// The codes the comments may name, as each tool writes them (a heki rule by its code or
    /// its name), compared without case. A comment is allowed when the tables that allow its
    /// tool there allow every code it names, and a comment that names no code only by a table
    /// without `codes`. Without it, any codes, and none.
    #[serde(default)]
    #[schemars(length(min = 1))]
    pub codes: Option<Vec<String>>,
}

/// The first problem of the table form of `lint.inline-suppressions` of `lint` that its types
/// do not rule out, at its key in `doc` (the text of `path`): an allow table that can allow no
/// comment.
pub(crate) fn check(
    lint: &crate::LintConfig,
    layout: ConfigLayout,
    path: &Path,
    text: &str,
    doc: &toml_edit::Table,
) -> Result<(), ConfigError> {
    let Some(InlineSuppressions::Table(table)) = &lint.inline_suppressions else {
        return Ok(());
    };
    let denied = table.denied();
    let Some((i, key, message)) = table
        .allow
        .iter()
        .enumerate()
        .find_map(|(i, allow)| allow_problem(allow, denied).map(|(key, m)| (i, key, m)))
    else {
        return Ok(());
    };
    let position = allow_tables(doc, layout)
        .and_then(|tables| tables.into_iter().nth(i))
        .and_then(|(t, start)| {
            t.get_key_value(key)
                .and_then(|(k, _)| k.span())
                .map(|s| s.start)
                .or(start)
        })
        .map(|offset| line_column(text, offset));
    Err(ConfigError::Value {
        path: path.to_path_buf(),
        layout,
        position,
        key: Some((ALLOW_TABLE.to_owned(), key.to_owned())),
        message,
    })
}

/// The path of the allow tables, as an error names their table.
pub(crate) const ALLOW_TABLE: &str = "lint.inline-suppressions.allow";

/// The allow tables of the settings of `doc`, each with the offset where it starts.
fn allow_tables(
    doc: &toml_edit::Table,
    layout: ConfigLayout,
) -> Option<Vec<(&dyn toml_edit::TableLike, Option<usize>)>> {
    let root = settings_root(doc, layout)?;
    let table = root
        .get("lint")?
        .as_table_like()?
        .get("inline-suppressions")?;
    Some(tables_at(table.as_table_like()?.get("allow")?))
}

/// The key of `allow` that makes it allow no comment while `denied` holds the denied tools, and
/// why.
fn allow_problem(allow: &AllowTable, denied: ToolSet) -> Option<(&'static str, String)> {
    let tools = ToolSet::of(&allow.tools);
    if !tools.intersects(denied) {
        let names: Vec<String> = (allow.tools.iter())
            .map(|t| format!("`{}`", tool_name(*t)))
            .collect();
        let what = if names.is_empty() {
            "the table names no tool".to_owned()
        } else {
            format!("`deny` denies none of {}", names.join(", "))
        };
        return Some(("tools", format!("{what}, so the table allows nothing")));
    }
    if allow.scopes.as_ref().is_some_and(Vec::is_empty) {
        return Some((
            "scopes",
            "`scopes = []` allows the comments nowhere: list modules, classes, or functions, or remove `scopes` to allow them everywhere".to_owned(),
        ));
    }
    let codes = allow.codes.as_ref()?;
    if codes.is_empty() {
        return Some((
            "codes",
            "`codes = []` allows no comment: list the codes, or remove `codes` to allow any"
                .to_owned(),
        ));
    }
    if !(tools.iter()).any(|t| denied.contains(t) && t.names_codes()) {
        return Some((
            "codes",
            "`coverage` and `flake8` comments name no code, so a table with `codes` allows none of them: remove `codes`".to_owned(),
        ));
    }
    None
}

/// The name of `name` as the configuration writes it.
fn tool_name(name: SuppressionTools) -> String {
    serde_json::to_value(name)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}
