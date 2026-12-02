use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use genehub_proto::{PreviewDirectorySuggestion, MAX_PREVIEW_SHARE_DIRECTORIES};
use serde::{Deserialize, Serialize};

use crate::{
    file_access::{absolute, resolve_source},
    state::Shared,
    workspace::ResolvedWorkspacePath,
};

const SCAN_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DirectoryShare {
    pub workspace: String,
    pub root_handle: String,
    pub site_root: PathBuf,
    pub directories: Vec<PathBuf>,
}

impl DirectoryShare {
    pub(crate) fn covers(&self, file: &ResolvedWorkspacePath) -> bool {
        file.root_handle == self.root_handle
            && crate::static_preview::wire_path(&file.relative).is_ok()
            && self
                .directories
                .iter()
                .any(|dir| file.relative.starts_with(dir))
    }

    pub(crate) fn validate(
        workspace: String,
        entry: &ResolvedWorkspacePath,
        selected: &[String],
    ) -> Result<Self> {
        if selected.is_empty() {
            bail!("每条预览分享可选择 1 到 5 个目录");
        }
        let mut directories = Vec::new();
        for name in selected {
            let relative = if name == "." {
                PathBuf::new()
            } else {
                let relative = PathBuf::from(name);
                if name.is_empty() || crate::static_preview::wire_path(&relative)? != *name {
                    bail!("无效的分享目录");
                }
                relative
            };
            if relative.components().count() > 64 {
                bail!("分享目录层级过深");
            }
            let mut current = entry.root.clone();
            for part in relative.components() {
                current.push(part.as_os_str());
                let metadata =
                    crate::config::sensitive_metadata(&current).context("找不到分享目录")?;
                crate::config::reject_link_or_reparse(&current, &metadata)?;
                if !metadata.is_dir() {
                    bail!("分享范围必须是目录");
                }
            }
            directories.push(relative);
        }
        let directories = narrow_roots(directories);
        if directories.len() > MAX_PREVIEW_SHARE_DIRECTORIES {
            bail!("每条预览分享可选择 1 到 5 个目录");
        }
        if !directories
            .iter()
            .any(|root| entry.relative.starts_with(root))
        {
            bail!("选择的目录必须包含预览入口");
        }
        let mut site_root = entry
            .relative
            .parent()
            .context("预览入口缺少目录")?
            .to_owned();
        while directories.iter().any(|dir| !dir.starts_with(&site_root)) {
            site_root.pop();
        }
        Ok(Self {
            workspace,
            root_handle: entry.root_handle.clone(),
            site_root,
            directories,
        })
    }
}

pub(crate) async fn owner_entry(
    state: &Shared,
    workspace: &str,
    path: &str,
) -> Result<(String, ResolvedWorkspacePath)> {
    let entry = resolve_source(state, workspace, path).await?;
    let workspace = if workspace.is_empty() {
        let config = state.config.read().await;
        config
            .workspaces
            .iter()
            .filter(|workspace| !workspace.removed)
            .find(|workspace| {
                workspace
                    .folders
                    .iter()
                    .any(|folder| folder.root_handle == entry.root_handle)
            })
            .map(|workspace| workspace.id.clone())
            .context("目录分享需要工作区内的 HTML 入口")?
    } else {
        workspace.to_owned()
    };
    crate::static_preview::Site::resolve(entry.clone())?;
    Ok((workspace, entry))
}

fn narrow_roots(mut paths: Vec<PathBuf>) -> Vec<PathBuf> {
    paths.sort();
    let mut roots: Vec<PathBuf> = Vec::new();
    for path in paths {
        if !roots.iter().any(|root| path.starts_with(root)) {
            roots.push(path);
        }
    }
    roots
}

fn common_root(left: &Path, right: &Path) -> PathBuf {
    left.components()
        .zip(right.components())
        .take_while(|(a, b)| a == b)
        .map(|(part, _)| part.as_os_str())
        .collect()
}

fn suggested_roots(entry: &Path, parents: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut groups: BTreeMap<PathBuf, PathBuf> = BTreeMap::new();
    for parent in parents {
        if parent.starts_with(entry) {
            continue;
        }
        let shared = common_root(entry, &parent);
        let mut branch = shared.clone();
        if let Some(part) = parent
            .strip_prefix(&shared)
            .ok()
            .and_then(|path| path.components().next())
        {
            branch.push(part.as_os_str());
        }
        groups
            .entry(branch)
            .and_modify(|root| *root = common_root(root, &parent))
            .or_insert(parent);
    }
    narrow_roots(groups.into_values().chain([entry.to_owned()]).collect())
}

fn text_resource(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|value| value.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("html" | "htm" | "js" | "mjs" | "css" | "json")
    )
}

