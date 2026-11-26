use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use genehub_proto::FileNode;
use serde_json::json;

use super::sync::{Objects, Projection};
use crate::fs_observe::FileObservation;

const MAX_OBSERVED_SCOPES: usize = 128;
/// A single guest-side readiness probe, with no filesystem reads while quiet.
const SIGNAL_CHECK: Duration = Duration::from_millis(150);
/// Sparse reconciliation covers notifications lost by a backing filesystem.
const CONTROL_RECONCILIATION: Duration = Duration::from_secs(120);

#[derive(Clone, Debug, Eq, Hash, PartialEq, serde::Deserialize)]
#[serde(
    tag = "mode",
    content = "query",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub(super) enum View {
    FileTree {
        workspace_id: String,
        path: Option<String>,
        depth: Option<u32>,
    },
    Git {
        workspace_id: String,
    },
}

impl View {
    pub(super) async fn snapshot(
        &self,
        state: &crate::state::Shared,
        lease: Option<&ObservedView>,
    ) -> anyhow::Result<Objects> {
        if let Some(lease) = lease {
            lease.bind(self, state).await?;
        }
        match self {
            Self::FileTree {
                workspace_id,
                path,
                depth,
            } => {
                let tree = state
                    .workspaces
                    .tree(workspace_id, path.as_deref(), depth.unwrap_or(2).min(8))
                    .await?;
                let mut objects = Objects::from([("root".into(), json!(tree.path))]);
                append_node(tree, &mut objects)?;
                Ok(objects)
            }
            Self::Git { workspace_id } => {
                let root = state.workspaces.get(workspace_id).await?.root;
                let mut status = serde_json::to_value(crate::git::status(&root).await?)?;
                let mut objects = genehub_proto::session_views::project_rows(
                    &mut status,
                    &[("changes", &["/path", "/staged"])],
                );
                objects.insert("status".into(), status);
                Ok(objects)
            }
        }
    }

    async fn watch_paths(
        &self,
        state: &crate::state::Shared,
    ) -> anyhow::Result<Vec<(PathBuf, bool)>> {
        match self {
            Self::FileTree {
                workspace_id,
                path: Some(path),
                ..
            } => {
                let resolved = state.workspaces.resolve(workspace_id, path).await?;
                Ok(vec![(resolved.absolute, false)])
            }
            Self::FileTree { workspace_id, .. } => Ok(state
                .workspaces
                .get(workspace_id)
                .await?
                .folders
                .into_iter()
                .map(|folder| (folder.root, false))
                .collect()),
            Self::Git { workspace_id } => {
                let root = state.workspaces.get(workspace_id).await?.root;
                let git_dir = crate::git::linked_git_dir(&root);
                Ok(std::iter::once((root, true))
                    .chain(git_dir.map(|path| (path, false)))
                    .collect())
            }
        }
    }

    fn workspace(&self) -> &str {
        match self {
            Self::FileTree { workspace_id, .. } | Self::Git { workspace_id } => workspace_id,
        }
    }
}

/// One native watch set per active view and one guest signal pump per daemon.
#[derive(Default)]
pub(crate) struct WorkspaceViews {
    inner: Mutex<Active>,
}

#[derive(Default)]
struct Active {
    views: HashMap<View, Weak<ObservedView>>,
    polling: bool,
}

#[derive(Default)]
pub(super) struct ObservedView {
    pub(super) source: Projection,
    watches: Mutex<Option<Vec<FileObservation>>>,
}

impl ObservedView {
    async fn bind(&self, view: &View, state: &crate::state::Shared) -> anyhow::Result<()> {
        while self.watches.lock().unwrap().is_none() {
            let revision = self.source.revision();
            let paths = view.watch_paths(state).await;
            let mut current = self.watches.lock().unwrap();
            if current.is_none() && self.source.revision() == revision {
                *current = Some(
                    paths?
                        .into_iter()
                        .map(|(path, recursive)| FileObservation::open(&path, recursive))
                        .collect::<anyhow::Result<_>>()?,
                );
            }
        }
        Ok(())
    }
}

impl WorkspaceViews {
    pub(super) async fn observe(
        self: &Arc<Self>,
        state: &crate::state::Shared,
        view: &View,
    ) -> anyhow::Result<Option<Arc<ObservedView>>> {
        let source = {
            let mut active = self.inner.lock().unwrap();
            if let Some(source) = active.views.get(view).and_then(Weak::upgrade) {
                source
            } else {
                active.views.retain(|_, source| source.strong_count() > 0);
                if active.views.len() >= MAX_OBSERVED_SCOPES {
                    return Ok(None);
                }
                let source = Arc::new(ObservedView::default());
                active.views.insert(view.clone(), Arc::downgrade(&source));
                if !active.polling {
                    active.polling = true;
                    tokio::spawn(self.clone().poll());
                }
                source
            }
        };
        source.bind(view, state).await?;
        Ok(Some(source))
    }

