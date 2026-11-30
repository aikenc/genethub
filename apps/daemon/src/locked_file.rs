use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

/// Opening a lock must preserve any metadata written by its current holder.
pub(crate) fn open_for_lock(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

/// Owns the file and the path-addressed Host lock for the same lifetime.
pub(crate) struct LockedFile {
    pub(crate) file: File,
    path: PathBuf,
}

impl LockedFile {
    pub(crate) fn take(
        file: File,
        path: PathBuf,
        lock: fn(&File, &Path) -> io::Result<()>,
    ) -> io::Result<Self> {
        lock(&file, &path)?;
        Ok(Self { file, path })
    }
}

impl Drop for LockedFile {
    fn drop(&mut self) {
        if let Err(error) = crate::fs_lock::unlock(&self.file, &self.path) {
            tracing::warn!(%error, "could not release file lock");
        }
    }
}
