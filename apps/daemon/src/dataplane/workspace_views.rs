use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use genehub_proto::{FileNode, GitStatus};
use serde::Deserialize;
use serde_json::json;

use super::sync::{Objects, Projection};

const MAX_OBSERVED_SCOPES: usize = 128;
const EXTERNAL_CHANGE_CHECK: Duration = Duration::from_secs(4);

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
    fn workspace(&self) -> &str {
        match self {
            Self::Tree(query) => &query.workspace_id,
            Self::Git(workspace) => workspace,
        }
    }
}

/// Each observed view has one sampler shared by all peers on this daemon.
/// A task stops after the last stream releases the view.
#[derive(Default)]
pub(crate) struct WorkspaceViews {
    active: Mutex<HashMap<View, Weak<Projection>>>,
}

impl WorkspaceViews {
    pub(super) fn observe(&self, view: View) -> Option<Arc<Projection>> {
        let mut active = self.active.lock().unwrap();
        if let Some(existing) = active.get(&view).and_then(Weak::upgrade) {
            return Some(existing);
        }
        active.retain(|_, source| source.strong_count() > 0);
        if active.len() >= MAX_OBSERVED_SCOPES {
            return None;
        }
        let source = Arc::new(Projection::default());
        let projection = Arc::downgrade(&source);
        active.insert(view, projection.clone());
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(EXTERNAL_CHANGE_CHECK).await;
                let Some(source) = projection.upgrade() else {
                    break;
                };
                source.invalidate();
            }
        });
        Some(source)
    }

    pub(crate) fn changed(&self, workspace: &str) {
        let active = self.active.lock().unwrap();
        for (view, projection) in active.iter() {
            if view.workspace() == workspace {
                if let Some(source) = projection.upgrade() {
                    source.invalidate();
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
