//! Shared `.ryjin_cache` directory initialization and atomic file persistence helpers.

use anyhow::Result;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

const GITIGNORE_CONTENT: &[u8] = b"*\n";
const CACHEDIR_TAG_CONTENT: &[u8] =
    b"Signature: 8a477f597d28d172789f06886806bc55\n# Created by ryjin.\n";

fn create_if_missing(path: &Path, content: &[u8]) {
    if let Ok(mut file) = OpenOptions::new().write(true).create_new(true).open(path) {
        let _ = file.write_all(content);
    }
}

/// Ensure `<root>/.ryjin_cache` exists along with `.gitignore` and `CACHEDIR.TAG` markers.
pub fn ensure_ryjin_cache_dir(root: &Path) -> PathBuf {
    let dir = root.join(".ryjin_cache");
    let _ = std::fs::create_dir_all(&dir);
    create_if_missing(&dir.join(".gitignore"), GITIGNORE_CONTENT);
    create_if_missing(&dir.join("CACHEDIR.TAG"), CACHEDIR_TAG_CONTENT);
    dir
}

/// Atomically write `bytes` to `path` via a unique sibling temporary file.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(p) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(p)?;
    }
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("tmp");
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!(".{name}.{}.{seq}.tmp", std::process::id()));
    if let Err(err) = std::fs::write(&tmp, bytes).and_then(|()| std::fs::rename(&tmp, path)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ensure_ryjin_cache_dir_creates_markers_once() {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("ryjin_cache_dir_{}_{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let dir = ensure_ryjin_cache_dir(&root);
        assert_eq!(dir, root.join(".ryjin_cache"));
        assert_eq!(
            std::fs::read_to_string(dir.join(".gitignore")).unwrap(),
            "*\n"
        );
        let tag = std::fs::read_to_string(dir.join("CACHEDIR.TAG")).unwrap();
        assert!(tag.starts_with("Signature: 8a477f597d28d172789f06886806bc55\n"));
        assert!(tag.contains("Created by ryjin."));

        // Existing custom marker files are preserved.
        std::fs::write(dir.join(".gitignore"), "*\n!keep\n").unwrap();
        let _ = ensure_ryjin_cache_dir(&root);
        assert_eq!(
            std::fs::read_to_string(dir.join(".gitignore")).unwrap(),
            "*\n!keep\n"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
