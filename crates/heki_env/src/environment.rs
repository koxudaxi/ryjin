//! The Python environment library types are read from (`[tool.heki.library-types]`): which
//! environment a run takes and the step that chose it, and the directories its packages are
//! installed in. Every answer comes from files and from the variables the steps name
//! (`VIRTUAL_ENV`, `CONDA_PREFIX`, `CONDA_DEFAULT_ENV`, `_CONDA_ROOT`): no interpreter is run,
//! and `PATH`, `PYTHONPATH` and the user site directory are never read, as they belong to the
//! shell more than to the project.

use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};

/// `[tool.heki.library-types]`: without `python` and `discover-python`, no environment is read.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct LibraryTypesConfig {
    /// A virtual environment or prefix directory, or a Python executable inside one, relative to
    /// the project root.
    pub python: Option<PathBuf>,
    /// Without `python`, take the first virtual environment found in the usual places.
    pub discover_python: bool,
}

/// What the command line or the editor chose for one run.
#[derive(Debug, Clone, Copy, Default)]
pub struct Choices<'a> {
    /// `--python`, or the language server's `python` initialization option: a path relative to
    /// the current directory.
    pub python: Option<&'a Path>,
    /// `--discover-python` (`true`) or `--no-discover-python` (`false`) over `discover-python`.
    pub discover: Option<bool>,
}

/// What the steps read of the process: its variables and the running executable.
#[derive(Debug, Clone, Default)]
pub struct Process {
    pub vars: Vec<(String, OsString)>,
    pub executable: Option<PathBuf>,
}

impl Process {
    pub fn current() -> Process {
        let names = [
            "VIRTUAL_ENV",
            "CONDA_PREFIX",
            "CONDA_DEFAULT_ENV",
            "_CONDA_ROOT",
        ];
        Process {
            vars: (names.iter())
                .filter_map(|name| Some(((*name).to_owned(), std::env::var_os(name)?)))
                .collect(),
            executable: std::env::current_exe().ok(),
        }
    }

    fn var(&self, name: &str) -> Option<&OsString> {
        (self.vars.iter())
            .find(|(n, value)| n == name && !value.is_empty())
            .map(|(_, value)| value)
    }
}

/// The discovery steps, in order, as `show` and the warning name them.
pub const DISCOVERY: &[&str] = &[
    "ty's `environment.python`",
    "`VIRTUAL_ENV`",
    "an active Conda or Pixi environment that is not a base environment",
    "`.venv` in the project root",
];

/// The step that chose the environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// `--python`, or the server's `python` option.
    Choice,
    /// `python` in `[tool.heki.library-types]`.
    Config,
    /// ty's `environment.python`, in this file.
    Ty(PathBuf),
    VirtualEnv,
    Conda,
    Pixi,
    ProjectVenv,
}

impl fmt::Display for Step {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Step::Choice => f.write_str("`--python` (or the editor's `python` option)"),
            Step::Config => f.write_str("`python` in `[tool.heki.library-types]`"),
            Step::Ty(file) => write!(f, "ty's `environment.python` in {}", file.display()),
            Step::VirtualEnv => f.write_str("`VIRTUAL_ENV`"),
            Step::Conda => {
                f.write_str("`CONDA_PREFIX`, a Conda environment that is not a base one")
            }
            Step::Pixi => f.write_str("`CONDA_PREFIX`, a Pixi environment"),
            Step::ProjectVenv => f.write_str("`.venv` in the project root"),
        }
    }
}

/// A directory modules are found in, in the order the import system searches them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Root {
    pub path: PathBuf,
    /// The `.pth` file that names it, `None` for a site-packages directory.
    pub pth: Option<PathBuf>,
}

/// The environment a run takes.
#[derive(Debug, Clone)]
pub struct Environment {
    pub step: Step,
    /// The environment directory: the one holding `pyvenv.cfg`, or the prefix.
    pub dir: PathBuf,
    /// The Python version `pyvenv.cfg` or the layout names (`3.12`).
    pub version: Option<String>,
    pub virtual_env: bool,
    pub roots: Vec<Root>,
    /// What was passed over or left unread, one sentence each.
    pub notes: Vec<String>,
}

