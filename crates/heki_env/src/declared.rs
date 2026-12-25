//! What a project's `pyproject.toml` declares about the distribution it builds: its
//! dependencies, extras, and development groups, its entry points, and the import packages its
//! build backend ships. These are facts about the project, read next to `requires-python`, not
//! heki settings; a malformed entry only loses what heki reads from it.

mod uv_lock;

pub use uv_lock::{Asked, Locked};

use crate::markers::Supported;
use std::collections::{BTreeMap, BTreeSet};
use toml::{Table, Value};

/// The declarations of one `pyproject.toml` ([`Declared::of`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Declared {
    /// What installing the distribution installs: `[project] dependencies`, and the
    /// `[tool.poetry.dependencies]` that are not `optional` (`python` is none). Distribution
    /// names are normalized ([`normalize_distribution`]).
    pub dependencies: BTreeSet<String>,
    /// Per extra, what installing it adds: `[project.optional-dependencies]` and
    /// `[tool.poetry.extras]`.
    pub extras: BTreeMap<String, BTreeSet<String>>,
    /// Per development group, what only a development environment installs: PEP 735
    /// `[dependency-groups]` (an `include-group` takes in the group it names),
    /// `[tool.poetry.group.<name>.dependencies]`, and the older lists `[tool.uv]
    /// dev-dependencies`, `[tool.poetry.dev-dependencies]`, and `[tool.pdm.dev-dependencies]`
    /// (each in the group `dev`, or the one PDM names).
    pub groups: BTreeMap<String, BTreeSet<String>>,
    /// The `[project] dynamic` fields: a build backend computes them, so heki does not know
    /// them (`dependencies`, `optional-dependencies`, `scripts`, `entry-points`).
    pub dynamic: BTreeSet<String>,
    /// `[project.scripts]`, `[project.gui-scripts]`, `[project.entry-points.<group>]`, and
    /// `[tool.poetry.scripts]`.
    pub entry_points: Vec<EntryPoint>,
    /// The import packages the build backend's settings name: `[tool.setuptools] packages`,
    /// `[tool.hatch.build.targets.wheel] packages` or else `[tool.hatch.build] packages`
    /// (directories: the last component), `[tool.uv.build-backend] module-name`, and
    /// `[tool.flit.module] name`. Only the backend the project builds with is read
    /// ([`backend_tool`]), here and in the settings of setuptools below.
    pub packages: BTreeSet<String>,
    /// The project-relative directory `[tool.setuptools] package-dir` gives a package, whether
    /// the distribution ships it or not, and by the empty name the one all packages are below.
    pub package_dirs: BTreeMap<String, String>,
    /// `[tool.setuptools.packages.find]`: the packages setuptools finds and ships.
    pub packages_find: Option<PackagesFind>,
    /// `[tool.setuptools] py-modules`: the modules setuptools ships outside its packages, by
    /// dotted name ([`Self::shipped_name`]).
    pub py_modules: BTreeSet<String>,
    /// The settings list the packages or the modules that ship, or say that none does (setuptools'
    /// empty lists): the backend then looks for none itself.
    pub lists_modules: bool,
    /// The `[project]` requirements of `dependencies` and `extras`, which a `uv.lock` has to
    /// agree with.
    pub asked: BTreeSet<Asked>,
    /// `[project] requires-python`, which it has to agree with too.
    pub requires_python: Option<String>,
    /// What the `uv.lock` beside the file says, once a rule asks
    /// ([`crate::HekiConfig::read_uv_lock`]).
    pub locked: Locked,
}

/// `[tool.setuptools.packages.find]`: setuptools ships each package it finds below a searched
/// directory whose dotted name `include` matches and `exclude` does not
/// ([`Declared::shipped_name`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackagesFind {
    /// `where`: the directories it searches, project-relative POSIX paths (`.` for the
    /// project root); `["."]` by default.
    pub search: Vec<String>,
    /// Shell patterns over a package's whole dotted name, matched as Python's
    /// `fnmatch.fnmatchcase` matches them: `acme*` matches `acme.io`, `acme` does not. `["*"]`
    /// by default.
    pub include: Vec<String>,
    /// As `include`, none by default. setuptools adds `ez_setup` and `*__pycache__`.
    pub exclude: Vec<String>,
    /// A directory without an `__init__.py` is a package too (PEP 420 namespace packages);
    /// `true` by default.
    pub namespaces: bool,
}

impl PackagesFind {
    fn of(find: &Table) -> Self {
        let patterns = |key: &str, default: &[&str]| -> Vec<String> {
            match find.get(key) {
                Some(value) => strings(Some(value)).map(str::to_owned).collect(),
                None => default.iter().map(|p| (*p).to_owned()).collect(),
            }
        };
        let search = (patterns("where", &["."]).iter())
            .map(|dir| project_directory(dir))
            .collect();
        Self {
            search,
            include: patterns("include", &["*"]),
            exclude: patterns("exclude", &[]),
            namespaces: find.get("namespaces").and_then(Value::as_bool) != Some(false),
        }
    }

    /// The module name the file `rel_path` (a project-relative POSIX path) installs as when
    /// setuptools finds its package and ships it, as its walk does. The file is in a directory
    /// below a searched one, whose path from there names the package (`acme/io` is `acme.io`).
    /// No directory on the way has a `.` in its name, each holds an `__init__.py` when
    /// namespaces are not found (`holds_init`, by project-relative directory), and `include`
    /// matches the package's name while `exclude` does not.
    fn installed_name(&self, rel_path: &str, holds_init: &dyn Fn(&str) -> bool) -> Option<String> {
        self.search.iter().find_map(|dir| {
            let below = match dir.as_str() {
                "." => Some(rel_path),
                _ => (rel_path.strip_prefix(dir.as_str())).and_then(|r| r.strip_prefix('/')),
            };
            let (package_dir, file) = below?.rsplit_once('/')?;
            let parts: Vec<&str> = package_dir.split('/').collect();
            let walked = parts.iter().all(|part| !part.contains('.'))
                && (self.namespaces
                    || (1..=parts.len()).all(|n| holds_init(&join_directory(dir, &parts[..n]))));
            let package = parts.join(".");
            let matches = |patterns: &[String]| patterns.iter().any(|p| fnmatch_case(&package, p));
            let always = ["ez_setup", "*__pycache__"];
            let found = walked
                && matches(&self.include)
                && !matches(&self.exclude)
                && !always.iter().any(|p| fnmatch_case(&package, p));
            match module_stem(file)? {
                _ if !found => None,
                "__init__" => Some(package),
                stem => Some(format!("{package}.{stem}")),
            }
        })
    }

