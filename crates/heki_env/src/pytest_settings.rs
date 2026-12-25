//! The pytest settings in a project's files that decide which functions pytest calls with
//! fixtures and which files hold tests (assumption R9: pytest runs with the configuration in the
//! project's files; options from the command line and the environment are not read).

use crate::{ini, settings_files};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use std::path::Path;

/// The files pytest reads its settings from at the project root, in the order it looks for them,
/// with the section that holds them (`pyproject.toml` is read as TOML: `[tool.pytest.ini_options]`,
/// or `[tool.pytest]` of pytest 9; `pytest.toml` and `.pytest.toml` of pytest 9 are TOML with a
/// `[pytest]` table).
pub const PYTEST_SETTINGS_FILES: &[(&str, &str)] = &[
    ("pytest.toml", "pytest"),
    (".pytest.toml", "pytest"),
    ("pytest.ini", "pytest"),
    (".pytest.ini", "pytest"),
    ("pyproject.toml", "tool.pytest"),
    ("tox.ini", "pytest"),
    ("setup.cfg", "tool:pytest"),
];

/// The settings that change default discovery.
const DISCOVERY_KEYS: &[&str] = &["python_files", "python_classes", "python_functions"];

/// The entries of one pytest settings section: each key with its value as arguments (a string
/// split like a shell does, or the strings of a TOML array), `None` for a TOML value of another
/// type.
type Entries = Vec<(String, Option<Vec<String>>)>;

/// Whether a pytest settings file at `root` changes default discovery or loads plugins
/// (`python_files`, `python_classes`, `python_functions`, an `addopts` with `-p`), which heki
/// does not read for fixtures. pytest uses the first file it finds; every one is read, so a file
/// pytest skips can only make heki tell less.
pub fn pytest_discovery_open(root: &Path) -> bool {
    PYTEST_SETTINGS_FILES.iter().any(|(file, section)| {
        settings_files::read(&root.join(file))
            .ok()
            .and_then(|text| section_in(file, section, &text))
            .is_some_and(|entries| discovery_open(&entries))
    })
}

fn discovery_open(entries: &Entries) -> bool {
    entries.iter().any(|(key, value)| {
        DISCOVERY_KEYS.contains(&key.as_str())
            || key == "addopts"
                && value
                    .as_ref()
                    .is_none_or(|options| options.iter().any(|o| loads_plugin(o)))
    })
}

/// Whether the settings file pytest uses at `root` turns off collecting the functions and
/// classes a test file imports (`collect_imported_tests = false`).
pub fn pytest_skips_imported_tests(root: &Path) -> bool {
    let entries = settings_in_use(root).unwrap_or_default();
    entries.iter().any(|(key, value)| {
        key == "collect_imported_tests"
            && value.as_deref().is_some_and(|words| {
                // pytest reads the value as a boolean (`_strtobool`).
                let falsy = ["n", "no", "f", "false", "off", "0"];
                matches!(words, [word] if falsy.contains(&word.to_ascii_lowercase().as_str()))
            })
    })
}

/// The section of the settings file pytest uses at `root`: the first file of
/// [`PYTEST_SETTINGS_FILES`] that has the section, where a dedicated pytest file (`pytest.toml`,
/// `.pytest.toml`, `pytest.ini`, `.pytest.ini`) counts even without it (an empty section).
fn settings_in_use(root: &Path) -> Option<Entries> {
    PYTEST_SETTINGS_FILES.iter().find_map(|(file, section)| {
        let text = settings_files::read(&root.join(file)).ok()?;
        section_in(file, section, &text).or_else(|| (file.contains("pytest.")).then(Vec::new))
    })
}

/// The section `section` of the settings file `file` with the text `text`; `None` when the file
/// has no such section.
fn section_in(file: &str, section: &str, text: &str) -> Option<Entries> {
    if file == "pyproject.toml" {
        pyproject_section(text)
    } else if file.ends_with(".toml") {
        toml_entries(&toml::from_str::<toml::Table>(text).ok()?, section)
    } else {
        ini_section(text, section)
    }
}

/// `[tool.pytest]` (pytest 9) or `[tool.pytest.ini_options]` of a `pyproject.toml`. pytest takes
/// the native table only when it has keys besides `ini_options`, so an empty `[tool.pytest]`
/// leaves the choice to the files after it.
fn pyproject_section(text: &str) -> Option<Entries> {
    let table = toml::from_str::<toml::Table>(text).ok()?;
    let pytest = table.get("tool")?.get("pytest")?.as_table()?;
    let mut native = pytest
        .iter()
        .filter(|(key, _)| *key != "ini_options")
        .peekable();
    if native.peek().is_some() {
        return Some(entries_of(native));
    }
    Some(entries_of(pytest.get("ini_options")?.as_table()?.iter()))
}

