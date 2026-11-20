use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
#[cfg(not(target_family = "wasm"))]
pub(crate) use genet_native::fs_watch::shallow_generation;
#[cfg(not(target_family = "wasm"))]
use genet_native::fs_watch::Watch;
#[cfg(target_family = "wasm")]
pub(crate) use genet_wasi::fs_watch::shallow_generation;
#[cfg(target_family = "wasm")]
use genet_wasi::fs_watch::Watch;

/// A bounded invalidation hint from the closest existing directory.
///
/// When a subtree is removed, the parent keeps watching for recreation.
/// Ordinary file edits do not reopen native watches or probe the filesystem.
pub(crate) struct FileObservation {
    requested: PathBuf,
    recursive: bool,
    anchor: PathBuf,
    watch: Watch,
}

impl FileObservation {
    pub(crate) fn open(path: &Path, recursive: bool) -> Result<Self> {
        let anchor = Self::anchor(path)?;
        let watch = Watch::open(&anchor, recursive && path == anchor)?;
        Ok(Self {
            requested: path.into(),
            recursive,
            anchor,
            watch,
        })
    }

    fn anchor(path: &Path) -> Result<PathBuf> {
        path.ancestors()
            .find(|ancestor| !ancestor.as_os_str().is_empty() && ancestor.is_dir())
            .map(Path::to_path_buf)
            .context("no readable ancestor for filesystem observation")
    }

    pub(crate) fn take(&mut self) -> Result<bool> {
        let change = self.watch.take();
        if change == 0 {
            return Ok(false);
        }
        anyhow::ensure!(change < 3, "native filesystem watch registration failed");
        if change == 2 || self.anchor != self.requested {
            let next = Self::anchor(&self.requested)?;
            if change == 2 || next != self.anchor {
                let watch = Watch::open(&next, self.recursive && next == self.requested)?;
                self.anchor = next;
                self.watch = watch;
            }
        }
        Ok(true)
    }
}
