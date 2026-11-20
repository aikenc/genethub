use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use genehub_proto::{FileNode, GitStatus};
use serde::Deserialize;
use serde_json::json;

use super::sync::{Objects, Projection};

const MAX_OBSERVED_SCOPES: usize = 128;
/// A single guest-side readiness probe, with no filesystem reads while quiet.
const SIGNAL_CHECK: Duration = Duration::from_millis(150);
/// Sparse reconciliation covers notifications lost by a backing filesystem.
const CONTROL_RECONCILIATION: Duration = Duration::from_secs(120);

#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct TreeQuery {
    pub workspace_id: String,
    pub path: Option<String>,
    pub depth: Option<u32>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) enum View {
    Tree(TreeQuery),
    Git(String),
}

impl View {
    async fn watch_paths(
        &self,
        state: &crate::state::Shared,
    ) -> anyhow::Result<Vec<(PathBuf, bool)>> {
        match self {
            Self::Tree(query) => {
                if let Some(path) = &query.path {
                    let resolved = state.workspaces.resolve(&query.workspace_id, path).await?;
                    Ok(vec![(resolved.absolute, false)])
                } else {
                    let workspace = state.workspaces.get(&query.workspace_id).await?;
                    Ok(workspace
                        .folders
                        .into_iter()
                        .map(|folder| (folder.root, false))
                        .collect())
                }
            }
            Self::Git(workspace) => {
                let root = state.workspaces.get(workspace).await?.root;
                let mut paths = vec![(root.clone(), true)];
                if let Some(git_dir) = crate::git::linked_git_dir(&root) {
                    paths.push((git_dir, false));
                }
                Ok(paths)
            }
        }
    }

    fn workspace(&self) -> &str {
        match self {
            Self::Tree(query) => &query.workspace_id,
            Self::Git(workspace) => workspace,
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

pub(super) fn tree_objects(tree: FileNode) -> anyhow::Result<Objects> {
    let mut objects = Objects::new();
    objects.insert("root".into(), json!(tree.path));
    append_node(tree, &mut objects)?;
    Ok(objects)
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

pub(super) fn git_objects(status: GitStatus) -> anyhow::Result<Objects> {
    let GitStatus {
        branch,
        clean,
        changes,
    } = status;
    let mut objects = Objects::new();
    let mut order = Vec::with_capacity(changes.len());
    for change in changes {
        let key = json!([change.path, change.staged]).to_string();
        order.push(key.clone());
        objects.insert(key, serde_json::to_value(change)?);
    }
    objects.insert("order".into(), serde_json::to_value(order)?);
    objects.insert("meta".into(), json!({ "branch": branch, "clean": clean }));
    Ok(objects)
}