impl Environment {
    /// Whether the file with `source` takes this environment: a script with inline metadata
    /// (PEP 723) does not take the project's `.venv`, which belongs to the project and not to
    /// the script.
    pub fn takes(&self, source: &str) -> bool {
        self.step != Step::ProjectVenv || !has_script_metadata(source)
    }
}

/// The outcome of [`select`].
#[derive(Debug, Clone)]
pub enum Selection {
    /// The project reads no environment.
    Off {
        /// `--python` was given, but the project reads no environment.
        choice_ignored: bool,
    },
    Found(Environment),
    /// Discovery found nothing: the steps were tried, and `notes` says what was passed over.
    Missing {
        notes: Vec<String>,
    },
}

impl Selection {
    /// The warnings a run prints for this selection.
    pub fn warnings(&self) -> Vec<String> {
        match self {
            Selection::Off {
                choice_ignored: true,
            } => vec![
                "`--python` is taken only when the project reads library types: set `python` or \
                 `discover-python = true` in `[tool.heki.library-types]`, or pass \
                 `--discover-python`"
                    .to_owned(),
            ],
            Selection::Off { .. } | Selection::Found(_) => Vec::new(),
            Selection::Missing { notes } => {
                let tried = format!(
                    "no Python environment found for library types (tried {})",
                    DISCOVERY.join(", ")
                );
                std::iter::once(tried)
                    .chain(notes.iter().cloned())
                    .collect()
            }
        }
    }
}

/// The environment of the project at `root` with `config`: `choices.python`, else `python` of
/// the configuration, else, with discovery on, the first step of [`DISCOVERY`] that finds one.
/// A path the command line or the configuration gives that is no environment is an error.
pub fn select(
    root: &Path,
    config: &LibraryTypesConfig,
    choices: Choices<'_>,
    process: &Process,
) -> Result<Selection, String> {
    let discover = choices.discover.unwrap_or(config.discover_python);
    if config.python.is_none() && !discover {
        return Ok(Selection::Off {
            choice_ignored: choices.python.is_some(),
        });
    }
    let given = match (choices.python, &config.python) {
        (Some(path), _) => Some((path.to_path_buf(), Step::Choice)),
        (None, Some(path)) => Some((root.join(path), Step::Config)),
        (None, None) => None,
    };
    if let Some((path, step)) = given {
        let found = resolve(&path, step, root).map_err(|e| format!("{}: {e}", path.display()))?;
        return Ok(Selection::Found(found));
    }
    let mut notes = Vec::new();
    for found in discovered(root, process, &mut notes) {
        let (path, step) = found;
        match resolve(&path, step, root) {
            Ok(mut env) => {
                notes.append(&mut env.notes);
                env.notes = notes;
                return Ok(Selection::Found(env));
            }
            Err(e) => notes.push(format!("{} passed over: {e}", path.display())),
        }
    }
    Ok(Selection::Missing { notes })
}

/// The candidates of the discovery steps, in order; a step that passes its candidate over says
/// why in `notes`.
fn discovered(root: &Path, process: &Process, notes: &mut Vec<String>) -> Vec<(PathBuf, Step)> {
    let mut found = Vec::new();
    if let Some((file, python)) = ty_environment(root) {
        found.push((root.join(python), Step::Ty(file)));
    }
    if let Some(venv) = process.var("VIRTUAL_ENV").map(PathBuf::from) {
        if is_tool_environment(&venv, root, process) {
            notes.push(format!(
                "`VIRTUAL_ENV` {} passed over: it holds the running heki and is outside the \
                 project (a tool environment such as pre-commit's or uvx's)",
                venv.display()
            ));
        } else {
            found.push((venv, Step::VirtualEnv));
        }
    }
    if let Some(prefix) = process.var("CONDA_PREFIX").map(PathBuf::from) {
        let pixi = prefix.join("conda-meta").join("pixi").exists();
        let base = !pixi
            && (process
                .var("CONDA_DEFAULT_ENV")
                .is_some_and(|name| name == "base" || name == "root")
                || process
                    .var("_CONDA_ROOT")
                    .is_some_and(|conda_root| same_dir(Path::new(conda_root), &prefix)));
        if base {
            notes.push(format!(
                "`CONDA_PREFIX` {} passed over: a base Conda environment is shared by every \
                 project",
                prefix.display()
            ));
        } else if !holds_python(&prefix) {
            notes.push(format!(
                "`CONDA_PREFIX` {} passed over: it holds no Python",
                prefix.display()
            ));
        } else {
            found.push((prefix, if pixi { Step::Pixi } else { Step::Conda }));
        }
    }
    let dot_venv = root.join(".venv");
    if dot_venv.is_dir() {
        found.push((dot_venv, Step::ProjectVenv));
    }
    found
}

