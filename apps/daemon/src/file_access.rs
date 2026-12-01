//! Machine-local file locators and directory scopes for restricted access.
//!
//! The catalogue is a source of roots, never an identity embedded in a v3
//! locator. A scoped peer and a share still intersect this machine policy.
use crate::{config::Config, state::Shared, workspace::ResolvedWorkspacePath};
use anyhow::{anyhow, bail, Result};
use genehub_proto::{FileAccessDirectory, FileAccessInfo, WorkspaceFileSource};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Component, Path, PathBuf},
};

/// Windows volume/reparse semantics need a real Host qualification before
/// enabling the new address format. Existing v2 access remains available.
pub fn machine_files_supported() -> bool {
    cfg!(target_family = "wasm") && !crate::guest_paths::windows_host()
}

pub fn display(path: &Path) -> String {
    let native = crate::guest_paths::host_form(&path.to_string_lossy()).into_owned();
    native
        .strip_prefix(r"\\?\")
        .unwrap_or(&native)
        .replace('\\', "/")
}

/// Do not let drive-relative, device, alternate-stream or dot paths acquire
/// meaning from the server's working directory. POSIX names retain ':' etc.
pub fn absolute(raw: &str) -> Result<PathBuf> {
    if raw.is_empty() || raw.len() > 4096 || raw.contains('\0') {
        bail!("invalid absolute file path");
    }
    let windows = crate::guest_paths::windows_host();
    if windows
        && (raw.starts_with("\\\\")
            || raw.starts_with("//")
            || (raw.as_bytes().get(1) == Some(&b':')
                && !matches!(raw.as_bytes().get(2), Some(b'/') | Some(b'\\'))))
    {
        bail!("UNC, device and drive-relative paths are not supported");
    }
    if !windows && raw.contains('\\') {
        bail!("invalid POSIX path separator");
    }
    let path = crate::guest_paths::inbound_absolute(Path::new(raw))
        .ok_or_else(|| anyhow!("file path must be absolute"))?;
    // Path::components normalizes '.', so check spelling before components.
    if raw
        .replace('\\', "/")
        .split('/')
        .any(|p| p == "." || p == "..")
    {
        bail!("file path must be canonical");
    }
    if windows
        && path.components().any(|p| match p {
            Component::Normal(name) => {
                let name = name.to_string_lossy();
                let stem = name.split('.').next().unwrap_or("").to_ascii_uppercase();
                name.contains(':')
                    || name.ends_with(['.', ' '])
                    || matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
                    || (stem.len() == 4
                        && (stem.starts_with("COM") || stem.starts_with("LPT"))
                        && stem.as_bytes()[3].is_ascii_digit())
            }
            _ => false,
        })
    {
        bail!("invalid Windows file name");
    }
    Ok(path)
}

fn relative_to(path: &Path, root: &Path) -> Option<PathBuf> {
    let root = absolute(&display(root)).ok()?;
    let mut remainder = path.components().peekable();
    let windows = crate::guest_paths::windows_host();
    if !root.components().all(|expected| {
        remainder.next().is_some_and(|actual| {
            if windows {
                expected
                    .as_os_str()
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&actual.as_os_str().to_string_lossy())
            } else {
                expected == actual
            }
        })
    }) {
        return None;
    }
    remainder.peek()?;
    Some(remainder.map(|component| component.as_os_str()).collect())
}

