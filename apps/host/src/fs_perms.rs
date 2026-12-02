//! The `fs-perms` import: owner-only permissions, which WASI does not model.
//!
//! The guest decides *which* paths are sensitive — it is the one that knows
//! `state.json` holds a bearer token and `logs/` holds transcripts. It cannot
//! act on that, because `wasi:filesystem` has no permission bits, so the shell
//! performs what the guest names. See the v2 proposal §6.9.

use crate::bindings::genehub::host::fs_perms as wit;

impl wit::Host for crate::load::Host {
    async fn restrict_to_owner(&mut self, path: String) -> Result<(), String> {
        let host_path = crate::guest_paths::host_path_from_guest(&path);
        if !self.worker.permits_session_metadata_permissions(&host_path) {
            self.require_primary_instance()?;
        }
        restrict(&host_path.to_string_lossy()).map_err(|error| format!("{path}: {error}"))
    }
}

#[cfg(unix)]
fn restrict(path: &str) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let metadata = std::fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing to restrict a symbolic link",
        ));
    }
    // Directories need the execute bit to be enterable at all, which is why
    // this is not one constant.
    let mode = if metadata.is_dir() { 0o700 } else { 0o600 };
    // Reapplying an unchanged mode on Linux emits an attribute event.
    #[cfg(target_os = "linux")]
    if metadata.permissions().mode() & 0o7777 == mode {
        return Ok(());
    }
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

#[cfg(windows)]
fn restrict(path: &str) -> anyhow::Result<()> {
    use genet_frontdoor::perms::{reject_link_or_reparse, windows_acl};

    let path = std::path::Path::new(path);
    let metadata = std::fs::symlink_metadata(path)?;
    reject_link_or_reparse(path, &metadata)?;
    windows_acl::restrict_to_current_user(path, metadata.is_dir())
}

#[cfg(not(any(unix, windows)))]
fn restrict(path: &str) -> std::io::Result<()> {
    let _ = path;
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "owner-only permissions are not implemented on this platform",
    ))
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn restricts_files_and_directories_to_the_current_user() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("private");
        let file = root.path().join("secret.json");
        std::fs::create_dir(&directory).unwrap();
        std::fs::write(&file, b"secret").unwrap();

        restrict(directory.to_str().unwrap()).unwrap();
        restrict(file.to_str().unwrap()).unwrap();

        use genet_frontdoor::perms::windows_acl::verify_owner_only;

        verify_owner_only(&directory, true).unwrap();
        verify_owner_only(&file, false).unwrap();
    }
}
