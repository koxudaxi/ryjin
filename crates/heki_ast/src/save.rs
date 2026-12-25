//! Saving a whole file in one step.

use std::fs::{File, OpenOptions, Permissions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Replace the file at `path` with `bytes`, or make it: the bytes go to a temporary file in the
/// same directory, which is renamed over `path` once they are all on disk. A write that fails
/// (a full disk, a file size limit) removes the temporary file and leaves the file at `path` as
/// it was; a reader sees the old text or the new one, never part of one.
///
/// A symbolic link stays a link and its target gets the bytes, and the replaced file's
/// permissions carry over. A file that cannot be opened for writing is refused as a plain write
/// would refuse it, although renaming over it in a writable directory would succeed.
pub fn write_atomically(path: &Path, bytes: &[u8]) -> io::Result<()> {
    save(path, bytes, false)
}

/// Whether the owner of the file at `path` may run it, which Windows has no permission for.
pub fn may_run(path: &Path) -> bool {
    #[cfg(unix)]
    let runs = |found: Permissions| std::os::unix::fs::PermissionsExt::mode(&found) & 0o100 != 0;
    #[cfg(not(unix))]
    let runs = |_| true;
    path.metadata().is_ok_and(|found| runs(found.permissions()))
}

/// [`write_atomically`], where a script can be run as soon as it has its name: everyone who may
/// read it may then run it, unless its owner could before ([`may_run`]) and its permissions stay.
pub fn save(path: &Path, bytes: &[u8], is_script: bool) -> io::Result<()> {
    // A path that does not exist yet has no link to follow.
    let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let permissions = match OpenOptions::new().write(true).open(&target) {
        Ok(file) => Some(file.metadata()?.permissions()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    let permissions = if is_script && !may_run(&target) {
        runnable(permissions)
    } else {
        permissions
    };
    let aside = aside_path(&target);
    let saved = create_private(&aside)
        .and_then(|file| write_whole(file, bytes, permissions))
        .and_then(|()| std::fs::rename(&aside, &target));
    if saved.is_err() {
        let _ = std::fs::remove_file(&aside);
    }
    saved
}

/// `found`, the permissions of a script or `None` for a new one, with which everyone who may read
/// it may run it.
fn runnable(found: Option<Permissions>) -> Option<Permissions> {
    #[cfg(unix)]
    let found = {
        use std::os::unix::fs::PermissionsExt;
        let mode = found.map_or(0o644, |found| found.mode());
        Some(Permissions::from_mode(mode | (mode & 0o444) >> 2))
    };
    found
}

/// `.heki-<process id>-<count>.tmp` in the directory of `target`, so that the rename stays on one
/// file system, apart from the temporary file of any other save running at the same time, and
/// short whatever the length of the target's own name.
fn aside_path(target: &Path) -> PathBuf {
    static SAVES: AtomicU64 = AtomicU64::new(0);
    let n = SAVES.fetch_add(1, Ordering::Relaxed);
    let name = format!(".heki-{}-{n}.tmp", std::process::id());
    target.with_file_name(name)
}

/// A new file only its owner can read: the bytes of a private source must not be readable by
/// others in the window before the replaced file's permissions are applied, and a cache file,
/// which holds what the checked files say, stays readable by its owner only.
pub fn create_private(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

fn write_whole(mut file: File, bytes: &[u8], permissions: Option<Permissions>) -> io::Result<()> {
    file.write_all(bytes)?;
    if let Some(permissions) = permissions {
        file.set_permissions(permissions)?;
    }
    // On disk before the rename: after a crash the name holds the old bytes or all the new ones.
    file.sync_all()
}