    /// The directory setuptools takes the `py-modules` from: the one searched directory other
    /// than the project root, which becomes the root of the distribution's files, else the
    /// project root.
    fn module_root(&self) -> &str {
        match self.search.as_slice() {
            [one] => one,
            _ => ".",
        }
    }
}

/// What a project's `pyproject.toml` says about the build of its distribution ([`Build::of`]):
/// whether it describes one, and what decides the files the wheel ships that heki does not
/// read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Build {
    /// The file has a `[build-system]` or a `[project]` table: it describes a distribution.
    pub declares: bool,
    /// The build backend is setuptools: `[build-system] build-backend` names it, or names no
    /// backend, and pip builds with setuptools then. setuptools also reads a `setup.cfg`
    /// ([`setup_cfg_builds`]).
    pub setuptools: bool,
    /// What decides the files the wheel ships that heki does not read: a backend other than
    /// setuptools, Hatch, uv and Flit, or a setting of one of them that is none of [`SETTINGS`].
    /// `None` when heki reads all of it.
    pub unread: Option<String>,
    /// Each project-relative directory a setting says the wheel's top-level modules are in (`.`
    /// for the project root), and the setting.
    pub roots: Vec<(&'static str, String)>,
}

/// The tool whose settings each `build-backend` entry that heki reads takes.
const BACKENDS: &[(&str, &str)] = &[
    ("setuptools.build_meta", "setuptools"),
    ("setuptools.build_meta:__legacy__", "setuptools"),
    ("hatchling.build", "hatch"),
    ("uv_build", "uv"),
    ("flit_core.buildapi", "flit"),
];

/// The tool that builds the distribution of the `pyproject.toml` parsed as `table`: pip builds
/// with setuptools where the file names no backend. `None` for a backend heki does not read.
fn backend_tool(table: &Table) -> Option<&'static str> {
    let system = table.get("build-system");
    let Some(named) = system.and_then(|s| s.get("build-backend")?.as_str()) else {
        return Some("setuptools");
    };
    (BACKENDS.iter().find(|(backend, _)| *backend == named)).map(|(_, tool)| *tool)
}

/// Each table of build settings heki reads, below `[tool]`, and its settings that heki reads or
/// that change no module of the wheel. Any other may add modules, rename them, or take them out.
const SETTINGS: [(&str, &str); 11] = [
    (
        "setuptools",
        "data-files dynamic exclude-package-data license-files package-data \
         package-dir packages platforms py-modules script-files zip-safe",
    ),
    ("setuptools.packages", "find"),
    // The directory of all packages, not of a single one.
    ("setuptools.package-dir", ""),
    (
        "setuptools.packages.find",
        "exclude include namespaces where",
    ),
    ("hatch.build", HATCH_SETTINGS),
    ("hatch.build.targets.wheel", HATCH_SETTINGS),
    ("hatch.build.hooks", "vcs version"),
    ("hatch.build.targets.wheel.hooks", "vcs version"),
    (
        "uv.build-backend",
        "data default-excludes module-name module-root namespace source-include",
    ),
    ("uv.build-backend.data", "data headers scripts"),
    ("flit", "external-data module sdist"),
];
const HATCH_SETTINGS: &str = "core-metadata-version dependencies dev-mode-dirs dev-mode-exact \
     directory extra-metadata hooks ignore-vcs macos-max-compat packages reproducible \
     require-runtime-dependencies require-runtime-features shared-data shared-scripts \
     skip-excluded-dirs strict-naming targets versions";

/// The table `path` names below `table`.
fn table_at<'t>(table: &'t Table, path: &str) -> Option<&'t Table> {
    (path.split('.')).try_fold(table, |table, key| table.get(key)?.as_table())
}

/// The first setting of `tool`, below the `[tool]` table `tools`, that heki does not read.
fn unread_setting(tools: &Table, tool: &str) -> Option<String> {
    let of_tool = |path: &str| path.split('.').next() == Some(tool);
    (SETTINGS.iter().filter(|(path, _)| of_tool(path))).find_map(|(path, read)| {
        let key =
            (table_at(tools, path)?.keys()).find(|key| !read.split(' ').any(|k| k == *key))?;
        Some(format!("`[tool.{path}] {key}`"))
    })
}