/// ty's `environment.python`: `[environment]` of `ty.toml`, else `[tool.ty.environment]` of
/// `pyproject.toml`, in the project root.
fn ty_environment(root: &Path) -> Option<(PathBuf, String)> {
    let read = |name: &str, table: &[&str]| -> Option<(PathBuf, String)> {
        let file = root.join(name);
        let text = crate::settings_files::read(&file).ok()?;
        let parsed: toml::Table = toml::from_str(&text).ok()?;
        let mut value = &toml::Value::Table(parsed);
        for key in table {
            value = value.get(key)?;
        }
        Some((file, value.get("python")?.as_str()?.to_owned()))
    };
    read("ty.toml", &["environment"])
        .or_else(|| read("pyproject.toml", &["tool", "ty", "environment"]))
}

/// Whether `venv` is the environment heki itself runs from (pre-commit's hook environment, a
/// `uvx` or `uv tool` environment): it holds the running executable, lies outside the project,
/// and extends no other environment (`uv run --with heki` does).
fn is_tool_environment(venv: &Path, root: &Path, process: &Process) -> bool {
    let canonical = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let venv = canonical(venv);
    let holds_heki =
        (process.executable.as_deref()).is_some_and(|exe| canonical(exe).starts_with(&venv));
    let extends = read_pyvenv(&venv).is_some_and(|cfg| cfg.extends.is_some());
    holds_heki && !venv.starts_with(canonical(root)) && !extends
}

fn same_dir(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// The names in the directory `dir`, as the file system spells them: a name is matched with its
/// exact case, also on a file system that ignores case.
fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = (std::fs::read_dir(dir).into_iter().flatten().flatten())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn has_entry(dir: &Path, name: &str) -> bool {
    names_in(dir).iter().any(|n| n == name)
}

fn holds_python(prefix: &Path) -> bool {
    ["python", "python3"]
        .iter()
        .any(|n| has_entry(&prefix.join("bin"), n))
        || has_entry(prefix, "python.exe")
}

/// What `pyvenv.cfg` says, read as `site` reads it: `key = value` lines, keys in any case.
struct PyvenvCfg {
    home: Option<PathBuf>,
    version: Option<String>,
    include_system: bool,
    extends: Option<PathBuf>,
}

fn read_pyvenv(dir: &Path) -> Option<PyvenvCfg> {
    let text = std::fs::read_to_string(dir.join("pyvenv.cfg")).ok()?;
    let mut cfg = PyvenvCfg {
        home: None,
        version: None,
        include_system: false,
        extends: None,
    };
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        match key.trim().to_ascii_lowercase().as_str() {
            "home" => cfg.home = Some(PathBuf::from(value)),
            "version" | "version_info" => {
                cfg.version = cfg.version.take().or_else(|| major_minor(value));
            }
            "include-system-site-packages" => {
                cfg.include_system = value.eq_ignore_ascii_case("true");
            }
            "extends-environment" => cfg.extends = Some(PathBuf::from(value)),
            _ => {}
        }
    }
    Some(cfg)
}

fn major_minor(version: &str) -> Option<String> {
    let mut parts = version.split('.');
    let (major, minor) = (parts.next()?, parts.next()?);
    let minor: String = minor.chars().take_while(char::is_ascii_digit).collect();
    (major.chars().all(|c| c.is_ascii_digit()) && !minor.is_empty())
        .then(|| format!("{major}.{minor}"))
}