pub fn info(config: &Config) -> FileAccessInfo {
    #[derive(Default)]
    struct Usage {
        workspaces: BTreeSet<String>,
        additional: bool,
    }
    let mut roots = BTreeMap::<String, Usage>::new();
    for workspace in config.registered_workspaces() {
        for folder in &workspace.folders {
            roots
                .entry(display(&folder.root))
                .or_default()
                .workspaces
                .insert(workspace.id.clone());
        }
    }
    let additional_directories: Vec<_> = config
        .file_access
        .additional_directories
        .iter()
        .map(|path| display(path))
        .collect();
    for path in &additional_directories {
        roots.entry(path.clone()).or_default().additional = true;
    }
    let directories: Vec<_> = roots
        .into_iter()
        .map(|(absolute_path, usage)| FileAccessDirectory {
            absolute_path,
            workspace_ids: usage.workspaces.into_iter().collect(),
            additional: usage.additional,
        })
        .collect();
    let digest = Sha256::digest(
        serde_json::to_vec(&(config.file_access.revision, &directories))
            .expect("serializable directory catalogue"),
    );
    FileAccessInfo {
        revision: format!("{digest:x}"),
        directories,
        additional_directories,
    }
}

pub async fn configure(
    state: &Shared,
    expected: &str,
    paths: Vec<String>,
) -> Result<FileAccessInfo> {
    if paths.len() > 256 {
        bail!("at most 256 additional directories");
    }
    let mut roots = Vec::new();
    for raw in paths {
        let path = absolute(&raw)?;
        let canonical = std::fs::canonicalize(path)?;
        if !canonical.is_dir() {
            bail!("additional path is not a directory");
        }
        if !roots.contains(&canonical) {
            roots.push(canonical);
        }
    }
    roots.sort();
    let mut config = state.config.write().await;
    if info(&config).revision != expected {
        bail!("file access revision conflict; reload the directory list");
    }
    let mut next = config.clone();
    next.file_access.additional_directories = roots;
    next.file_access.revision = next
        .file_access
        .revision
        .checked_add(1)
        .ok_or_else(|| anyhow!("file access revision exhausted"))?;
    let receipt = info(&next);
    config.commit(
        &state.paths.config_file(),
        next,
        &[&state.workspaces.projection],
        None,
        || {},
    )?;
    Ok(receipt)
}

/// Resolve a machine locator against the current catalogue. No disk search and
/// no cached grant: removing the last root source revokes the next read.
pub async fn resolve(
    state: &Shared,
    raw: &str,
    scope: Option<&str>,
) -> Result<ResolvedWorkspacePath> {
    let path = absolute(raw)?;
    resolve_registered(&*state.config.read().await, path, scope)
}

fn resolve_registered(
    config: &Config,
    path: PathBuf,
    scope: Option<&str>,
) -> Result<ResolvedWorkspacePath> {
    let registered = config
        .registered_workspaces()
        .filter(|workspace| scope.is_none_or(|id| workspace.id == id))
        .flat_map(|workspace| {
            workspace
                .folders
                .iter()
                .map(|folder| (&folder.root, Some(&folder.root_handle)))
        });
    let additional = config
        .file_access
        .additional_directories
        .iter()
        .filter(|_| scope.is_none())
        .map(|root| (root, None));
    let private_history = Path::new(".genethub").join("sessions");
    let (root, handle, relative) = registered
        .chain(additional)
        .filter_map(|(root, handle)| {
            let relative = relative_to(&path, root)?;
            (handle.is_none() || !relative.starts_with(&private_history))
                .then_some((root, handle, relative))
        })
        // The nearest root wins, with the first registration preserved on ties.
        .min_by_key(|(root, _, _)| std::cmp::Reverse(root.components().count()))
        .ok_or_else(|| anyhow!("file is outside the accessible directories"))?;
    Ok(ResolvedWorkspacePath {
        root: root.clone(),
        absolute: path,
        relative,
        root_handle: handle.cloned().unwrap_or_default(),
    })
}

pub struct AuthorizedFile {
    pub resolved: ResolvedWorkspacePath,
    source: WorkspaceFileSource,
}

pub(crate) async fn resolve_source(
    state: &Shared,
    workspace: &str,
    path: &str,
) -> Result<ResolvedWorkspacePath> {
    let scope = (!workspace.is_empty()).then_some(workspace);
    match absolute(path) {
        Ok(path) => resolve_registered(&*state.config.read().await, path, scope),
        Err(_) => state.workspaces.resolve(workspace, path).await,
    }
}

