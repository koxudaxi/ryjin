//! The one place the files that hold a run's settings are read: the configuration and the files
//! it includes, the pytest and packaging settings beside it, the Ratchet baseline and the summary
//! snapshot. They are the files of the disk, or, in a run of `--locked-config`, those of a commit.
//! A run that compares two sides reads the other one with [`reading`].

use std::cell::RefCell;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

/// The settings files of a commit.
pub trait AtCommit: Send + Sync {
    /// The text the commit has for the file at `path`, an error when it has none, and `None` for a
    /// file outside its repository.
    fn text(&self, path: &Path) -> Option<io::Result<String>>;

    /// Where `path` leads through the links of the commit.
    fn place(&self, path: &Path) -> io::Result<PathBuf>;
}

/// Where settings files are read from.
#[derive(Clone)]
pub enum Source {
    Disk,
    Commit(Arc<dyn AtCommit>),
}

thread_local! {
    /// The source of [`reading`], before that of the process.
    static READING: RefCell<Option<Source>> = const { RefCell::new(None) };
}

static AT_COMMIT: OnceLock<Arc<dyn AtCommit>> = OnceLock::new();

/// Why the first file the commit has and nothing could read was not read.
static UNREADABLE: OnceLock<String> = OnceLock::new();

/// Read the settings files `at_commit` knows from there for the rest of the process. The first
/// call decides: the settings of a run come from one place.
pub fn lock(at_commit: Arc<dyn AtCommit>) {
    AT_COMMIT.get_or_init(|| at_commit);
}

/// What `read` gives when it reads the settings files on this thread from `source`: the other
/// side of a diff, whose settings are not those of the run.
pub fn reading<T>(source: Source, read: impl FnOnce() -> T) -> T {
    let before = READING.replace(Some(source));
    let read = read();
    READING.set(before);
    read
}

/// The commit the settings files are read from, `None` when it is the disk.
fn at_commit() -> Option<Arc<dyn AtCommit>> {
    match READING.with_borrow(Clone::clone) {
        Some(Source::Disk) => None,
        Some(Source::Commit(commit)) => Some(commit),
        None => AT_COMMIT.get().cloned(),
    }
}

/// What the commit has for `path`, `None` when the settings are those of the disk.
pub fn locked(path: &Path) -> Option<io::Result<String>> {
    let text = at_commit()?.text(path)?;
    let known = [ErrorKind::NotFound, ErrorKind::InvalidData];
    let of_the_run = READING.with_borrow(Option::is_none);
    Some(text.inspect_err(|e| {
        if of_the_run && !known.contains(&e.kind()) {
            UNREADABLE.get_or_init(|| e.to_string());
        }
    }))
}

/// Why a settings file of the commit was not read, also one the run can do without: it is not
/// known to say nothing.
pub fn unreadable() -> Option<&'static str> {
    UNREADABLE.get().map(String::as_str)
}

/// The text of the settings file at `path`.
pub fn read(path: &Path) -> io::Result<String> {
    locked(path).unwrap_or_else(|| std::fs::read_to_string(path))
}

/// The settings file the command line names, unless the commit the settings are read from does
/// not have it: a change adds it, and its settings do not count yet.
pub fn known(path: Option<&Path>) -> Option<&Path> {
    path.filter(|path| !locked(path).is_some_and(|text| is_missing(&text)))
}

/// Whether there is a settings file at `path`, also one that cannot be read: reading it says why.
pub fn is_file(path: &Path) -> bool {
    locked(path).map_or_else(|| path.is_file(), |text| !is_missing(&text))
}

/// Whether there is anything at `path`: a directory in the place of a settings file is an error of
/// the run that reads it.
pub fn exists(path: &Path) -> bool {
    locked(path).map_or_else(|| path.exists(), |text| !is_missing(&text))
}

/// The one path of the settings file at `path`, through links.
pub fn identity(path: &Path) -> PathBuf {
    let place = match at_commit() {
        Some(commit) => commit.place(path),
        None => std::fs::canonicalize(path),
    };
    place.unwrap_or_else(|_| path.to_path_buf())
}

fn is_missing(text: &io::Result<String>) -> bool {
    (text.as_ref()).is_err_and(|e| e.kind() == ErrorKind::NotFound)
}