/// The `[pytest]` table of a `pytest.toml`.
fn toml_entries(table: &toml::Table, section: &str) -> Option<Entries> {
    Some(entries_of(table.get(section)?.as_table()?.iter()))
}

/// The entries of a TOML table. The settings pytest reads as arguments (`python_files`,
/// `testpaths`, `addopts`) keep each array element whole and split a string like a shell does.
fn entries_of<'a>(section: impl Iterator<Item = (&'a String, &'a toml::Value)>) -> Entries {
    let strings = |value: &toml::Value| match value {
        toml::Value::String(s) => Some(shell_words(s)),
        toml::Value::Boolean(b) => Some(vec![b.to_string()]),
        toml::Value::Array(items) => Some(
            (items.iter())
                .filter_map(|i| i.as_str().map(str::to_owned))
                .collect(),
        ),
        _ => None,
    };
    section.map(|(k, v)| (k.clone(), strings(v))).collect()
}

/// `shlex.split` of Python (POSIX rules), which pytest applies to a string setting of an
/// argument type: whitespace separates words, a backslash quotes the next character (inside
/// double quotes only `"` and `\`), and quotes group. A string it cannot split (an open quote)
/// is split at whitespace.
fn shell_words(text: &str) -> Vec<String> {
    split_posix(text).unwrap_or_else(|| text.split_whitespace().map(str::to_owned).collect())
}

/// The words of `text`, or `None` when a quote or a backslash is left open.
fn split_posix(text: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut word = None::<String>;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() => words.extend(word.take()),
            '\'' => {
                let current = word.get_or_insert_default();
                while let Some(c) = Some(chars.next()?).filter(|c| *c != '\'') {
                    current.push(c);
                }
            }
            '"' => {
                let current = word.get_or_insert_default();
                while let Some(c) = Some(chars.next()?).filter(|c| *c != '"') {
                    if c != '\\' {
                        current.push(c);
                        continue;
                    }
                    let escaped = chars.next()?;
                    if !matches!(escaped, '"' | '\\') {
                        current.push(c);
                    }
                    current.push(escaped);
                }
            }
            '\\' => word.get_or_insert_default().push(chars.next()?),
            c => word.get_or_insert_default().push(c),
        }
    }
    words.extend(word);
    Some(words)
}

/// The section `section` of an ini file, each value split into arguments.
fn ini_section(text: &str, section: &str) -> Option<Entries> {
    let options = ini::iniconfig_section(text, section)?;
    let arguments = |lines: Vec<String>| Some(shell_words(&lines.join("\n")));
    Some(
        (options
            .into_iter()
            .map(|(key, lines)| (key, arguments(lines))))
        .collect(),
    )
}

/// Whether pytest options load or disable a plugin: `-p name`, `-pname`, or `-p no:name` (a
/// disabled plugin of pytest's own takes its fixtures away).
fn loads_plugin(options: &str) -> bool {
    options
        .split_whitespace()
        .any(|o| o == "-p" || (o.starts_with("-p") && !o.starts_with("--")))
}

/// The files the project's pytest settings name as test files: the `python_files` patterns of
/// the settings file pytest uses, below its `testpaths` when it sets them. pytest's own default
/// names are not in it (`heki_effect::code_kind` adds them).
#[derive(Debug, Clone, Default)]
pub struct TestFiles {
    python_files: Vec<String>,
    testpaths: Vec<String>,
    /// The patterns without a `/`, matched against the file name.
    names: GlobSet,
    /// The patterns with a `/`, matched against the end of the path.
    paths: GlobSet,
    below: GlobSet,
}

impl PartialEq for TestFiles {
    fn eq(&self, other: &Self) -> bool {
        (&self.python_files, &self.testpaths) == (&other.python_files, &other.testpaths)
    }
}

impl Eq for TestFiles {}

impl TestFiles {
    /// The test files of the settings file pytest uses at `root`.
    pub fn read(root: &Path) -> Self {
        let entries = settings_in_use(root).unwrap_or_default();
        let words = |key: &str| -> Vec<String> {
            (entries.iter())
                .filter(|(k, _)| k == key)
                .filter_map(|(_, value)| value.as_ref())
                .flatten()
                .cloned()
                .collect()
        };
        Self::new(words("python_files"), words("testpaths"))
    }

