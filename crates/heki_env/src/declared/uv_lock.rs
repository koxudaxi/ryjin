//! What an installation of the project that follows its `uv.lock` installs without extras and
//! development groups. The answer holds at least what any such installation has: every version the
//! lock has of a distribution counts, and every environment marker counts as true.

use super::{Declared, installed_name, normalize_distribution, requirement_marker, table_entries};
use crate::markers::{Conditions, Supported};
use crate::{HekiConfig, settings_files};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// What the `uv.lock` beside the `pyproject.toml` says ([`HekiConfig::read_uv_lock`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Locked {
    /// No rule asked for it.
    #[default]
    Unread,
    /// Nothing heki can use: there is no lock, uv wrote it in a format heki does not know, it is
    /// not the project's, or the requirements in `pyproject.toml` changed since.
    Unknown,
    /// The distributions the project's dependencies install, themselves included, normalized.
    Installs(BTreeSet<String>),
}

/// A requirement of a project as uv resolves it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Asked {
    /// The extra of the project that lists it, normalized; `None` for a dependency.
    by: Option<String>,
    /// The distribution, normalized.
    name: String,
    /// `None` when heki cannot compare them with those of another requirement.
    terms: Option<Terms>,
}

/// What a requirement asks of its distribution.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Terms {
    /// The extras, normalized.
    extras: BTreeSet<String>,
    /// The clauses of the version specifier, without spaces.
    versions: BTreeSet<String>,
    marker: Conditions,
}

/// The settings of `[tool.uv]` that change what uv resolves for the requirements of any project,
/// itself included.
const RESOLUTION: &str = "constraint-dependencies dependency-metadata environments \
     exclude-dependencies override-dependencies required-environments";

impl Asked {
    /// The PEP 508 requirement `text`, listed by the extra `by`, in a project with the settings `uv`
    /// (`[tool.uv]`), which may take its distribution from another place; `None` when it installs
    /// nothing on a Python `supported` admits.
    pub(super) fn of(
        by: Option<&str>,
        text: &str,
        uv: Option<&toml::Table>,
        supported: Option<&Supported>,
    ) -> Option<Self> {
        let name = installed_name(text, supported)?;
        let mut sources = table_entries(uv.and_then(|uv| uv.get("sources")));
        let resolved_as_written = !sources.any(|(of, _)| normalize_distribution(of) == name)
            && !uv.is_some_and(|uv| RESOLUTION.split(' ').any(|key| uv.contains_key(key)));
        let marker = requirement_marker(text);
        // A URL, an extra, which uv writes for the list of one, and a Python uv picked.
        let is_open = text.contains('@')
            || marker.is_some_and(|m| {
                m.contains("extra") || supported.is_none() && m.contains("python_")
            });
        let text = &text[..text.len() - marker.map_or(0, |marker| marker.len() + 1)];
        let (head, versions) =
            text.split_at(text.find(['<', '>', '=', '!', '~']).unwrap_or(text.len()));
        let extras = head.split_once('[').map_or("", |(_, extras)| extras);
        let terms = Conditions::of(marker.unwrap_or_default()).map(|marker| Terms {
            extras: (extras.split([',', ']', '(']).map(str::trim))
                .filter(|extra| !extra.is_empty())
                .map(normalize_distribution)
                .collect(),
            versions: clauses(versions.trim_end().trim_end_matches(')')),
            marker,
        });
        Some(Self {
            by: by.map(normalize_distribution),
            name,
            terms: terms.filter(|_| resolved_as_written && !is_open),
        })
    }

    /// The requirement uv read from a `pyproject.toml`, `read`. uv writes the extra that lists it as
    /// `extra == 'redis'`, joined to its marker.
    fn read(read: &Read) -> Self {
        let by = read.marker.split_once("extra == '").map(|(_, extra)| extra);
        let terms = Conditions::of(&read.marker).map(|marker| Terms {
            extras: read.extras.clone(),
            versions: clauses(&read.specifier),
            marker,
        });
        Self {
            by: by.and_then(|by| Some(by.split_once('\'')?.0.to_owned())),
            name: read.name.clone(),
            terms: terms.filter(|_| read.source.is_empty()),
        }
    }

