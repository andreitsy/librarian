//! Temporary files that sit next to the place where the finished file goes, so that moving it there
//! is a single step.

use std::collections::hash_map::RandomState;
use std::ffi::OsStr;
use std::hash::{BuildHasher, Hasher};
use std::io::ErrorKind;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

use tracing::warn;

const PREFIX: &str = ".tmp-";

/// An unused path for a file or folder. Whatever is there is deleted when this is dropped.
pub struct TempPath(PathBuf);

impl TempPath {
    pub fn new_in(dir: &Path) -> std::io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        std::fs::create_dir_all(dir)?;
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        Ok(Self(dir.join(format!("{PREFIX}{:016x}-{n}", process_token()))))
    }
}

/// Tells apart the files of processes that use the same folder. Process IDs can't: Librarian has the
/// same one after every start of its container.
fn process_token() -> u64 {
    static TOKEN: OnceLock<u64> = OnceLock::new();
    *TOKEN.get_or_init(|| RandomState::new().build_hasher().finish())
}

impl Deref for TempPath {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempPath {
    fn drop(&mut self) {
        remove(&self.0);
    }
}

pub fn is_temp_name(name: &OsStr) -> bool {
    name.to_string_lossy().starts_with(PREFIX)
}

/// Remove what was left in `dir` when Librarian was stopped in the middle of something.
pub fn remove_leftovers(dir: &Path) {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            if is_temp_name(&entry.file_name()) {
                remove(&entry.path());
            }
        }
    }
}

fn remove(path: &Path) {
    let removed = if path.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    };
    match removed {
        Err(error) if error.kind() != ErrorKind::NotFound => {
            warn!(%error, path = %path.display(), "cannot remove a temporary file");
        }
        _ => {}
    }
}