impl Build {
    /// The build of the `pyproject.toml` parsed as `table`, with the `hatch.toml` beside it
    /// (`hatch_toml`), whose `[build]` tables Hatch reads as well.
    pub fn of(table: &Table, hatch_toml: Option<&Value>) -> Self {
        let none = Table::new();
        let tools = table_at(table, "tool").unwrap_or(&none);
        let tool = backend_tool(table);
        let mut roots = Vec::new();
        let mut unread = tool.and_then(|tool| unread_setting(tools, tool));
        match tool {
            Some("setuptools") => {
                let data = table_at(tools, "setuptools.package-data").into_iter();
                let mut files = (data.flatten()).flat_map(|(_, files)| strings(Some(files)));
                // A pattern that matches a Python file ships a module.
                if files.any(|file| file.ends_with(".py") || file.ends_with('*')) {
                    unread = Some("`[tool.setuptools] package-data`".to_owned());
                }
                let root = table_at(tools, "setuptools.package-dir").and_then(|dirs| dirs.get(""));
                roots.extend(strings(root).map(|d| ("`[tool.setuptools] package-dir`", d)));
            }
            Some("uv") => {
                let root = table_at(tools, "uv.build-backend").and_then(|b| b.get("module-root"));
                roots.extend(strings(root).map(|d| ("`[tool.uv.build-backend] module-root`", d)));
            }
            Some("hatch") => {
                let packages = strings(hatch_packages(table_at(tools, "hatch")));
                let above = packages.map(|p| p.trim_end_matches('/').rsplit_once('/'));
                roots.extend(above.map(|p| ("Hatch's `packages`", p.map_or(".", |(dir, _)| dir))));
                if hatch_toml.is_some_and(|h| h.get("build").is_some()) {
                    unread = Some("`hatch.toml` `[build]`".to_owned());
                }
            }
            Some(_) => {}
            None => {
                let named = table_at(table, "build-system").and_then(|s| s.get("build-backend"));
                unread = (named.and_then(Value::as_str))
                    .map(|other| format!("the build backend `{other}`"));
            }
        }
        Self {
            declares: ["build-system", "project"].map(|key| table_at(table, key)) != [None, None],
            setuptools: tool == Some("setuptools"),
            unread,
            roots: (roots.into_iter())
                .map(|(setting, dir)| (setting, project_directory(dir)))
                .collect(),
        }
    }
}

/// Whether the text of a `setup.cfg` configures the files setuptools ships: an `[options]`
/// section (`packages`, `py_modules`, `package_dir`) or one below it
/// (`[options.packages.find]`). Other sections configure other tools.
pub fn setup_cfg_builds(text: &str) -> bool {
    (text.lines().map(str::trim_end))
        .any(|line| line == "[options]" || line.starts_with("[options."))
}

/// What a `pyproject.toml` or a `setup.py` writes to build extension modules: the settings that
/// name them, and the tools that make them.
const EXTENSION_BUILDS: &[&str] = &[
    "cffi_modules",
    "cmake",
    "cython",
    "ext-modules",
    "ext_modules",
    "extension(",
    "maturin",
    "mesonpy",
    "mypyc",
    "nanobind",
    "pybind11",
    "rust_extensions",
    "scikit-build",
    "scikit_build",
    "setuptools-rust",
    "sipbuild",
];

/// Whether the text of a `pyproject.toml` or a `setup.py` may build extension modules: it has one
/// of [`EXTENSION_BUILDS`] anywhere, also in a comment or in capitals.
pub fn builds_extension_modules(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    EXTENSION_BUILDS.iter().any(|word| text.contains(word))
}

/// The `packages` of a `[tool.hatch]` table: those of the wheel target, which Hatch takes in place
/// of the ones for every target.
fn hatch_packages(hatch: Option<&Table>) -> Option<&Value> {
    let of = |path| table_at(hatch?, path)?.get("packages");
    of("build.targets.wheel").or_else(|| of("build"))
}

/// One entry point the distribution installs.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct EntryPoint {
    /// `console_scripts` for `[project.scripts]` and `[tool.poetry.scripts]`, `gui_scripts` for
    /// `[project.gui-scripts]` (the groups the installed metadata lists them under), or the group
    /// of an `entry-points` table.
    pub group: String,
    pub name: String,
    /// The module it imports (`pkg.cli` of `pkg.cli:main`).
    pub module: String,
    /// The object it calls in that module, by its qualified name (`main` of `pkg.cli:main`,
    /// `App.run` of `pkg.cli:App.run`), or `None` for a reference naming only a module.
    pub object: Option<String>,
}

impl EntryPoint {
    /// Whether installing the distribution makes it a command: the group `console_scripts` or
    /// `gui_scripts`. Any other group names a plugin, which the host that loads it imports, with
    /// what that host installs.
    pub fn is_script(&self) -> bool {
        ["console_scripts", "gui_scripts"].contains(&self.group.as_str())
    }
}

impl Declared {
    /// The module name the file `rel_path` (a project-relative POSIX path) installs as when
    /// setuptools ships it by the `[tool.setuptools]` settings: one of the `py-modules`, or a
    /// module of a package `packages.find` finds. The file of the module `name` is `name.py`
    /// below the directory setuptools takes modules from (`package-dir`, else
    /// [`PackagesFind::module_root`]). That of `pkg.name` is in the directory of `pkg`, whose
    /// `__init__.py` setuptools ships with it, but none of the packages above. `holds_init`
    /// tells whether a directory holds an `__init__.py`.
    pub fn shipped_name(
        &self,
        rel_path: &str,
        holds_init: &dyn Fn(&str) -> bool,
    ) -> Option<String> {
        let found = || (self.packages_find.as_ref()).map_or(".", PackagesFind::module_root);
        let module = self.py_modules.iter().find_map(|module| {
            let (package, name) = module.rsplit_once('.').unwrap_or(("", module));
            let directory = (self.directory_of(package)).unwrap_or_else(|| {
                project_directory(&format!("{}/{}", found(), package.replace('.', "/")))
            });
            let is = |file: &str| rel_path == join_directory(&directory, &[file]);
            (is(&format!("{name}.py")).then_some(module.as_str()))
                .or((!package.is_empty() && is("__init__.py")).then_some(package))
        });
        (module.map(str::to_owned)).or_else(|| {
            self.packages_find
                .as_ref()?
                .installed_name(rel_path, holds_init)
        })
    }

    /// Every distribution the project declares: its dependencies, its extras', and its
    /// development groups'.
    pub fn distributions(&self) -> impl Iterator<Item = &String> {
        (self.dependencies.iter())
            .chain(self.extras.values().flatten())
            .chain(self.groups.values().flatten())
    }