/// A full connection already has the daemon OS user's authority. Keep the
/// registered root when one exists so existing locators retain their metadata.
pub(crate) async fn resolve_preview_source(
    state: &Shared,
    workspace: &str,
    path: &str,
    caller: &crate::authz::Principal,
) -> Result<ResolvedWorkspacePath> {
    match resolve_source(state, workspace, path).await {
        Ok(file) => Ok(file),
        Err(_) if workspace.is_empty() && caller.is_full() => {
            let absolute = absolute(path)?;
            // Keep application-private storage on its existing evidence path
            // even for absolute previews. Check both the locator and a symlink
            // target before falling back to the OS user's ordinary files.
            let data_root = state
                .paths
                .root
                .canonicalize()
                .unwrap_or_else(|_| state.paths.root.clone());
            let private = |candidate: &Path| {
                candidate.starts_with(&state.paths.root)
                    || candidate.starts_with(&data_root)
                    || candidate
                        .ancestors()
                        .any(|entry| entry.ends_with(".genethub/sessions"))
            };
            anyhow::ensure!(
                !private(&absolute)
                    && absolute
                        .canonicalize()
                        .ok()
                        .is_none_or(|path| !private(&path)),
                "private data is not an ordinary preview source"
            );
            let root = absolute
                .parent()
                .ok_or_else(|| anyhow!("preview file has no parent"))?;
            let name = absolute
                .file_name()
                .ok_or_else(|| anyhow!("preview file has no name"))?;
            Ok(ResolvedWorkspacePath {
                root: root.to_owned(),
                relative: PathBuf::from(name),
                absolute,
                root_handle: String::new(),
            })
        }
        Err(error) => Err(error),
    }
}

pub async fn authorize(
    state: &Shared,
    access: &crate::dataplane::endpoint::PeerAccess,
    source: &WorkspaceFileSource,
) -> Result<AuthorizedFile> {
    let caller = crate::authz::Principal::of(state, access);
    if !caller.permits_stream(crate::authz::StreamMethod::AssetPreview) {
        bail!("file capability revoked");
    }
    let scope = if matches!(caller, crate::authz::Principal::PreviewShare { .. }) {
        access.workspace_id.as_deref()
    } else {
        None
    };
    let resolved = match source {
        WorkspaceFileSource::WorkspaceFile {
            workspace_handle,
            path,
        } => {
            crate::files::validate_preview_path(path)?;
            let workspace = match (
                access.workspace_id.as_deref(),
                access.workspace_handle.as_deref(),
            ) {
                (Some(id), Some(handle)) if workspace_handle == handle => id,
                _ => workspace_handle.as_str(),
            };
            if scope.is_some_and(|id| id != workspace) {
                bail!("preview workspace mismatch");
            }
            let resolved = state.workspaces.resolve(workspace, path).await?;
            // The v2 adapter intersects the live machine directory policy too.
            resolve(state, &display(&resolved.absolute), Some(workspace)).await?;
            crate::preview_feedback::authorize_asset(state, &caller, workspace, path).await?;
            resolved
        }
        WorkspaceFileSource::MachineFile { absolute_path } => {
            let file = if caller.is_full() {
                resolve_preview_source(state, "", absolute_path, &caller).await
            } else {
                resolve(state, absolute_path, scope).await
            };
            match file {
                Ok(resolved) => {
                    let grant_path = scope
                        .map(|_| {
                            format!(
                                "{}/{}",
                                resolved.root_handle,
                                resolved.relative.to_string_lossy().replace('\\', "/")
                            )
                        })
                        .unwrap_or_else(|| display(&resolved.absolute));
                    crate::preview_feedback::authorize_asset(
                        state,
                        &caller,
                        scope.unwrap_or(""),
                        &grant_path,
                    )
                    .await?;
                    resolved
                }
                Err(_) => {
                    crate::preview_feedback::resolve_evidence(
                        state,
                        &caller,
                        scope,
                        &absolute(absolute_path)?,
                    )
                    .await?
                }
            }
        }
    };
    Ok(AuthorizedFile {
        resolved,
        source: source.clone(),
    })
}