    /// The `python_files` patterns and the `testpaths` the settings give: everything the
    /// matching depends on, in a form that compares and prints stably.
    pub fn settings(&self) -> (&[String], &[String]) {
        (&self.python_files, &self.testpaths)
    }

    fn new(python_files: Vec<String>, testpaths: Vec<String>) -> Self {
        // pytest matches a pattern with a separator against the absolute path, after a leading
        // `*/`, and `*` crosses separators there (`fnmatch`).
        let glob = |pattern: &str, literal_separator: bool| {
            GlobBuilder::new(pattern)
                .literal_separator(literal_separator)
                .build()
                .ok()
        };
        let set = |globs: &mut dyn Iterator<Item = globset::Glob>| {
            let mut builder = GlobSetBuilder::new();
            globs.for_each(|g| {
                builder.add(g);
            });
            builder.build().unwrap_or_default()
        };
        let (with_separator, plain): (Vec<&String>, Vec<&String>) =
            python_files.iter().partition(|p| p.contains('/'));
        let names = set(&mut plain.iter().filter_map(|p| glob(p, false)));
        let paths =
            set(&mut (with_separator.iter()).filter_map(|p| glob(&format!("*/{p}"), false)));
        let dirs: Vec<&str> = (testpaths.iter())
            .map(|t| t.trim_start_matches("./").trim_end_matches('/'))
            .collect();
        // A test path at the root (`.`) leaves every file below it.
        let testpaths = if dirs.iter().any(|d| d.is_empty() || *d == ".") {
            Vec::new()
        } else {
            dirs.into_iter().map(str::to_owned).collect()
        };
        let below = set(&mut testpaths.iter().filter_map(|t| glob(t, true)));
        Self {
            python_files,
            testpaths,
            names,
            paths,
            below,
        }
    }