/// The environment `path` names: a directory with `pyvenv.cfg` is a virtual environment, another
/// directory a prefix (Conda, Pixi, a system install), and a file a Python executable, whose
/// environment is the directory above its `bin` or `Scripts` directory. Nothing is run, and a
/// symbolic link to the executable is taken as the path it is, not the file it names.
fn resolve(path: &Path, step: Step, project: &Path) -> Result<Environment, String> {
    let dir = if path.is_dir() {
        path.to_path_buf()
    } else if path.exists() {
        let parent = directory_above(path);
        match parent.file_name().and_then(|n| n.to_str()) {
            Some("bin" | "Scripts") => directory_above(&parent),
            _ => parent,
        }
    } else {
        return Err("no such file or directory".to_owned());
    };
    let cfg = read_pyvenv(&dir);
    let mut notes = Vec::new();
    let mut site_dirs = Vec::new();
    let version = match &cfg {
        Some(cfg) => {
            site_dirs.extend(site_packages(&dir, cfg.version.as_deref())?.1);
            if let Some(extended) = &cfg.extends {
                match site_packages(extended, cfg.version.as_deref()) {
                    Ok((_, dirs)) => site_dirs.extend(dirs),
                    Err(e) => notes.push(format!(
                        "the extended environment {} has no site-packages: {e}",
                        extended.display()
                    )),
                }
            }
            if cfg.include_system
                && let Some(home) = &cfg.home
            {
                let base = match home.file_name().and_then(|n| n.to_str()) {
                    Some("bin") => directory_above(home),
                    _ => home.clone(),
                };
                match site_packages(&base, cfg.version.as_deref()) {
                    Ok((_, dirs)) => site_dirs.extend(dirs),
                    Err(e) => notes.push(format!(
                        "the base interpreter's prefix {} has no site-packages: {e}",
                        base.display()
                    )),
                }
            }
            cfg.version.clone()
        }
        None => {
            let (version, dirs) = site_packages(&dir, prefix_version(&dir).as_deref())?;
            site_dirs.extend(dirs);
            version
        }
    };
    let roots = roots(&site_dirs, project, &mut notes);
    Ok(Environment {
        step,
        dir,
        version,
        virtual_env: cfg.is_some(),
        roots,
        notes,
    })
}

