//! An OS notification is a hint to read current workspace state.
use std::io;
use std::path::Path;

use crate::wit::genehub::host::fs_watch as wit;

pub struct Watch(wit::Watch);

pub fn shallow_generation() -> u64 {
    wit::shallow_generation()
}

impl Watch {
    pub fn open(path: &Path, recursive: bool) -> io::Result<Self> {
        let path = path
            .to_str()
            .ok_or_else(|| io::Error::other("invalid filesystem path"))?;
        wit::observe(path, recursive)
            .map(Self)
            .map_err(io::Error::other)
    }

    pub fn take(&self) -> u8 {
        self.0.changed()
    }
}
