//! Which file of a project root holds its heki settings: the first of [`HekiConfig::FILES`] is
//! read, and the settings of another file beside it are not.

use crate::{HekiConfig, settings_files};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

const PYPROJECT: &str = "pyproject.toml";

impl HekiConfig {
    /// The configuration files of a project root, in the order heki looks for them.
    pub const FILES: [&'static str; 3] = ["heki.toml", ".heki.toml", PYPROJECT];

    /// The file a project rooted at `root` reads its configuration from: the first of
    /// [`Self::FILES`] there.
    pub fn file_in(root: &Path) -> Option<PathBuf> {
        Self::FILES
            .into_iter()
            .map(|candidate| root.join(candidate))
            .find(|p| settings_files::is_file(p))
    }
}

/// The files of [`HekiConfig::FILES`] at `root` that hold heki settings, in the order heki looks
/// for them: a `pyproject.toml` only with a key in its `[tool.heki]` table.
pub fn configurations(root: &Path) -> Vec<&'static str> {
    HekiConfig::FILES
        .into_iter()
        .filter(|name| match *name {
            PYPROJECT => holds_settings(&root.join(name)),
            name => settings_files::is_file(&root.join(name)),
        })
        .collect()
}

fn holds_settings(pyproject: &Path) -> bool {
    let table = settings_files::read(pyproject)
        .ok()
        .and_then(|text| toml::from_str::<toml::Table>(&text).ok());
    (table.as_ref())
        .and_then(|table| table.get("tool")?.get("heki")?.as_table())
        .is_some_and(|settings| !settings.is_empty())
}

/// The warning on the configurations at `root` that heki does not read because another one
/// comes before them and includes only the files `included`; `None` when it reads all of them.
pub fn unread_configurations(root: &Path, included: &[PathBuf]) -> Option<String> {
    let mut found = configurations(root);
    let known = included.iter().map(|file| settings_files::identity(file));
    let mut known: BTreeSet<PathBuf> = known.collect();
    found.retain(|name| known.insert(settings_files::identity(&root.join(name))));
    let (read, unread) = found.split_first()?;
    let named: Vec<String> = (unread.iter())
        .map(|name| match *name {
            PYPROJECT => format!("the `[tool.heki]` table of `{PYPROJECT}`"),
            name => format!("`{name}`"),
        })
        .collect();
    let of = match unread {
        [] => return None,
        [PYPROJECT] => "in that table",
        [_] => "in that file",
        _ => "in them",
    };
    Some(format!(
        "heki reads `{read}` and not {} beside it: nothing {of} is applied or checked. Keep one of them, or name the file with `--config`",
        named.join(" or ")
    ))
}