    async fn poll(self: Arc<Self>) {
        let mut reconcile = tokio::time::Instant::now() + CONTROL_RECONCILIATION;
        loop {
            tokio::time::sleep(SIGNAL_CHECK).await;
            let sources = {
                let mut active = self.inner.lock().unwrap();
                let sources: Vec<_> = active.views.values().filter_map(Weak::upgrade).collect();
                if sources.is_empty() {
                    active.views.clear();
                    active.polling = false;
                    return;
                }
                sources
            };
            let recheck = tokio::time::Instant::now() >= reconcile;
            if recheck {
                reconcile = tokio::time::Instant::now() + CONTROL_RECONCILIATION;
            }
            for source in sources {
                let mut dirty = recheck;
                for watch in source.watches.lock().unwrap().iter_mut().flatten() {
                    // A lost watch invalidates the view as well. Actual reads
                    // and their errors always come from the original source.
                    dirty |= watch.take().unwrap_or(true);
                }
                if dirty {
                    source.source.invalidate();
                }
            }
        }
    }

    pub(crate) fn changed(&self, workspace: &str, registration_changed: bool) {
        for (view, observed) in &self.inner.lock().unwrap().views {
            if let Some(observed) = observed.upgrade().filter(|_| view.workspace() == workspace) {
                let mut watches = registration_changed.then(|| observed.watches.lock().unwrap());
                if let Some(watches) = &mut watches {
                    watches.take();
                }
                observed.source.invalidate();
            }
        }
    }
}

fn append_node(mut node: FileNode, objects: &mut Objects) -> anyhow::Result<()> {
    let children = node.children.take();
    if let Some(children) = children {
        let paths: Vec<_> = children.iter().map(|child| &child.path).collect();
        objects.insert(
            format!("children/{}", node.path),
            serde_json::to_value(paths)?,
        );
        for child in children {
            append_node(child, objects)?;
        }
    }
    let key = format!("node/{}", node.path);
    anyhow::ensure!(
        objects.insert(key, serde_json::to_value(node)?).is_none(),
        "file tree contains indistinguishable paths"
    );
    Ok(())
}

#[cfg(test)]
#[cfg(not(target_family = "wasm"))]
mod tests {
    use super::*;
    use crate::config::Paths;
    use crate::state::AppState;
    use std::fs;

    #[tokio::test]
    async fn a_live_file_tree_tracks_committed_root_changes() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path();
        let state = AppState::build(Paths::new(root.join("data")))
            .await
            .unwrap();
        for folder in ["first", "second"] {
            fs::create_dir(root.join(folder)).unwrap();
        }
        let path = root.join("example.code-workspace");
        fs::write(&path, r#"{"folders":[{"path":"first"}]}"#).unwrap();
        let workspace = state.workspaces.open_with_children(&path).await.unwrap();
        let view = View::FileTree {
            workspace_id: workspace.id.clone(),
            path: None,
            depth: Some(1),
        };
        let lease = state
            .workspaces
            .views
            .observe(&state, &view)
            .await
            .unwrap()
            .unwrap();
        let mut changes = lease.source.subscribe();

        let second = root.join("second");
        crate::config::fail_next_private_save(&state.paths.config_file());
        assert!(state
            .workspaces
            .add_root(&workspace.id, &second)
            .await
            .is_err());
        assert!(!changes.has_changed().unwrap());
        assert_eq!(
            view.snapshot(&state, Some(&lease)).await.unwrap()["children/"]
                .as_array()
                .unwrap()
                .len(),
            1
        );

        state
            .workspaces
            .add_root(&workspace.id, &second)
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(1), changes.changed())
            .await
            .expect("confirmed folder membership must wake the open file tree")
            .unwrap();
        let tree = view.snapshot(&state, Some(&lease)).await.unwrap();
        assert_eq!(tree["children/"].as_array().unwrap().len(), 2);

        changes.borrow_and_update();
        fs::write(second.join("external.txt"), "watched").unwrap();
        tokio::time::timeout(Duration::from_secs(2), changes.changed())
            .await
            .expect("new root must keep waking the same observation")
            .unwrap();
    }
}