    /// The directory setuptools takes `package` from: the one `package-dir` gives it, or the one
    /// it has below the package or the directory around it that `package-dir` places.
    pub fn directory_of(&self, package: &str) -> Option<String> {
        let parts: Vec<&str> = package.split('.').collect();
        (0..=parts.len()).rev().find_map(|end| {
            let dir = self.package_dirs.get(&parts[..end].join("."))?;
            let path = [&[dir.as_str()], &parts[end..]].concat().join("/");
            Some(project_directory(&path))
        })
    }

    /// The declarations of the `pyproject.toml` parsed as `table`: `None` when it has neither a
    /// `[project]` nor a `[tool.poetry]` table, where the dependencies live elsewhere
    /// (`setup.py`, `setup.cfg`) or nowhere.
    pub fn of(table: &Table) -> Option<Self> {
        let project = table.get("project").and_then(Value::as_table);
        let tool = table.get("tool").and_then(Value::as_table);
        let poetry = tool.and_then(|t| t.get("poetry")).and_then(Value::as_table);
        if project.is_none() && poetry.is_none() {
            return None;
        }
        let mut declared = Self::default();
        let requires_python = project.and_then(|p| p.get("requires-python")?.as_str());
        let supported = Supported::of(requires_python);
        let supported = supported.as_ref();
        if let Some(project) = project {
            let uv = tool.and_then(|tool| tool.get("uv")?.as_table());
            declared.read_project(project, uv, supported);
        }
        if let Some(poetry) = poetry {
            declared.read_poetry(poetry);
        }
        if let Some(groups) = table.get("dependency-groups").and_then(Value::as_table) {
            let groups = DependencyGroups::of(groups);
            for name in groups.entries.keys() {
                declared.add_group(name, groups.members(name, supported));
            }
        }
        let tool_table = |name: &str| tool.and_then(|t| t.get(name)).and_then(Value::as_table);
        // The settings of the tools the project does not build with say nothing of what ships.
        // A backend heki does not read may run any of them.
        let backend = backend_tool(table);
        let build_table =
            |name: &str| tool_table(name).filter(|_| backend.is_none_or(|tool| tool == name));
        if let Some(uv) = tool_table("uv") {
            declared.add_group("dev", requirements(uv.get("dev-dependencies"), supported));
        }
        if let Some(pdm) = tool_table("pdm").and_then(|p| p.get("dev-dependencies")) {
            for (group, list) in pdm.as_table().into_iter().flatten() {
                declared.add_group(group, requirements(Some(list), supported));
            }
        }
        let uv = build_table("uv").and_then(|uv| uv.get("build-backend")?.get("module-name"));
        declared.packages.extend(strings(uv).map(str::to_owned));
        let setuptools = build_table("setuptools");
        let packages = setuptools.and_then(|s| s.get("packages"));
        declared
            .packages
            .extend(strings(packages).map(str::to_owned));
        let moved = setuptools.and_then(|s| s.get("package-dir")?.as_table());
        declared.package_dirs = (moved.into_iter().flatten())
            .filter_map(|(package, dir)| Some((package.clone(), project_directory(dir.as_str()?))))
            .collect();
        declared.packages_find =
            (packages.and_then(|p| p.get("find")?.as_table())).map(PackagesFind::of);
        let modules = setuptools.and_then(|s| s.get("py-modules"));
        declared.py_modules = strings(modules).map(str::to_owned).collect();
        declared
            .packages
            .extend(strings(hatch_packages(build_table("hatch"))).map(|path| {
                let path = path.trim_end_matches('/');
                let name = path.rsplit('/').next().unwrap_or(path);
                // A path may also be the file of one module.
                name.strip_suffix(".py").unwrap_or(name).to_owned()
            }));
        let flit = build_table("flit").and_then(|f| f.get("module")?.get("name"));
        declared.packages.extend(strings(flit).map(str::to_owned));
        declared.lists_modules = !declared.packages.is_empty()
            || packages.is_some_and(Value::is_array)
            || modules.is_some();
        Some(declared)
    }

    fn read_project(&mut self, project: &Table, uv: Option<&Table>, supported: Option<&Supported>) {
        self.requires_python = (project.get("requires-python"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let mut asks = |by: Option<&str>, list: Option<&Value>| {
            let asked = strings(list).filter_map(|text| Asked::of(by, text, uv, supported));
            self.asked.extend(asked);
        };
        asks(None, project.get("dependencies"));
        for (extra, list) in table_entries(project.get("optional-dependencies")) {
            asks(Some(extra), Some(list));
        }
        self.dependencies
            .extend(requirements(project.get("dependencies"), supported));
        for (extra, list) in table_entries(project.get("optional-dependencies")) {
            (self
                .extras
                .entry(normalize_distribution(extra))
                .or_default())
            .extend(requirements(Some(list), supported));
        }
        self.dynamic
            .extend(strings(project.get("dynamic")).map(str::to_owned));
        for (table, group) in [
            ("scripts", "console_scripts"),
            ("gui-scripts", "gui_scripts"),
        ] {
            self.add_entry_points(group, project.get(table));
        }
        for (group, points) in table_entries(project.get("entry-points")) {
            self.add_entry_points(group, Some(points));
        }
    }

    fn read_poetry(&mut self, poetry: &Table) {
        for (name, spec) in table_entries(poetry.get("dependencies")) {
            let optional = spec.get("optional").and_then(Value::as_bool) == Some(true);
            if name != "python" && !optional {
                self.dependencies.insert(normalize_distribution(name));
            }
        }
        for (extra, names) in table_entries(poetry.get("extras")) {
            (self
                .extras
                .entry(normalize_distribution(extra))
                .or_default())
            .extend(strings(Some(names)).map(normalize_distribution));
        }
        let names = |deps: Option<&Value>| -> BTreeSet<String> {
            table_entries(deps)
                .map(|(name, _)| normalize_distribution(name))
                .collect()
        };
        self.add_group("dev", names(poetry.get("dev-dependencies")));
        for (group, table) in table_entries(poetry.get("group")) {
            self.add_group(group, names(table.get("dependencies")));
        }
        for (name, target) in table_entries(poetry.get("scripts")) {
            let reference = target.as_str().or_else(|| target.get("callable")?.as_str());
            if let Some((module, object)) = reference.and_then(entry_point_target) {
                self.entry_points.push(EntryPoint {
                    group: "console_scripts".to_owned(),
                    name: name.clone(),
                    module,
                    object,
                });
            }
        }
    }

    fn add_group(&mut self, name: &str, members: BTreeSet<String>) {
        if !members.is_empty() {
            (self.groups.entry(normalize_distribution(name)).or_default()).extend(members);
        }
    }

    fn add_entry_points(&mut self, group: &str, points: Option<&Value>) {
        for (name, reference) in table_entries(points) {
            if let Some((module, object)) = reference.as_str().and_then(entry_point_target) {
                self.entry_points.push(EntryPoint {
                    group: group.to_owned(),
                    name: name.clone(),
                    module,
                    object,
                });
            }
        }
    }
}

/// A distribution name as PEP 503 normalizes it: lowercase, each run of `-`, `_`, and `.`
/// one `-` (`Typing_Extensions` and `typing.extensions` are `typing-extensions`).
pub fn normalize_distribution(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for part in name.split(['-', '_', '.']).filter(|part| !part.is_empty()) {
        if !out.is_empty() {
            out.push('-');
        }
        out.push_str(&part.to_ascii_lowercase());
    }
    out
}

/// The distribution a PEP 508 requirement names, normalized: `requests` of
/// `requests[socks]>=2; python_version < "3.12"` and of `requests @ https://...`. `None` when
/// it starts with no name.
pub fn requirement_name(requirement: &str) -> Option<String> {
    let requirement = requirement.trim_start();
    let end = requirement
        .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))
        .unwrap_or(requirement.len());
    Some(normalize_distribution(&requirement[..end])).filter(|name| !name.is_empty())
}

