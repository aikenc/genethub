use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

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
