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
    pub(crate) path: PathBuf,
}

impl LockedFile {
    pub(crate) fn try_exclusive(path: &Path) -> io::Result<Option<Self>> {
        let parent = path
            .parent()
            .ok_or_else(|| io::Error::other("lock has no parent"))?;
        if parent.is_symlink() || path.is_symlink() {
            return Err(io::Error::other("locks must not be symbolic links"));
        }
        std::fs::create_dir_all(parent)?;
        let file = open_for_lock(path)?;
        match Self::take(file, path.to_path_buf(), crate::fs_lock::try_lock_exclusive) {
            Ok(guard) => Ok(Some(guard)),
            Err(error) if crate::lifecycle::lock_contended(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }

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