pub(crate) async fn suggest(
    state: &Shared,
    workspace: &str,
    entry: &ResolvedWorkspacePath,
    observed: &[String],
) -> Result<PreviewDirectorySuggestion> {
    use std::{collections::HashSet, io::Read};

    let entry_dir = entry.relative.parent().context("预览入口缺少目录")?;
    let origin = entry
        .absolute
        .parent()
        .and_then(|dir| url::Url::from_directory_path(dir).ok())
        .context("无法解析预览入口")?;
    let mut pending = vec![entry.absolute.clone()];
    for path in observed {
        if let Some(path) = absolute(path)
            .ok()
            .filter(|path| path.starts_with(&entry.root))
        {
            pending.push(path);
        } else if let Ok(file) = resolve_source(state, workspace, path).await {
            if file.root_handle == entry.root_handle {
                pending.push(file.absolute);
            }
        }
    }
    let mut seen = HashSet::new();
    let mut parents = vec![entry_dir.to_owned()];
    let mut budget = crate::blocking::WorkBudget::new();
    let mut scanned = 0;
    while let Some(path) = pending.pop() {
        budget.checkpoint().await;
        if !seen.insert(path.clone()) {
            continue;
        }
        let Ok(relative) = path.strip_prefix(&entry.root) else {
            continue;
        };
        let Some(parent) = relative.parent() else {
            continue;
        };
        if crate::static_preview::wire_path(relative).is_err() {
            continue;
        }
        // Only probe a file discovered through a reference. The suggestion is
        // advisory; ACL enforcement and byte streaming do not use this scan.
        let Ok((mut file, _, regular)) = crate::fs_cap::open_preview(&entry.root, relative) else {
            continue;
        };
        if !regular {
            continue;
        }
        parents.push(parent.to_owned());
        if !text_resource(&path) {
            continue;
        }
        let mut bytes = Vec::new();
        while scanned < SCAN_BYTES {
            let step = (SCAN_BYTES - scanned).min(256 * 1024);
            let read = file.by_ref().take(step).read_to_end(&mut bytes)? as u64;
            scanned += read;
            if read < step {
                break;
            }
            budget.checkpoint().await;
        }
        let Ok(base) = url::Url::from_file_path(&path) else {
            continue;
        };
        for token in String::from_utf8_lossy(&bytes)
            .split(|c: char| c.is_whitespace() || "\"'`()<>={}[];,".contains(c))
        {
            if token.is_empty()
                || token.starts_with(['#', '?'])
                || token.starts_with("//")
                || token.contains(':')
            {
                continue;
            }
            let candidate = if token.starts_with('/') {
                origin.join(token.trim_start_matches('/'))
            } else {
                base.join(token)
            };
            let Some(next) = candidate.ok().and_then(|url| url.to_file_path().ok()) else {
                continue;
            };
            if next.extension().is_some() && next.starts_with(&entry.root) && !seen.contains(&next)
            {
                pending.push(next);
            }
        }
        if scanned == SCAN_BYTES {
            break;
        }
    }
    // The entry parent covers its subtree. Group other reference parents
    // only where an actual common directory exists below the divergence.
    let directories = suggested_roots(entry_dir, parents)
        .into_iter()
        .map(|root| {
            if root.as_os_str().is_empty() {
                Ok(".".into())
            } else {
                crate::static_preview::wire_path(&root)
            }
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(PreviewDirectorySuggestion {
        directories,
        incomplete: scanned == SCAN_BYTES,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suggestions_keep_the_entry_and_group_external_siblings_at_the_nearest_root() {
        let entry = Path::new("site/play");
        let parents = [
            "site/play/assets",
            "site/public/texture",
            "site/public/audio",
            "vendor/data/version",
            "vendor/data/shared",
            "other/maps",
        ];
        let roots = suggested_roots(entry, parents.into_iter().map(PathBuf::from).collect());
        assert_eq!(
            roots,
            ["other/maps", "site/play", "site/public", "vendor/data"].map(PathBuf::from)
        );
    }

    #[test]
    fn validates_five_explicit_roots_after_collapsing_covered_directories() {
        let root = tempfile::tempdir().unwrap();
        let entry = ResolvedWorkspacePath {
            root: root.path().to_owned(),
            absolute: root.path().join("game/index.html"),
            relative: PathBuf::from("game/index.html"),
            root_handle: "root".into(),
        };
        for directory in ["game/scenes", "a", "b", "c", "d", "e"] {
            std::fs::create_dir_all(root.path().join(directory)).unwrap();
        }
        let mut choices = ["game", "a", "b", "c", "d", "game/scenes"]
            .map(str::to_owned)
            .to_vec();
        let share = DirectoryShare::validate("workspace".into(), &entry, &choices).unwrap();
        assert_eq!(share.directories.len(), 5);
        assert!(share.covers(&entry));
        choices.push("e".into());
        assert!(DirectoryShare::validate("workspace".into(), &entry, &choices).is_err());
        assert!(DirectoryShare::validate("workspace".into(), &entry, &["a".into()]).is_err());
    }
}
