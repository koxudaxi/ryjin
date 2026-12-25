//! The words of the settings that say what a run does with what it finds in the configuration and
//! the baseline.

use serde::{Deserialize, Serialize};

/// How `heki check` reports a contract entry that names no definition, attribute, method, or
/// `__dict__` key in the analyzed files (`lint.unmatched-contract-entries`), or a contract it does
/// not check (`lint.unchecked-contracts`).
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum UnmatchedEntries {
    /// A warning: the run does not fail.
    #[default]
    Warning,
    /// An error: the run fails.
    Error,
    /// Not reported.
    Ignore,
}

/// Whether the entries of a baseline must state a reason (`lint.baseline-reasons`).
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum Reasons {
    #[default]
    Optional,
    Required,
}

/// Whether a Ratchet baseline may hold the findings of a contract (`baseline`).
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum BaselineMode {
    /// A baseline records the findings like any other report.
    #[default]
    Allow,
    /// The findings stay out of a baseline: the contract lists every allowed site itself.
    Never,
}

/// Whether `heki check` reports the entries of a contract's allowing keys that allowed no access
/// in a run over the whole project (`unused-allowances`).
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum UnusedAllowances {
    /// Not reported.
    #[default]
    Ignore,
    /// A warning: the run does not fail.
    Warning,
    /// An error: the run fails.
    Error,
}
