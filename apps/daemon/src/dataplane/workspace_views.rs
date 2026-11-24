use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use genehub_proto::FileNode;
use serde_json::json;

use super::sync::{Objects, Projection};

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
    pub(super) async fn snapshot(&self, state: &crate::state::Shared) -> anyhow::Result<Objects> {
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
                workspace_id, path, ..
            } => {
                if let Some(path) = path {
                    let resolved = state.workspaces.resolve(workspace_id, path).await?;
                    Ok(vec![(resolved.absolute, false)])
                } else {
                    let workspace = state.workspaces.get(workspace_id).await?;
                    Ok(workspace
                        .folders
                        .into_iter()
                        .map(|folder| (folder.root, false))
                        .collect())
                }
            }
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

pub(super) struct ObservedView {
    pub(super) source: Projection,
    watches: Mutex<Vec<crate::fs_observe::FileObservation>>,
}

impl WorkspaceViews {
    pub(super) async fn observe(
        self: &Arc<Self>,
        state: &crate::state::Shared,
        view: View,
    ) -> anyhow::Result<Option<Arc<ObservedView>>> {
        let paths = view.watch_paths(state).await?;
        let mut active = self.inner.lock().unwrap();
        if let Some(existing) = active.views.get(&view).and_then(Weak::upgrade) {
            return Ok(Some(existing));
        }
        active.views.retain(|_, source| source.strong_count() > 0);
        if active.views.len() >= MAX_OBSERVED_SCOPES {
            return Ok(None);
        }
        let watches = paths
            .into_iter()
            .map(|(path, recursive)| crate::fs_observe::FileObservation::open(&path, recursive))
            .collect::<anyhow::Result<_>>()?;
        let source = Arc::new(ObservedView {
            source: Projection::default(),
            watches: Mutex::new(watches),
        });
        active.views.insert(view, Arc::downgrade(&source));
        if !active.polling {
            active.polling = true;
            let owner = self.clone();
            tokio::spawn(async move { owner.poll().await });
        }
        Ok(Some(source))
    }

    async fn poll(self: Arc<Self>) {
        let mut reconcile = tokio::time::Instant::now() + CONTROL_RECONCILIATION;
        loop {
            tokio::time::sleep(SIGNAL_CHECK).await;
            let sources = {
                let mut active = self.inner.lock().unwrap();
                active.views.retain(|_, source| source.strong_count() > 0);
                if active.views.is_empty() {
                    active.polling = false;
                    return;
                }
                active.views.values().cloned().collect::<Vec<_>>()
            };
            let recheck = tokio::time::Instant::now() >= reconcile;
            if recheck {
                reconcile = tokio::time::Instant::now() + CONTROL_RECONCILIATION;
            }
            for source in sources.into_iter().filter_map(|source| source.upgrade()) {
                let mut dirty = recheck;
                for watch in source.watches.lock().unwrap().iter_mut() {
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

    pub(crate) fn changed(&self, workspace: &str) {
        let active = self.inner.lock().unwrap();
        for (view, observed) in &active.views {
            if view.workspace() == workspace {
                if let Some(observed) = observed.upgrade() {
                    observed.source.invalidate();
                }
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