/// The module an entry point reference imports and the object it names there: `pkg.cli` and
/// `main` of `pkg.cli:main`, `pkg.cli` and no object of `pkg.cli` (the extras of
/// `pkg.cli:main [extra]` aside).
fn entry_point_target(reference: &str) -> Option<(String, Option<String>)> {
    let reference = reference.split('[').next()?;
    let (module, object) = match reference.split_once(':') {
        Some((module, object)) => (module.trim(), Some(object.trim())),
        None => (reference.trim(), None),
    };
    let object = object.filter(|o| !o.is_empty()).map(str::to_owned);
    (!module.is_empty()).then(|| (module.to_owned(), object))
}

/// PEP 735 `[dependency-groups]`: the entries of each group, by its normalized name (the
/// tables of names normalizing alike are one group).
struct DependencyGroups<'t> {
    entries: BTreeMap<String, Vec<&'t Value>>,
}

impl<'t> DependencyGroups<'t> {
    fn of(groups: &'t Table) -> Self {
        let mut entries: BTreeMap<String, Vec<&'t Value>> = BTreeMap::new();
        for (name, list) in groups {
            (entries.entry(normalize_distribution(name)).or_default())
                .extend(list.as_array().into_iter().flatten());
        }
        Self { entries }
    }

    /// The members of the group `name` and of the groups it includes. Each group is read once,
    /// so an include cycle ends and groups included along several paths cost nothing more.
    fn members(&self, name: &str, supported: Option<&Supported>) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut pending = vec![normalize_distribution(name)];
        while let Some(group) = pending.pop() {
            if !seen.insert(group.clone()) {
                continue;
            }
            for entry in self.entries.get(&group).into_iter().flatten() {
                match entry {
                    Value::String(requirement) => {
                        out.extend(installed_name(requirement, supported))
                    }
                    other => pending.extend(
                        (other.get("include-group").and_then(Value::as_str))
                            .map(normalize_distribution),
                    ),
                }
            }
        }
        out
    }
}

/// The distributions an array of PEP 508 requirements names, without those whose environment
/// marker is false on every Python `supported` admits.
fn requirements(list: Option<&Value>, supported: Option<&Supported>) -> BTreeSet<String> {
    strings(list)
        .filter_map(|requirement| installed_name(requirement, supported))
        .collect()
}

/// The distribution `requirement` names, unless its marker never holds on a supported Python.
fn installed_name(requirement: &str, supported: Option<&Supported>) -> Option<String> {
    let marker = requirement_marker(requirement);
    let dropped = (supported.zip(marker)).is_some_and(|(s, marker)| s.never_holds(marker));
    requirement_name(requirement).filter(|_| !dropped)
}

/// The environment marker after the `;` of a PEP 508 requirement. In the URL form
/// (`name @ url ; marker`) the `;` must follow whitespace (PEP 508's `wsp`: a space or a tab), as
/// a URL may hold one.
fn requirement_marker(requirement: &str) -> Option<&str> {
    let at = match requirement.find('@') {
        Some(url) if requirement.find(';').is_none_or(|semi| url < semi) => requirement[url..]
            .match_indices(';')
            .map(|(i, _)| url + i)
            .find(|&semi| matches!(requirement.as_bytes()[semi - 1], b' ' | b'\t')),
        _ => requirement.find(';'),
    }?;
    Some(&requirement[at + 1..])
}

/// The directory `dir` of a `pyproject.toml` as a project-relative POSIX path: no `./` before it
/// and no `/` after it, `.` for the project root.
fn project_directory(dir: &str) -> String {
    let dir = dir.trim_end_matches('/');
    let dir = dir.strip_prefix("./").unwrap_or(dir);
    match dir {
        "" | "." => ".".to_owned(),
        dir => dir.to_owned(),
    }
}

/// The module a Python file names in its package: its name without `.py` or `.pyi`.
fn module_stem(file: &str) -> Option<&str> {
    (file.strip_suffix(".py")).or_else(|| file.strip_suffix(".pyi"))
}