impl AuthorizedFile {
    pub async fn recheck(
        &self,
        state: &Shared,
        access: &crate::dataplane::endpoint::PeerAccess,
    ) -> Result<()> {
        let caller = crate::authz::Principal::of(state, access);
        // Revocation of Files is checked as well as the directory/share lease.
        if !caller.is_full() && !matches!(caller, crate::authz::Principal::PreviewShare { .. }) {
            bail!("file capability revoked");
        }
        authorize(state, access, &self.source).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn file_resolution_prefers_a_registered_root_on_ties_and_keeps_history_private() {
        use super::*;

        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path();
        let nested = root.join("nested");
        let workspace = serde_json::from_value(serde_json::json!({
            "id": "w", "name": "workspace", "root": root, "folders": [
                { "name": "root", "root": root, "rootHandle": "outer" },
                { "name": "nested", "root": nested, "rootHandle": "inner" },
            ],
        }))
        .unwrap();
        let mut config = Config {
            workspaces: vec![workspace],
            ..Default::default()
        };
        config.file_access.additional_directories = vec![nested.clone()];
        let observed = info(&config);
        let nested_policy = observed
            .directories
            .iter()
            .find(|directory| directory.absolute_path == display(&nested))
            .unwrap();
        assert_eq!(nested_policy.workspace_ids, ["w"]);
        assert!(nested_policy.additional);
        assert_eq!(observed.additional_directories, [display(&nested)]);
        let selected = resolve_registered(&config, nested.join("visible.txt"), None).unwrap();
        assert_eq!(selected.root_handle, "inner");
        assert_eq!(selected.relative, Path::new("visible.txt"));
        assert!(resolve_registered(&config, root.to_path_buf(), Some("w")).is_err());
        assert!(
            resolve_registered(&config, root.join(".genethub/sessions/s/meta.json"), None).is_err()
        );
        config.workspaces[0].removed = true;
        assert!(resolve_registered(&config, nested.join("visible.txt"), Some("w")).is_err());
        assert!(
            resolve_registered(&config, nested.join("visible.txt"), None)
                .unwrap()
                .root_handle
                .is_empty()
        );
    }

    use super::*;
    use crate::authz::Principal;

    #[tokio::test]
    async fn full_preview_can_read_an_unregistered_file_but_a_share_cannot_resolve_it() {
        let data = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let state = crate::AppState::build(crate::config::Paths::new(data.path()))
            .await
            .unwrap();
        state.workspaces.open(workspace.path(), None).await.unwrap();
        let entry = outside.path().join("index.html");
        std::fs::write(&entry, "<!doctype html><title>Preview</title>").unwrap();
        let path = display(&entry);
        let full = Principal::Device {
            id: "paired".into(),
        };
        let resolved = resolve_preview_source(&state, "", &path, &full)
            .await
            .unwrap();
        assert_eq!(resolved.root, outside.path());
        assert_eq!(resolved.relative, Path::new("index.html"));
        crate::files::preview(&resolved.root, "index.html")
            .await
            .unwrap();
        assert!(crate::static_preview::Site::resolve(resolved).is_ok());
        assert!(
            resolve_preview_source(&state, "", &display(&state.paths.config_file()), &full)
                .await
                .is_err()
        );

        let share = Principal::PreviewShare { id: "share".into() };
        assert!(resolve_preview_source(&state, "", &path, &share)
            .await
            .is_err());
        let revoked = Principal::RevokedDevice {
            id: "paired".into(),
        };
        assert!(resolve_preview_source(&state, "", &path, &revoked)
            .await
            .is_err());
    }
}
