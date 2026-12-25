//! The names of the contracts written without `name`: each is named by the first entry of its
//! subject, so that its reports and its baseline entries can name it.

use crate::{ConfigError, ConfigSources, EntryPlace, HekiConfig, subject_keys};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// How a report names a contract: by its `name`, which the loaders give a contract without one
/// ([`HekiConfig::derived_names`]). One of several contracts of a table: [`ConfigSources::label`].
pub fn contract_label(name: &str) -> String {
    format!("`{name}`")
}

/// The name of a contract of `kind` without `name`: the first entry of its subject
/// ([`subject_keys`]), then ` +N` for the N others, or the kind when it has none.
pub(crate) fn derived_name(kind: &str, subject: &[String]) -> String {
    match subject {
        [] => kind.to_owned(),
        [first] => first.clone(),
        [first, others @ ..] => format!("{first} +{}", others.len()),
    }
}

/// Two contracts of a kind with one name, one of them named by [`derived_name`]: the derived
/// one, at `index`, and the other.
pub(crate) struct SameName {
    kind: &'static str,
    index: usize,
    other: usize,
    name: String,
}

impl SameName {
    /// The error, at the table of the derived name as `sources` places it, else in `path`.
    pub(crate) fn error(self, sources: &ConfigSources, path: &Path) -> ConfigError {
        let at = sources.contract(self.kind, self.index);
        ConfigError::SameName {
            path: at.map_or_else(|| path.to_path_buf(), |at| at.path.clone()),
            position: at.map(|at| (at.place.line, at.column)),
            named: Box::new(NamedTwice {
                kind: self.kind,
                name: self.name,
                other: sources
                    .contract(self.kind, self.other)
                    .map(|at| at.place.clone()),
            }),
        }
    }
}

/// The name two contracts of a kind share ([`ConfigError::SameName`]).
#[derive(Debug)]
pub struct NamedTwice {
    pub kind: &'static str,
    pub name: String,
    /// Where the other contract is defined.
    pub other: Option<EntryPlace>,
}

impl HekiConfig {
    /// Name each contract without `name` by the first entry of its subject key and the count
    /// of the others ([`derived_name`]), and record which in [`Self::derived_names`]. A derived
    /// name another contract of the kind has is refused: the two would share the names of
    /// their reports and baseline entries.
    pub(crate) fn name_contracts(&mut self) -> Result<(), SameName> {
        /// Names the contracts `rules` of `kind` without one, by the entries of their subject
        /// keys as the configuration writes them (`sources`).
        fn name_all<R>(
            kind: &'static str,
            rules: &mut [R],
            name: fn(&mut R) -> &mut String,
            sources: &ConfigSources,
            derived: &mut BTreeSet<(&'static str, usize)>,
        ) -> Option<SameName> {
            for (i, rule) in rules.iter_mut().enumerate() {
                if name(rule).is_empty() {
                    let subject = (subject_keys(kind).iter())
                        .filter_map(|key| sources.written_subject(kind, i, key))
                        .find(|entries| !entries.is_empty())
                        .unwrap_or_default();
                    *name(rule) = derived_name(kind, subject);
                    derived.insert((kind, i));
                }
            }
            let names: Vec<String> = rules.iter_mut().map(|r| name(r).clone()).collect();
            let mut first: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
            for (i, n) in names.iter().enumerate() {
                first.entry(n.as_str()).or_default().push(i);
            }
            (derived.iter())
                .filter(|(k, _)| *k == kind)
                .find_map(|&(_, i)| {
                    let other = *first[names[i].as_str()].iter().find(|&&j| j != i)?;
                    Some(SameName {
                        kind,
                        index: i,
                        other,
                        name: names[i].clone(),
                    })
                })
        }
        let (sources, derived) = (&self.sources, &mut self.derived_names);
        // Every kind is named, and the first kind with two contracts of one name is the error.
        let same = [
            name_all(
                "write-owners",
                &mut self.write_owners,
                |r| &mut r.name,
                sources,
                derived,
            ),
            name_all(
                "read-owners",
                &mut self.read_owners,
                |r| &mut r.name,
                sources,
                derived,
            ),
            name_all(
                "call-owners",
                &mut self.call_owners,
                |r| &mut r.name,
                sources,
                derived,
            ),
            name_all(
                "effect-boundaries",
                &mut self.effect_boundaries,
                |r| &mut r.name,
                sources,
                derived,
            ),
            name_all(
                "readonly-returns",
                &mut self.readonly_returns,
                |r| &mut r.name,
                sources,
                derived,
            ),
            name_all(
                "invalidation",
                &mut self.invalidation,
                |r| &mut r.name,
                sources,
                derived,
            ),
            name_all(
                "import-boundaries",
                &mut self.import_boundaries,
                |r| &mut r.name,
                sources,
                derived,
            ),
        ];
        // A walk table is named by its home's function, which is one value, not a list.
        for (i, rule) in self.walk_mirrors.iter_mut().enumerate() {
            if rule.name.is_empty() {
                rule.name = rule.derived_name();
                derived.insert(("walk-mirrors", i));
            }
        }
        same.into_iter().flatten().next().map_or(Ok(()), Err)
    }
}