/// The project-relative path of `parts` below the directory `dir` (`.` for the project root).
fn join_directory(dir: &str, parts: &[&str]) -> String {
    let below = parts.join("/");
    match dir {
        "." => below,
        dir => format!("{dir}/{below}"),
    }
}

/// Whether `name` matches the shell pattern `pattern` as Python's `fnmatch.fnmatchcase` matches
/// it, which setuptools matches package names with: `*` any text, dots too, `?` one character,
/// `[seq]` one character of the set (`a-z` a range) and `[!seq]` one outside it. A `[` without
/// its `]` is itself.
fn fnmatch_case(name: &str, pattern: &str) -> bool {
    let name: Vec<char> = name.chars().collect();
    // `reached[i]`: the pattern read so far matches the first `i` characters of the name.
    let mut reached = vec![false; name.len() + 1];
    reached[0] = true;
    for token in pattern_tokens(pattern) {
        match token {
            Token::Any => {
                for i in 1..=name.len() {
                    reached[i] |= reached[i - 1];
                }
            }
            Token::One(set) => {
                for i in (1..=name.len()).rev() {
                    reached[i] = reached[i - 1] && set.contains(name[i - 1]);
                }
                reached[0] = false;
            }
        }
    }
    reached[name.len()]
}

/// One step of a shell pattern ([`fnmatch_case`]).
enum Token {
    /// `*`.
    Any,
    One(CharSet),
}

/// The characters one step of a shell pattern takes.
enum CharSet {
    /// `?`.
    Every,
    /// `[seq]`, or `[!seq]` when `negated`: the characters of the inclusive ranges.
    Ranges {
        negated: bool,
        ranges: Vec<(char, char)>,
    },
    Is(char),
}

impl CharSet {
    fn contains(&self, c: char) -> bool {
        match self {
            Self::Every => true,
            Self::Ranges { negated, ranges } => {
                negated ^ ranges.iter().any(|&(low, high)| low <= c && c <= high)
            }
            Self::Is(own) => *own == c,
        }
    }
}

fn pattern_tokens(pattern: &str) -> Vec<Token> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        i += 1;
        tokens.push(match c {
            '*' => Token::Any,
            '?' => Token::One(CharSet::Every),
            '[' => match bracket(&chars, i) {
                Some((set, after)) => {
                    i = after;
                    Token::One(set)
                }
                None => Token::One(CharSet::Is('[')),
            },
            c => Token::One(CharSet::Is(c)),
        });
    }
    tokens
}

/// The set of a `[...]` whose text starts at `start`, past its `[`, and the index past its `]`:
/// a `!` first negates it, and a `]` first (after the `!`) is one of its characters. `None`
/// when no `]` closes it.
fn bracket(chars: &[char], start: usize) -> Option<(CharSet, usize)> {
    let negated = chars.get(start) == Some(&'!');
    let first = start + usize::from(negated);
    let mut end = first + usize::from(chars.get(first) == Some(&']'));
    while *chars.get(end)? != ']' {
        end += 1;
    }
    let items = &chars[first..end];
    let mut ranges = Vec::new();
    let mut k = 0;
    while k < items.len() {
        if items.get(k + 1) == Some(&'-') && k + 2 < items.len() {
            ranges.push((items[k], items[k + 2]));
            k += 3;
        } else {
            ranges.push((items[k], items[k]));
            k += 1;
        }
    }
    Some((CharSet::Ranges { negated, ranges }, end + 1))
}

/// The strings of an array value, or the string itself.
fn strings(value: Option<&Value>) -> impl Iterator<Item = &str> {
    let (one, many) = match value {
        Some(Value::String(s)) => (Some(s.as_str()), None),
        Some(Value::Array(items)) => (None, Some(items.iter().filter_map(Value::as_str))),
        _ => (None, None),
    };
    one.into_iter().chain(many.into_iter().flatten())
}