    /// The requirement on the Pythons `supported` admits; `None` when heki cannot compare it.
    fn within(&self, supported: Option<&Supported>) -> Option<Self> {
        let mut asked = self.clone();
        let terms = asked.terms.as_mut()?;
        terms.marker = terms.marker.clone().within(supported);
        Some(asked)
    }
}

/// The clauses of a version specifier, without spaces.
fn clauses(specifier: &str) -> BTreeSet<String> {
    let clauses = specifier.split(',').map(|clause| clause.replace(' ', ""));
    clauses.filter(|clause| !clause.is_empty()).collect()
}

// A field the lock lacks is empty: heki then finds no entry to follow, or no version it knows.
#[derive(Default, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
struct Lock {
    version: u32,
    requires_python: Option<String>,
    /// The environments it is limited to.
    supported_markers: Vec<String>,
    /// The settings of `[tool.uv]` it was resolved with, among others.
    manifest: toml::Table,
    #[serde(rename = "package")]
    packages: Vec<Package>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
struct Package {
    name: String,
    /// Where uv takes it from: `{ editable = "." }` is the project itself.
    source: toml::Table,
    dependencies: Vec<Requirement>,
    optional_dependencies: BTreeMap<String, Vec<Requirement>>,
    metadata: Metadata,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
struct Metadata {
    /// The requirements of the project as uv read them from `pyproject.toml`.
    requires_dist: Vec<Read>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Requirement {
    name: String,
    extra: Vec<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Read {
    name: String,
    extras: BTreeSet<String>,
    marker: String,
    specifier: String,
    /// Where uv takes the distribution from: a URL, or a place `[tool.uv.sources]` names.
    #[serde(flatten)]
    source: toml::Table,
}

impl HekiConfig {
    /// Read [`Declared::locked`] from the `uv.lock` in the project root `root`, for a project
    /// that declares extras: only there does a rule ask for it. The file is read once.
    pub fn read_uv_lock(&mut self, root: &Path) {
        let own = self.project_name.as_deref().map(normalize_distribution);
        let asks = |d: &&mut Declared| d.locked == Locked::Unread && !d.extras.is_empty();
        let Some(declared) = self.declared.as_mut().filter(asks) else {
            return;
        };
        declared.locked = settings_files::read(&root.join("uv.lock"))
            .ok()
            .zip(own)
            .and_then(|(text, own)| installed_by(&text, &own, declared))
            .map_or(Locked::Unknown, Locked::Installs);
    }

    /// The path of the `uv.lock` of the project at `root`, there or not, when
    /// [`Self::read_uv_lock`] asked for it: a change of the file may change a report.
    pub fn uv_lock_asked(&self, root: &Path) -> Option<PathBuf> {
        let declared = self.declared.as_ref()?;
        (declared.locked != Locked::Unread).then(|| root.join("uv.lock"))
    }
}

/// What the lock `text` installs with the project `own`, itself left out. `None` when heki does
/// not know the format, when the lock has no entry of a project of the name in its own
/// directory or names a package it does not hold, or when the requirements uv read are not the
/// ones `declared` has.
fn installed_by(text: &str, own: &str, declared: &Declared) -> Option<BTreeSet<String>> {
    let lock: Lock = toml::from_str(&without_files(text)).ok()?;
    let mut packages: BTreeMap<&str, Vec<&Package>> = BTreeMap::new();
    for package in &lock.packages {
        packages.entry(&package.name).or_default().push(package);
    }
    let entry = (packages.get(own)?.iter()).find(|package| {
        let from = |key: &&str| package.source.get(*key).and_then(|d| d.as_str()) == Some(".");
        ["editable", "virtual", "directory"].iter().any(from)
    })?;
    if lock.version != 1 || !is_current(&lock, entry, declared) {
        return None;
    }
    let mut asked = BTreeSet::from([(own, None)]);
    let mut next = vec![(own, None)];
    while let Some((name, extra)) = next.pop() {
        for package in packages.get(name)? {
            let required = match extra {
                None => Some(&package.dependencies),
                Some(extra) => package.optional_dependencies.get(extra),
            };
            for requirement in required.into_iter().flatten() {
                let extras = requirement.extra.iter().map(|extra| Some(extra.as_str()));
                let asks = [None].into_iter().chain(extras);
                let asks = asks.map(|extra| (requirement.name.as_str(), extra));
                next.extend(asks.filter(|asks| asked.insert(*asks)));
            }
        }
    }
    let names = asked.into_iter().map(|(name, _)| name);
    Some(names.filter(|n| *n != own).map(str::to_owned).collect())
}

/// The lock `text` without the files of its packages, which are most of a lock and take most of the
/// time to parse: uv writes each source archive and each wheel on a line of its own.
fn without_files(text: &str) -> String {
    let is_file = |line: &str| {
        let line = line.trim();
        (line.starts_with("{ url = ") && line.ends_with("},"))
            || (line.starts_with("sdist = {") && line.ends_with('}'))
    };
    (text.split_inclusive('\n').filter(|line| !is_file(line))).collect()
}

/// Whether uv resolved what `declared` has for the project of `entry`: the same Python versions
/// and the same dependencies, and, when one of them is an extra of the project itself, the same
/// lists of the extras.
fn is_current(lock: &Lock, entry: &Package, declared: &Declared) -> bool {
    let supported = Supported::of(lock.requires_python.as_deref());
    let supported = supported.as_ref();
    let never = |marker: &str| supported.is_some_and(|s| s.never_holds(marker));
    let of_extras = declared.dependencies.contains(&entry.name);
    // `None` when heki cannot compare one of them.
    let compared = |asked: &mut dyn Iterator<Item = Asked>| -> Option<BTreeSet<Asked>> {
        let asked = asked.filter(|asked| of_extras || asked.by.is_none());
        asked.map(|asked| asked.within(supported)).collect()
    };
    let resolved = (entry.metadata.requires_dist.iter()).filter(|r| !never(&r.marker));
    let resolved = compared(&mut resolved.map(Asked::read));
    // Without `requires-python`, uv takes the Python it ran on.
    let written_for = declared.requires_python.as_deref();
    (written_for.is_none() || Supported::of(written_for).as_ref() == supported)
        && lock.supported_markers.is_empty()
        && !("constraints dependency-metadata excludes overrides".split(' '))
            .any(|key| lock.manifest.contains_key(key))
        && resolved.is_some()
        && resolved == compared(&mut declared.asked.iter().cloned())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A run that asks again takes what the first reading said: the lock is not read twice.
    #[test]
    fn a_lock_is_read_once() {
        let root = std::env::temp_dir().join(format!("heki-lock-once-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let lock = root.join("uv.lock");
        let entry = "version = 1\n[[package]]\nname = \"acme\"\nsource = { virtual = \".\" }\n";
        std::fs::write(&lock, entry).unwrap();
        let project =
            "[project]\nname = \"acme\"\n[project.optional-dependencies]\nredis = [\"redis\"]\n";
        let mut cfg = HekiConfig {
            project_name: Some("acme".to_owned()),
            declared: Declared::of(&toml::from_str(project).unwrap()),
            ..HekiConfig::default()
        };
        cfg.read_uv_lock(&root);
        std::fs::remove_dir_all(&root).unwrap();
        let read = |cfg: &HekiConfig| cfg.declared.as_ref().unwrap().locked.clone();
        assert_eq!(read(&cfg), Locked::Installs(BTreeSet::new()));
        cfg.read_uv_lock(&root);
        assert_eq!(read(&cfg), Locked::Installs(BTreeSet::new()));
    }
}