/// The directory that holds `path`. A relative path of one component (`python.exe`) has the
/// empty path as its parent, which no listing can read: it is the current directory, `.`.
fn directory_above(path: &Path) -> PathBuf {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// The Python version `conda-meta/python-<version>-<build>.json` of a Conda prefix names.
fn prefix_version(prefix: &Path) -> Option<String> {
    (names_in(&prefix.join("conda-meta")).iter())
        .find_map(|name| major_minor(name.strip_prefix("python-")?))
}

/// The site-packages directories of the environment or prefix `dir`: `Lib/site-packages` in a
/// Windows layout, else `lib/python3.X/site-packages` (or `python3.Xt`, a free-threaded build),
/// then the one under `lib64` when it is another directory. With several versions under `lib`
/// and no `version` to choose one, the layout is an error that lists them.
fn site_packages(
    dir: &Path,
    version: Option<&str>,
) -> Result<(Option<String>, Vec<PathBuf>), String> {
    let top = names_in(dir);
    if top.iter().any(|n| n == "Lib") && has_entry(&dir.join("Lib"), "site-packages") {
        return Ok((
            version.map(str::to_owned),
            vec![dir.join("Lib").join("site-packages")],
        ));
    }
    let versions: Vec<String> = (names_in(&dir.join("lib")).into_iter())
        .filter(|name| {
            name.strip_prefix("python")
                .and_then(|v| major_minor(v.trim_end_matches('t')))
                .is_some()
                && has_entry(&dir.join("lib").join(name), "site-packages")
        })
        .collect();
    let chosen: Vec<&String> = match version {
        Some(version) => (versions.iter())
            .filter(|name| {
                let v = &name["python".len()..];
                v == version || v.strip_suffix('t') == Some(version)
            })
            .collect(),
        None => versions.iter().collect(),
    };
    let name = match chosen.as_slice() {
        [] if versions.is_empty() => {
            return Err(format!(
                "no `lib/python3.X/site-packages` or `Lib/site-packages` in {}",
                dir.display()
            ));
        }
        [] => {
            return Err(format!(
                "no site-packages for Python {} (found {})",
                version.unwrap_or("?"),
                versions.join(", ")
            ));
        }
        [one] => *one,
        many => {
            return Err(format!(
                "several Python versions and none named by `pyvenv.cfg` or `conda-meta`: {}",
                many.iter()
                    .map(|n| n.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    };
    let lib = dir.join("lib").join(name).join("site-packages");
    let mut dirs = vec![lib.clone()];
    let lib64 = dir.join("lib64").join(name).join("site-packages");
    if lib64.is_dir() && !same_dir(&lib64, &lib) {
        dirs.push(lib64);
    }
    let version = name["python".len()..].trim_end_matches('t').to_owned();
    Ok((Some(version), dirs))
}

/// Each site-packages directory followed by the directories its `.pth` files name, each kept
/// once; a directory inside the project is the project's own code, not a library.
fn roots(site_dirs: &[PathBuf], project: &Path, notes: &mut Vec<String>) -> Vec<Root> {
    let project = std::fs::canonicalize(project).unwrap_or_else(|_| project.to_path_buf());
    let mut roots: Vec<Root> = Vec::new();
    let mut seen: Vec<PathBuf> = Vec::new();
    let mut keep = |path: PathBuf, pth: Option<PathBuf>, roots: &mut Vec<Root>| {
        let canonical = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        if !seen.contains(&canonical) {
            seen.push(canonical);
            roots.push(Root { path, pth });
        }
    };
    for site in site_dirs {
        keep(site.clone(), None, &mut roots);
        for name in names_in(site) {
            if name.starts_with("__editable__") && name.ends_with("_finder.py") {
                notes.push(format!(
                    "{} is an import hook of an editable install: heki runs no import hook, so \
                     the modules it maps are not found through the environment",
                    site.join(&name).display()
                ));
            }
            if !name.ends_with(".pth") || name.starts_with('.') || is_hidden(&site.join(&name)) {
                continue;
            }
            let pth = site.join(&name);
            for line in pth_lines(&pth, notes) {
                let path = site.join(line);
                if !path.is_dir() {
                    continue;
                }
                let canonical = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                if canonical.starts_with(&project) {
                    notes.push(format!(
                        "{} names {}, inside the project: its modules are the project's own",
                        pth.display(),
                        path.display()
                    ));
                    continue;
                }
                keep(path, Some(pth.clone()), &mut roots);
            }
        }
    }
    roots
}

/// The path lines of the `.pth` file `pth`, as `site` reads them without running anything. The
/// file is UTF-8 with an optional byte order mark, and its lines end with `\n`, `\r\n` or `\r`.
/// A line that starts with `#` is a comment, and one that starts with `import ` or `import` and
/// a tab runs code, so both are skipped, as are blank lines. These are judged on the line as
/// written. Any other line names a directory: its trailing whitespace is dropped and its leading
/// whitespace is part of the name. A file that is not UTF-8 is skipped with a note, because
/// `site` falls back to the locale's encoding and the output must not depend on the locale.
fn pth_lines(pth: &Path, notes: &mut Vec<String>) -> Vec<String> {
    let Ok(bytes) = std::fs::read(pth) else {
        return Vec::new();
    };
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
    let Ok(text) = std::str::from_utf8(bytes) else {
        notes.push(format!("{} is not UTF-8 and was not read", pth.display()));
        return Vec::new();
    };
    (text.split(['\n', '\r']))
        .filter(|line| {
            !line.trim().is_empty()
                && !line.starts_with('#')
                && !line.starts_with("import ")
                && !line.starts_with("import\t")
        })
        .map(|line| line.trim_end().to_owned())
        .collect()
}

/// Whether the file system marks `path` hidden, which `site` also skips a `.pth` file for.
fn is_hidden(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| hidden_flag(&meta))
}

#[cfg(target_os = "macos")]
fn hidden_flag(meta: &std::fs::Metadata) -> bool {
    use std::os::macos::fs::MetadataExt;
    const UF_HIDDEN: u32 = 0x8000;
    meta.st_flags() & UF_HIDDEN != 0
}

#[cfg(windows)]
fn hidden_flag(meta: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
    meta.file_attributes() & FILE_ATTRIBUTE_HIDDEN != 0
}

#[cfg(not(any(target_os = "macos", windows)))]
fn hidden_flag(_: &std::fs::Metadata) -> bool {
    false
}

/// Whether `source` holds an inline script metadata block (PEP 723): a `# /// script` line,
/// comment lines (`#` alone or `# ` and text), and a closing `# ///` line among them.
pub fn has_script_metadata(source: &str) -> bool {
    let mut lines = source
        .lines()
        .map(|line| line.strip_suffix('\r').unwrap_or(line));
    while lines.any(|line| line == "# /// script") {
        let mut content = false;
        for line in lines.by_ref() {
            if line == "# ///" && content {
                return true;
            }
            if line != "#" && !line.starts_with("# ") {
                break;
            }
            content = true;
        }
    }
    false
}

/// A declaration input of the environment for a top-level name: a stub package (`N-stubs`), or
/// the package or module itself when it carries `.pyi` declarations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Declarations {
    pub name: String,
    pub path: PathBuf,
    pub stub_package: bool,
}

/// The `.pyi` declarations the roots hold, one per top-level name: a stub package in any root
/// before the package itself, else the first root's `N/__init__.pyi` or `N.pyi`, by name.
pub fn declarations(roots: &[Root]) -> Vec<Declarations> {
    let mut stub_packages: Vec<Declarations> = Vec::new();
    let mut inline: Vec<Declarations> = Vec::new();
    for root in roots {
        for name in names_in(&root.path) {
            let path = root.path.join(&name);
            if let Some(stem) = name.strip_suffix("-stubs")
                && path.is_dir()
            {
                if !stub_packages.iter().any(|d| d.name == stem) {
                    stub_packages.push(Declarations {
                        name: stem.to_owned(),
                        path,
                        stub_package: true,
                    });
                }
                continue;
            }
            let stem = match name.strip_suffix(".pyi") {
                Some(stem) => Some(stem.to_owned()),
                None => (path.is_dir() && has_entry(&path, "__init__.pyi")).then(|| name.clone()),
            };
            if let Some(stem) = stem
                && !stem.contains('.')
                && !inline.iter().any(|d| d.name == stem)
            {
                inline.push(Declarations {
                    name: stem,
                    path,
                    stub_package: false,
                });
            }
        }
    }
    inline.retain(|d| !stub_packages.iter().any(|s| s.name == d.name));
    stub_packages.extend(inline);
    stub_packages.sort_by(|a, b| a.name.cmp(&b.name));
    stub_packages
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_metadata_blocks() {
        let cases = [
            ("# /// script\n# dependencies = []\n# ///\nimport x\n", true),
            ("# /// script\r\n# dependencies = []\r\n# ///\r\n", true),
            ("#!/usr/bin/env python\n# /// script\n#\n# ///\n", true),
            ("# /// script\n# ///\n", false),
            ("# /// script\n# x = 1\nimport x\n# ///\n", false),
            ("# /// pyproject\n# x = 1\n# ///\n", false),
            ("#  /// script\n# x = 1\n# ///\n", false),
            ("x = '''\n# /// scripts\n# a\n# ///\n'''\n", false),
            (
                "# /// script\n# a\n#x\n# ///\n# /// script\n# b\n# ///\n",
                true,
            ),
            ("", false),
        ];
        for (source, expected) in cases {
            assert_eq!(has_script_metadata(source), expected, "{source:?}");
        }
    }

    #[test]
    fn versions_from_configuration_values() {
        let cases = [
            ("3.12.4", Some("3.12")),
            ("3.13", Some("3.13")),
            ("3.14.0rc1", Some("3.14")),
            ("3.13t", Some("3.13")),
            ("3", None),
            ("x.12", None),
            ("", None),
        ];
        for (value, expected) in cases {
            assert_eq!(major_minor(value).as_deref(), expected, "{value:?}");
        }
    }
}