/// The entries of a table value.
fn table_entries(value: Option<&Value>) -> impl Iterator<Item = (&String, &Value)> {
    value.and_then(Value::as_table).into_iter().flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distribution_names_and_requirements() {
        for (name, normalized) in [
            ("requests", "requests"),
            ("Typing_Extensions", "typing-extensions"),
            ("zope.interface", "zope-interface"),
            ("a__b--c", "a-b-c"),
        ] {
            assert_eq!(normalize_distribution(name), normalized);
        }
        for (requirement, name) in [
            ("requests", Some("requests")),
            (
                "requests[socks] >= 2; python_version < '3.12'",
                Some("requests"),
            ),
            (" PyYAML>=6", Some("pyyaml")),
            ("pkg @ https://example.com/pkg.whl", Some("pkg")),
            ("@ nothing", None),
            ("", None),
        ] {
            assert_eq!(
                requirement_name(requirement).as_deref(),
                name,
                "{requirement}"
            );
        }
        for (reference, target) in [
            ("pkg.cli:main", Some(("pkg.cli", Some("main")))),
            ("pkg.cli", Some(("pkg.cli", None))),
            ("pkg.cli:main [extra]", Some(("pkg.cli", Some("main")))),
            ("pkg.cli:App.run", Some(("pkg.cli", Some("App.run")))),
            ("pkg.cli:", Some(("pkg.cli", None))),
            (":main", None),
        ] {
            let got = entry_point_target(reference);
            let got = (got.as_ref()).map(|(m, o)| (m.as_str(), o.as_deref()));
            assert_eq!(got, target, "{reference}");
        }
    }

    #[test]
    fn markers_split_from_requirements() {
        for (requirement, marker) in [
            ("requests", None),
            (
                "requests>=2; python_version < '3.12'",
                Some(" python_version < '3.12'"),
            ),
            ("pkg @ https://example.com/a;b.whl", None),
            (
                "pkg @ https://example.com/a;b.whl ; python_version < '3'",
                Some(" python_version < '3'"),
            ),
            ("pkg ; python_version < '3'", Some(" python_version < '3'")),
        ] {
            assert_eq!(requirement_marker(requirement), marker, "{requirement}");
        }
    }

    #[test]
    fn requirements_whose_marker_never_holds_are_not_declared() {
        let parse = |text: &str| Declared::of(&toml::from_str::<Table>(text).unwrap()).unwrap();
        let declared = parse(
            r#"
[project]
name = "acme"
requires-python = ">=3.12"
dependencies = ["typing-extensions; python_version < '3.12'", "tomli; python_version < '3.11' and sys_platform == 'win32'", "colorama; sys_platform == 'win32'", "six"]
[project.optional-dependencies]
old = ["tomli; python_version < '3.11'"]
[dependency-groups]
dev = ["typing-extensions", "exceptiongroup; python_version < '3.11'"]
"#,
        );
        let names = |set: &BTreeSet<String>| set.iter().cloned().collect::<Vec<_>>();
        assert_eq!(names(&declared.dependencies), ["colorama", "six"]);
        assert!(declared.extras["old"].is_empty());
        assert_eq!(names(&declared.groups["dev"]), ["typing-extensions"]);
        let declared =
            parse("[project]\nname = \"a\"\ndependencies = [\"x; python_version < '3.12'\"]\n");
        assert_eq!(names(&declared.dependencies), ["x"]);
    }

    /// `[tool.setuptools.packages.find]` with its defaults, directories written as a project
    /// may write them, and `py-modules`, by name below the one `where` directory.
    #[test]
    fn setuptools_find_and_py_modules() {
        let parse = |text: &str| {
            let text = format!("[project]\nname = \"acme\"\n{text}");
            Declared::of(&toml::from_str::<Table>(&text).unwrap()).unwrap()
        };
        let find = parse("[tool.setuptools.packages.find]\n");
        assert_eq!(
            find.packages_find,
            Some(PackagesFind {
                search: vec![".".to_owned()],
                include: vec!["*".to_owned()],
                exclude: Vec::new(),
                namespaces: true,
            })
        );
        assert!(find.packages.is_empty() && find.py_modules.is_empty());
        let full = parse(
            "[tool.setuptools]\npy-modules = [\"tool\", \"tools.cli\"]\n[tool.setuptools.packages.find]\nwhere = [\"./src/\"]\ninclude = \"acme*\"\nexclude = [\"acme.tests\"]\nnamespaces = false\n",
        );
        let found = full.packages_find.as_ref().unwrap();
        assert_eq!(
            (
                &found.search,
                &found.include,
                &found.exclude,
                found.namespaces
            ),
            (
                &vec!["src".to_owned()],
                &vec!["acme*".to_owned()],
                &vec!["acme.tests".to_owned()],
                false
            )
        );
        // Below `src`, the packages matching `acme*` but `acme.tests`, each directory with an
        // `__init__.py`.
        let holds_init = |dir: &str| dir != "src/acme/plain";
        for (path, shipped) in [
            ("src/tool.py", Some("tool")),
            ("src/tools/cli.py", Some("tools.cli")),
            ("tool.py", None),
            ("src/other.py", None),
            ("src/acme/__init__.py", Some("acme")),
            ("src/acme/io.py", Some("acme.io")),
            ("src/acme/types.pyi", Some("acme.types")),
            ("src/acme/data.json", None),
            ("src/acme/tests/test_io.py", None),
            ("src/acme/plain/x.py", None),
            ("src/other/x.py", None),
        ] {
            let name = full.shipped_name(path, &holds_init);
            assert_eq!(name.as_deref(), shipped, "{path}");
        }
        let root = parse("[tool.setuptools]\npy-modules = [\"tool\"]\n");
        assert!(root.packages_find.is_none());
        let shipped = |path: &str| root.shipped_name(path, &|_| true);
        assert_eq!(
            (shipped("tool.py").as_deref(), shipped("src/tool.py")),
            (Some("tool"), None)
        );
        // Of the packages above a module, setuptools ships only the `__init__.py` of its own.
        let dotted = parse(
            "[tool.setuptools]\npy-modules = [\"a.b.c\", \"d.e\"]\npackage-dir = { \"\" = \"src\", d = \"lib\" }\n",
        );
        for (path, name) in [
            ("src/a/b/c.py", Some("a.b.c")),
            ("src/a/b/__init__.py", Some("a.b")),
            ("src/a/__init__.py", None),
            ("src/__init__.py", None),
            ("lib/e.py", Some("d.e")),
            ("lib/__init__.py", Some("d")),
            ("src/d/e.py", None),
        ] {
            let shipped = dotted.shipped_name(path, &|_| true);
            assert_eq!(shipped.as_deref(), name, "{path}");
        }
        let several = parse(
            "[tool.setuptools.packages.find]\nwhere = [\"src\", \"lib\"]\n[tool.setuptools]\npy-modules = [\"tool\"]\n",
        );
        let shipped = |path: &str| several.shipped_name(path, &|_| true);
        assert_eq!(shipped("tool.py").as_deref(), Some("tool"));
        assert_eq!(shipped("lib/b/x.py").as_deref(), Some("b.x"));
        for (dir, normal) in [
            (".", "."),
            ("./", "."),
            ("", "."),
            ("src/", "src"),
            ("./lib", "lib"),
        ] {
            assert_eq!(project_directory(dir), normal, "{dir}");
        }
    }

    /// Package names match as `fnmatch.fnmatchcase` matches them.
    #[test]
    fn shell_patterns_match_as_python_matches_them() {
        for (name, pattern, matched) in [
            ("acme", "acme", true),
            ("acme.io", "acme", false),
            ("acme.io", "acme*", true),
            ("acme", "acme.*", false),
            ("acme.io", "acme.*", true),
            ("acme_extra", "acme*", true),
            ("acme", "*", true),
            ("", "*", true),
            ("", "?", false),
            ("ab", "a?", true),
            ("abc", "a?", false),
            ("tests", "test?", true),
            ("pkg1", "pkg[0-9]", true),
            ("pkgx", "pkg[0-9]", false),
            ("pkgx", "pkg[!0-9]", true),
            ("pkg1", "pkg[!0-9]", false),
            ("a]", "a[]]", true),
            ("ab", "a[!]]", true),
            ("a]", "a[!]]", false),
            ("a-", "a[x-]", true),
            ("a[b", "a[b", true),
            ("ab", "a[b", false),
            ("az", "a[z-a]", false),
            ("a.b.c", "*.c", true),
            ("ez_setup", "ez_setup", true),
            ("acme.__pycache__", "*__pycache__", true),
        ] {
            assert_eq!(fnmatch_case(name, pattern), matched, "{name} {pattern}");
        }
    }

    #[test]
    fn declarations_of_pyproject_tables() {
        let set = |names: &[&str]| {
            names
                .iter()
                .map(|n| (*n).to_owned())
                .collect::<BTreeSet<_>>()
        };
        let parse = |text: &str| Declared::of(&toml::from_str::<Table>(text).unwrap());
        assert_eq!(parse("[tool.ruff]\nline-length = 1\n"), None);
        let declared = parse(
            r#"
[project]
name = "acme"
dependencies = ["requests>=2", "PyYAML; sys_platform != 'win32'"]
dynamic = ["version"]
[project.optional-dependencies]
Fast = ["orjson"]
[project.scripts]
acme = "acme.cli:main"
[project.gui-scripts]
acme-gui = "acme.gui"
[project.entry-points."acme.plugins"]
csv = "acme.plugins.csv:Plugin"
broken = 1
[dependency-groups]
test = ["pytest", {include-group = "lint"}, {include-group = "test"}, 1]
lint = ["ruff"]
all = [{include-group = "test"}, {include-group = "Lint"}, {include-group = "missing"}]
[tool.uv]
dev-dependencies = ["ipython"]
build-backend = { module-name = "acme" }
[tool.pdm.dev-dependencies]
docs = ["mkdocs"]
[tool.setuptools]
packages = ["acme_tools", "acme_extra"]
[tool.hatch.build.targets.wheel]
packages = ["src/acme_hatch/", "plain"]
"#,
        )
        .unwrap();
        assert_eq!(declared.dependencies, set(&["requests", "pyyaml"]));
        assert_eq!(
            declared.extras,
            BTreeMap::from([("fast".to_owned(), set(&["orjson"]))])
        );
        assert_eq!(
            declared.groups,
            BTreeMap::from([
                ("all".to_owned(), set(&["pytest", "ruff"])),
                ("dev".to_owned(), set(&["ipython"])),
                ("docs".to_owned(), set(&["mkdocs"])),
                ("lint".to_owned(), set(&["ruff"])),
                ("test".to_owned(), set(&["pytest", "ruff"])),
            ])
        );
        assert_eq!(declared.dynamic, set(&["version"]));
        let points: Vec<(&str, &str, &str, Option<&str>)> = (declared.entry_points.iter())
            .map(|p| {
                let object = p.object.as_deref();
                (p.group.as_str(), p.name.as_str(), p.module.as_str(), object)
            })
            .collect();
        assert_eq!(
            points,
            vec![
                ("console_scripts", "acme", "acme.cli", Some("main")),
                ("gui_scripts", "acme-gui", "acme.gui", None),
                ("acme.plugins", "csv", "acme.plugins.csv", Some("Plugin")),
            ]
        );
        assert_eq!(declared.packages, set(&["acme_extra", "acme_tools"]));
        // Only the settings of the tool that builds the distribution say what ships. A backend
        // heki does not read may run each of them.
        for (backend, packages) in [
            ("setuptools.build_meta:__legacy__", &["s"][..]),
            ("hatchling.build", &["h"]),
            ("uv_build", &["u"]),
            ("flit_core.buildapi", &["f"]),
            ("own", &["f", "h", "s", "u"]),
        ] {
            let text = format!(
                "[build-system]\nbuild-backend = \"{backend}\"\n[project]\n\
                 [tool.setuptools]\npackages = [\"s\"]\npy-modules = [\"m\"]\n\
                 [tool.hatch.build]\npackages = [\"h\"]\n\
                 [tool.uv.build-backend]\nmodule-name = \"u\"\n\
                 [tool.flit.module]\nname = \"f\"\n"
            );
            let declared = parse(&text).unwrap();
            assert_eq!(declared.packages, set(packages), "{backend}");
            let setuptools = packages.contains(&"s");
            assert_eq!(!declared.py_modules.is_empty(), setuptools, "{backend}");
        }
        let poetry = parse(
            r#"
[tool.poetry]
name = "acme"
packages = [{include = "acme"}]
[tool.poetry.dependencies]
python = "^3.11"
Requests = "^2"
uvloop = {version = "*", optional = true}
[tool.poetry.extras]
speed = ["uvloop"]
[tool.poetry.dev-dependencies]
pytest = "*"
[tool.poetry.group.lint.dependencies]
ruff = "*"
[tool.poetry.scripts]
acme = "acme.cli:main"
other = {callable = "acme.other:run"}
"#,
        )
        .unwrap();
        assert_eq!(poetry.dependencies, set(&["requests"]));
        assert_eq!(
            poetry.extras,
            BTreeMap::from([("speed".to_owned(), set(&["uvloop"]))])
        );
        assert_eq!(
            poetry.groups,
            BTreeMap::from([
                ("dev".to_owned(), set(&["pytest"])),
                ("lint".to_owned(), set(&["ruff"])),
            ])
        );
        let modules: Vec<&str> = poetry
            .entry_points
            .iter()
            .map(|p| p.module.as_str())
            .collect();
        assert_eq!(modules, vec!["acme.cli", "acme.other"]);
    }
}
