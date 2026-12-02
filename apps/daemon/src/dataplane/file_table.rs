//! Confirmed JSON files backing small tables. The caller chooses the scope and
//! prepares any format migrations before publishing its replacement.

use std::{fs::File, io::Read, path::Path};

use anyhow::{Context, Result};
use serde::{de::DeserializeOwned, Serialize};

pub(crate) struct FileTableAdapter<'a>(pub(crate) &'a Path);

impl FileTableAdapter<'_> {
    pub(crate) fn read<T: DeserializeOwned>(&self) -> Result<Option<T>> {
        self.decode(crate::config::read_optional(self.0)?)
    }

    pub(crate) fn read_bounded<T: DeserializeOwned>(&self, max_bytes: u64) -> Result<Option<T>> {
        let Some(file) = crate::config::ignore_not_found(File::open(self.0))? else {
            return Ok(None);
        };
        let mut bytes = Vec::new();
        file.take(max_bytes.saturating_add(1))
            .read_to_end(&mut bytes)?;
        anyhow::ensure!(
            bytes.len() as u64 <= max_bytes,
            "file is too large: {}",
            self.0.display()
        );
        self.decode(Some(bytes))
    }

    fn decode<T: DeserializeOwned>(&self, bytes: Option<Vec<u8>>) -> Result<Option<T>> {
        bytes
            .map(|bytes| {
                serde_json::from_slice(&bytes)
                    .with_context(|| format!("parsing {}", self.0.display()))
            })
            .transpose()
    }

    pub(crate) fn replace(&self, value: &impl Serialize, pretty: bool) -> Result<()> {
        let bytes = if pretty {
            serde_json::to_vec_pretty(value)?
        } else {
            serde_json::to_vec(value)?
        };
        crate::config::save_private_confirmed(self.0, &bytes)
    }

    /// A busy owner has the current write. It must not be overwritten from
    /// a stale local snapshot while another process is merging its rows.
    pub(crate) fn try_merge<T: DeserializeOwned + Serialize>(
        &self,
        lock: &Path,
        merge: impl FnOnce(Result<Option<T>>) -> Result<T>,
        commit: impl FnOnce(usize, &dyn Fn() -> Result<()>) -> Result<()>,
    ) -> Result<()> {
        let Some(_owner) = crate::locked_file::LockedFile::try_exclusive(lock)? else {
            return Ok(());
        };
        let body = serde_json::to_vec(&merge(self.read())?)?;
        commit(body.len(), &|| {
            crate::config::save_private_confirmed(self.0, &body)
        })
    }
}
