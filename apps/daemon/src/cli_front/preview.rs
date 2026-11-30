//! Project-pinned preview entries.
//!
//! Local edits commit the project-owned list before publishing directory
//! changes. The Workbench renders the confirmed entries in the project strip.

use std::path::Path;

use genehub_proto::WorkspaceInfo;
use serde_json::{json, Map, Value};

use crate::workspace::{
    owning_project_dir, read_preview_manifest, MAX_PREVIEW_ENTRIES, MAX_PREVIEW_ENTRIES_FILE_BYTES,
    PREVIEW_ENTRIES_FILE,
};

use super::output::CliFailure;

const USAGE: &str = "usage: genet preview list [--workspace <id>] | \
genet preview add --title <title> --entry <relative-path> [--open fullscreen|float] \
[--kind file|service] [--id <id>] [--workspace <id>] | \
genet preview remove <id> [--workspace <id>]";

fn business(message: impl Into<String>) -> CliFailure {
    CliFailure::business("previewEntryError", message.into(), None)
}

pub(super) fn usage_error(verb: Option<&str>, remote: bool) -> CliFailure {
    CliFailure::invalid_args(match (remote, verb) {
        (true, _) => "preview 命令只在当前机器执行，不能使用 --machine".into(),
        (false, None) => USAGE.into(),
        (false, Some(verb)) => format!("preview {verb} is not a command; {USAGE}"),
    })
}

fn project_root(info: &WorkspaceInfo) -> &Path {
    owning_project_dir(
        Path::new(&info.root),
        info.workspace_file.as_deref().map(Path::new),
    )
}

fn read_entries(path: &Path) -> Result<Vec<Value>, CliFailure> {
    let mut value = read_preview_manifest::<Value, _>(
        path,
        |error| business(format!("读取入口清单失败：{error}")),
        |error| business(format!("入口清单不是有效 JSON：{error}")),
    )?
    .unwrap_or_default();
    Ok(match value.get_mut("entries").map(Value::take) {
        Some(Value::Array(entries)) => entries,
        _ => Vec::new(),
    })
}

fn edit_entries<T>(
    path: &Path,
    edit: impl FnOnce(&mut Vec<Value>) -> Result<T, CliFailure>,
) -> Result<T, CliFailure> {
    let state = super::local_state().map_err(CliFailure::protocol)?;
    state.workspaces.projection.commit_confirmed(
        || {
            let mut entries = read_entries(path)?;
            let previous_count = entries.len();
            let result = edit(&mut entries)?;
            let count = entries.len();
            let body =
                json!({"schema": "genet.preview-entries.v1", "entries": entries}).to_string();
            if count > previous_count
                && (count > MAX_PREVIEW_ENTRIES
                    || body.len() as u64 > MAX_PREVIEW_ENTRIES_FILE_BYTES)
            {
                return Err(business("入口清单已达上限，请先移除不再使用的入口"));
            }
            let directory = path
                .parent()
                .ok_or_else(|| business("入口清单没有父目录"))?;
            std::fs::create_dir_all(directory)
                .map_err(|error| business(format!("创建 .genethub 失败：{error}")))?;
            crate::config::save_private_confirmed(path, body.as_bytes())
                .map_err(|error| business(format!("写入入口清单失败：{error}")))?;
            Ok(result)
        },
        std::convert::identity,
    )
}

pub(super) fn list(info: &WorkspaceInfo, _: Value) -> Result<Value, CliFailure> {
    let root = project_root(info);
    let entries = read_entries(&root.join(PREVIEW_ENTRIES_FILE))?;
    Ok(json!({
        "workspaceId": info.id,
        "projectRoot": root.display().to_string(),
        "entries": entries,
    }))
}

pub(super) fn normalize_add_arguments(args: &mut Map<String, Value>) -> Result<(), CliFailure> {
    let title = args["title"].as_str().expect("required title").trim();
    if title.is_empty() || title.chars().count() > 120 {
        return Err(CliFailure::invalid_args("--title must be 1-120 characters"));
    }
    let entry = args["entry"].as_str().expect("required entry");
    let relative = crate::workspace::preview_entry_path(entry)
        .ok_or_else(|| CliFailure::invalid_args("--entry must remain inside the project folder"))?;
    args.insert("title".into(), json!(title));
    args.insert("entry".into(), json!(relative));
    Ok(())
}

pub(super) fn add(info: &WorkspaceInfo, args: Value) -> Result<Value, CliFailure> {
    let title = args["title"].as_str().expect("required title");
    let relative = args["entry"].as_str().expect("required entry");
    let open_mode = args["openMode"].as_str().unwrap_or("fullscreen");
    let kind = args["kind"].as_str().unwrap_or("file");
    let folder = info
        .folders
        .first()
        .ok_or_else(|| business("项目没有可用的 folder"))?;
    let root = std::fs::canonicalize(&folder.root)
        .map_err(|error| business(format!("项目目录不可用：{error}")))?;
    crate::workspace::check_preview_entry(&root, relative)
        .map_err(|error| business(error.to_string()))?;
    let project = project_root(info);
    let path = project.join(PREVIEW_ENTRIES_FILE);
    let (pin, total) = edit_entries(&path, |entries| {
        if entries
            .iter()
            .any(|existing| existing.get("entry").and_then(Value::as_str) == Some(relative))
        {
            return Err(business(
                "这个入口文件已经固定过了；用 preview remove 后再改",
            ));
        }
        let used: std::collections::HashSet<_> = entries
            .iter()
            .filter_map(|existing| existing.get("id").and_then(Value::as_str))
            .collect();
        let id = match args["id"].as_str() {
            Some(id) => {
                if id.is_empty()
                    || id.len() > 64
                    || !id
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
                    || !id.chars().all(|c| {
                        c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-')
                    })
                {
                    return Err(CliFailure::invalid_args(
                        "--id must match [a-z0-9][a-z0-9._-]{0,63}",
                    ));
                }
                id.to_owned()
            }
            None => {
                let base = slug(title);
                let base = if base.is_empty() {
                    "entry".to_string()
                } else {
                    base
                };
                let mut candidate = base.clone();
                let mut suffix = 2;
                while used.contains(candidate.as_str()) {
                    candidate = format!("{base}-{suffix}");
                    suffix += 1;
                }
                candidate
            }
        };
        if used.contains(id.as_str()) {
            return Err(business("这个入口 id 已经存在"));
        }
        let pin = json!({
            "id": id,
            "title": title,
            "entry": relative,
            "openMode": open_mode,
            "kind": kind,
        });
        entries.push(pin.clone());
        Ok((pin, entries.len()))
    })?;
    Ok(json!({
            "workspaceId": info.id,
            "projectRoot": project.display().to_string(),
            "entry": pin,
            "total": total,
    }))
}

pub(super) fn remove(info: &WorkspaceInfo, args: Value) -> Result<Value, CliFailure> {
    let id = args["id"].as_str().expect("required preview id");
    let path = project_root(info).join(PREVIEW_ENTRIES_FILE);
    let total = edit_entries(&path, |entries| {
        let before = entries.len();
        entries.retain(|entry| entry.get("id").and_then(Value::as_str) != Some(id));
        if entries.len() == before {
            return Err(CliFailure::target_not_found("preview entry", id));
        }
        Ok(entries.len())
    })?;
    Ok(json!({
            "workspaceId": info.id,
            "removed": id,
            "total": total,
    }))
}

fn slug(value: &str) -> String {
    value
        .split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-")
        .to_ascii_lowercase()
}