    /// Whether the project file `rel_path` (POSIX, relative to the project root) is one of them.
    pub fn contains(&self, rel_path: &str) -> bool {
        if self.python_files.is_empty() {
            return false;
        }
        let name = rel_path.rsplit('/').next().unwrap_or(rel_path);
        let named = self.names.is_match(name) || self.paths.is_match(format!("/{rel_path}"));
        let mut places = (rel_path.match_indices('/').map(|(i, _)| &rel_path[..i]))
            .chain(std::iter::once(rel_path));
        named && (self.testpaths.is_empty() || places.any(|place| self.below.is_match(place)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pyproject_open(text: &str) -> bool {
        pyproject_section(text).is_some_and(|entries| discovery_open(&entries))
    }

    fn ini_open(text: &str, section: &str) -> bool {
        ini_section(text, section).is_some_and(|entries| discovery_open(&entries))
    }

    fn test_files(python_files: &str, testpaths: &str) -> TestFiles {
        let words = |s: &str| s.split_whitespace().map(str::to_owned).collect();
        TestFiles::new(words(python_files), words(testpaths))
    }

    #[test]
    fn configured_test_files() {
        let cases: &[(&str, &str, &str, bool)] = &[
            ("tests.py test_*.py", "", "app/tests.py", true),
            ("tests.py test_*.py", "", "app/contests.py", false),
            ("check_*.py", "", "check_io.py", true),
            ("*.py", "tests", "tests/unit/models.py", true),
            ("*.py", "tests", "app/models.py", false),
            ("*.py", "src/*/tests", "src/app/tests/models.py", true),
            ("*.py", "./tests/ .", "app/models.py", true),
            ("*.py", "tests/test_io.py", "tests/test_io.py", true),
            ("suite/*_spec.py", "", "pkg/suite/io_spec.py", true),
            ("suite/*_spec.py", "", "pkg/io_spec.py", false),
            ("", "tests", "tests/test_io.py", false),
        ];
        for (python_files, testpaths, path, expected) in cases {
            assert_eq!(
                test_files(python_files, testpaths).contains(path),
                *expected,
                "{python_files} {testpaths} {path}"
            );
        }
        assert_eq!(test_files("a.py", "t"), test_files("a.py", "t"));
        assert_ne!(test_files("a.py", "t"), test_files("a.py", ""));
    }

    #[test]
    fn settings_sections() {
        let words = |entries: Option<Entries>| -> Vec<(String, Vec<String>)> {
            (entries.unwrap().into_iter())
                .map(|(k, v)| (k, v.unwrap_or_default()))
                .collect()
        };
        assert_eq!(
            words(ini_section(
                "[pytest]\npython_files =\n    tests.py\n    test_*.py\n; note\ntestpaths: tests\n",
                "pytest"
            )),
            [
                (
                    "python_files".into(),
                    vec!["tests.py".into(), "test_*.py".into()]
                ),
                ("testpaths".into(), vec!["tests".into()]),
            ]
        );
        assert_eq!(ini_section("[other]\npython_files = x\n", "pytest"), None);
        assert!(ini_section("[pytest] # discovery\npython_files = x\n", "pytest").is_some());
        assert!(ini_section("[pytest];c\n", "pytest").is_some());
        assert_eq!(
            words(toml_entries(
                &toml::from_str("[pytest]\npython_files = [\"a.py\"]\n").unwrap(),
                "pytest"
            )),
            [("python_files".into(), vec!["a.py".into()])]
        );
        assert_eq!(
            words(pyproject_section(
                "[tool.pytest]\npython_files = [\"tests.py\", 1]\ntestpaths = \"tests\"\n"
            )),
            [
                ("python_files".into(), vec!["tests.py".into()]),
                ("testpaths".into(), vec!["tests".into()]),
            ]
        );
        assert_eq!(pyproject_section("[tool]\npytest = 1\n"), None);
        assert_eq!(pyproject_section("[tool.pytest]\n"), None);
        assert!(pyproject_section("[tool.pytest.ini_options]\n").is_some());
        assert!(pyproject_section("[tool.pytest]\nx = 1\n[tool.pytest.ini_options]\n").is_some());
        assert_eq!(
            words(ini_section(
                "[pytest]\ntestpaths =\n    [ab]\n[ pytest ]\n[tool:pytest]\n",
                "pytest"
            )),
            [("testpaths".into(), vec!["[ab]".into()])]
        );
        assert_eq!(ini_section(" [pytest]\n", "pytest"), None);
        assert_eq!(
            words(ini_section("[pytest]\ntestpaths = a\n[open\n", "pytest")),
            [("testpaths".into(), vec!["a".into(), "[open".into()])]
        );
        assert_eq!(ini_section("[ pytest ]\n", "pytest"), None);
        assert_eq!(
            words(pyproject_section(
                "[tool.pytest]\npython_files = [\"check *.py\"]\n"
            )),
            [("python_files".into(), vec!["check *.py".into()])]
        );
    }

    #[test]
    fn shell_words_split_like_shlex() {
        let cases: &[(&str, &[&str])] = &[
            ("a b\n c", &["a", "b", "c"]),
            ("\"check *.py\" 'x y' z", &["check *.py", "x y", "z"]),
            ("a\\ b \"q\\\"r\" \"s\\t\"", &["a b", "q\"r", "s\\t"]),
            ("''", &[""]),
            ("a'b c'd", &["ab cd"]),
            ("\"open x", &["\"open", "x"]),
            ("a\\", &["a\\"]),
            ("'open", &["'open"]),
            ("\"open\\", &["\"open\\"]),
        ];
        for (text, expected) in cases {
            assert_eq!(shell_words(text), *expected, "{text}");
        }
        assert_eq!(pyproject_section("not toml ["), None);
    }

    #[test]
    fn settings_that_change_discovery() {
        assert!(pyproject_open(
            "[tool.pytest.ini_options]\npython_files = [\"check_*.py\"]\n"
        ));
        assert!(pyproject_open(
            "[tool.pytest]\naddopts = [\"-p\", \"xdist\"]\n"
        ));
        assert!(pyproject_open(
            "[tool.pytest.ini_options]\naddopts = \"-ra -pxdist\"\n"
        ));
        assert!(!pyproject_open(
            "[tool.pytest.ini_options]\naddopts = \"-ra --strict-markers\"\n"
        ));
        assert!(!pyproject_open("[project]\nname = \"a\"\n"));
        // An `addopts` that is no string or list of them may load anything.
        assert!(pyproject_open("[tool.pytest.ini_options]\naddopts = 1\n"));
        assert!(ini_open("[pytest]\npython_classes = Check\n", "pytest"));
        assert!(ini_open(
            "[pytest]\naddopts =\n    -ra\n    -p myplugin\n",
            "pytest"
        ));
        assert!(!ini_open(
            "[pytest]\naddopts = -ra\n[other]\npython_files = x\n",
            "pytest"
        ));
        assert!(ini_open(
            "[tool:pytest]\npython_functions = check\n",
            "tool:pytest"
        ));
        assert!(!ini_open(
            "[tool:pytest]\ntestpaths = tests\n",
            "tool:pytest"
        ));
    }
}
