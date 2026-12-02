//! The seven core tools. Result text is what the model reads; `details` is
//! structured metadata the UI renders (for example `details.diff` for edits),
//! so both halves are part of the contract.

mod bash;
mod diff;
mod fs_tools;
mod media;
mod search;
mod self_guard;

use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{json, Value};

pub const DEFAULT_MAX_LINES: usize = 2000;
pub const DEFAULT_MAX_BYTES: usize = 50 * 1024;
pub const GREP_MAX_LINE_LENGTH: usize = 500;

/// Everything a caller needs to explain a truncation to the user without
/// re-reading the source.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TruncationResult {
    #[serde(skip)]
    pub content: String,
    pub truncated: bool,
    pub truncated_by: Option<&'static str>,
    pub total_lines: usize,
    pub total_bytes: usize,
    pub output_lines: usize,
    pub output_bytes: usize,
    pub last_line_partial: bool,
    pub first_line_exceeds_limit: bool,
    pub max_lines: usize,
    pub max_bytes: usize,
}

impl TruncationResult {
    fn build(
        content: String,
        source: &str,
        max_lines: usize,
        max_bytes: usize,
        truncated_by: Option<&'static str>,
        last_line_partial: bool,
        first_line_exceeds_limit: bool,
    ) -> Self {
        TruncationResult {
            output_lines: line_count(&content),
            output_bytes: content.len(),
            total_lines: line_count(source),
            total_bytes: source.len(),
            truncated: truncated_by.is_some(),
            truncated_by,
            last_line_partial,
            first_line_exceeds_limit,
            max_lines,
            max_bytes,
            content,
        }
    }
}

pub struct ToolResult {
    pub text: String,
    pub details: Option<Value>,
    pub is_error: bool,
}

impl ToolResult {
    pub fn ok(text: impl Into<String>) -> Self {
        ToolResult {
            text: text.into(),
            details: None,
            is_error: false,
        }
    }

    /// Failures still carry an (empty) details object so consumers can treat
    /// `details` as always-present on errors.
    pub fn error(text: impl Into<String>) -> Self {
        ToolResult {
            text: text.into(),
            details: Some(json!({})),
            is_error: true,
        }
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    /// Only attach truncation info when something was actually cut; a clean
    /// result carries no `details` at all.
    pub fn with_truncation(self, truncation: &TruncationResult) -> Self {
        if !truncation.truncated {
            return self;
        }
        let value = serde_json::to_value(truncation).unwrap_or(Value::Null);
        self.with_details(json!({ "truncation": value }))
    }
}

/// JSON Schema definitions handed to the model. Anthropic and OpenAI both
/// accept plain JSON Schema, so one description serves both.
pub fn definitions() -> Vec<Value> {
    let definitions = vec![
        json!({
            "name": "read",
            "description": format!("Read the contents of a file. Output is truncated to {DEFAULT_MAX_LINES} lines or {}KB (whichever is hit first). Use offset/limit for large files. When you need the full file, continue with offset until complete.", DEFAULT_MAX_BYTES / 1024),
            "parameters": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path to the file to read (relative or absolute)" },
                    "offset": { "type": "number", "description": "Line number to start reading from (1-indexed)" },
                    "limit": { "type": "number", "description": "Maximum number of lines to read" }
                },
                "required": ["path"]
            }
        }),
        media::definition(),
        json!({
            "name": "write",
            "description": "Write content to a file. Creates the file if it doesn't exist, overwrites if it does. Automatically creates parent directories.",
            "parameters": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path to the file to write (relative or absolute)" },
                    "content": { "type": "string", "description": "Content to write to the file" }
                },
                "required": ["path", "content"]
            }
        }),
        json!({
            "name": "edit",
            "description": "Edit a single file using exact text replacement. Every edits[].oldText must match a unique, non-overlapping region of the original file. If two changes affect the same block or nearby lines, merge them into one edit instead of emitting overlapping edits. Do not include large unchanged regions just to connect distant changes.",
            "parameters": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path to the file to edit (relative or absolute)" },
                    "edits": {
                        "type": "array",
                        "description": "One or more targeted replacements. Each edit is matched against the original file, not incrementally. Do not include overlapping or nested edits. If two changes touch the same block or nearby lines, merge them into one edit instead.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "oldText": { "type": "string", "description": "Exact text for one targeted replacement. It must be unique in the original file and must not overlap with any other edits[].oldText in the same call." },
                                "newText": { "type": "string", "description": "Replacement text for this targeted edit." }
                            },
                            "required": ["oldText", "newText"]
                        }
                    }
                },
                "required": ["path", "edits"]
            }
        }),
        json!({
            "name": "ls",
            "description": format!("List directory contents. Returns entries sorted alphabetically, with '/' suffix for directories. Includes dotfiles. Output is truncated to {} entries or {}KB (whichever is hit first).", fs_tools::LS_DEFAULT_LIMIT, DEFAULT_MAX_BYTES / 1024),
            "parameters": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Directory to list (default: current directory)" },
                    "limit": { "type": "number", "description": "Maximum number of entries to return (default: 500)" }
                }
            }
        }),
        json!({
            "name": "grep",
            "description": format!("Search file contents for a pattern. Returns matching lines with file paths and line numbers. Respects .gitignore. Output is truncated to {} matches or {}KB (whichever is hit first). Long lines are truncated to {GREP_MAX_LINE_LENGTH} chars.", search::GREP_DEFAULT_LIMIT, DEFAULT_MAX_BYTES / 1024),
            "parameters": {
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "Search pattern (regex or literal string)" },
                    "path": { "type": "string", "description": "Directory or file to search (default: current directory)" },
                    "glob": { "type": "string", "description": "Filter files by glob pattern, e.g. '*.ts' or '**/*.spec.ts'" },
                    "ignoreCase": { "type": "boolean", "description": "Case-insensitive search (default: false)" },
                    "literal": { "type": "boolean", "description": "Treat pattern as literal string instead of regex (default: false)" },
                    "context": { "type": "number", "description": "Number of lines to show before and after each match (default: 0)" },
                    "limit": { "type": "number", "description": "Maximum number of matches to return (default: 100)" }
                },
                "required": ["pattern"]
            }
        }),
        json!({
            "name": "find",
            "description": format!("Search for files by glob pattern. Returns matching file paths relative to the search directory. Respects .gitignore. Output is truncated to {} results or {}KB (whichever is hit first).", search::FIND_DEFAULT_LIMIT, DEFAULT_MAX_BYTES / 1024),
            "parameters": {
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "Glob pattern to match files, e.g. '*.ts', '**/*.json', or 'src/**/*.spec.ts'" },
                    "path": { "type": "string", "description": "Directory to search in (default: current directory)" },
                    "limit": { "type": "number", "description": "Maximum number of results (default: 1000)" }
                },
                "required": ["pattern"]
            }
        }),
        json!({
            "name": "bash",
            "description": format!("Execute a bash command in the current working directory. Returns stdout and stderr. Output is truncated to last {DEFAULT_MAX_LINES} lines or {}KB (whichever is hit first). If truncated, full output is saved to a temp file. Optionally provide a timeout in seconds.", DEFAULT_MAX_BYTES / 1024),
            "parameters": {
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "Bash command to execute" },
                    "timeout": { "type": "number", "description": "Timeout in seconds (optional, no default timeout)" }
                },
                "required": ["command"]
            }
        }),
        json!({
            "name": "request_user_input",
            "description": "Pause this turn and ask the user one to three structured questions. This never grants shell or filesystem authority. When a GeneHub Skill supplies an approval challenge, copy its challengeId exactly into the sole question id; do not invent or alter it.",
            "parameters": {
                "type": "object",
                "properties": {
                    "questions": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 3,
                        "items": {
                            "type": "object",
                            "properties": {
                                "id": { "type": "string" },
                                "header": { "type": "string" },
                                "question": { "type": "string" },
                                "options": {
                                    "type": "array",
                                    "minItems": 1,
                                    "maxItems": 5,
                                    "items": {
                                        "type": "object",
                                        "properties": {
                                            "label": { "type": "string" },
                                            "description": { "type": "string" }
                                        },
                                        "required": ["label", "description"]
                                    }
                                }
                            },
                            "required": ["id", "header", "question", "options"]
                        }
                    }
                },
                "required": ["questions"]
            }
        }),
    ];
    definitions
}

/// The details key under which read_media registers an attachment for the
/// agent loop to inject (kept behind a function so the module stays private).
pub(crate) fn media_attachment_detail_key() -> &'static str {
    media::ATTACHMENT_DETAIL
}

pub async fn execute(name: &str, args: &Value, cwd: &Path) -> ToolResult {
    match name {
        "read" => fs_tools::read(args, cwd),
        "read_media" => media::read(args, cwd),
        "write" => fs_tools::write(args, cwd),
        "edit" => fs_tools::edit(args, cwd),
        "ls" => fs_tools::ls(args, cwd),
        "grep" => search::grep(args, cwd),
        "find" => search::find(args, cwd),
        "bash" => bash::run(args, cwd).await,
        other => ToolResult::error(format!("Tool {other} not found")),
    }
}

/// Validates the built-in Agent's stopped-interaction payload before it is
/// emitted onto the daemon protocol. The daemon will independently decide
/// whether this is an ordinary question or matches one of its own challenges.
pub fn user_input(args: &Value) -> Result<Vec<genehub_proto::InteractionQuestion>, String> {
    let questions = args
        .get("questions")
        .and_then(Value::as_array)
        .ok_or_else(|| "request_user_input: 'questions' is required".to_string())?;
    if !(1..=3).contains(&questions.len()) {
        return Err("request_user_input: provide one to three questions".into());
    }
    questions
        .iter()
        .map(|question| {
            let field = |name| {
                question
                    .get(name)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| format!("request_user_input: question.{name} is required"))
            };
            let id = field("id")?.into();
            field("header")?;
            let prompt = field("question")?.into();
            let options = question
                .get("options")
                .and_then(Value::as_array)
                .filter(|options| (1..=5).contains(&options.len()))
                .ok_or("request_user_input: each question needs one to five labeled options")?;
            let options =
                options
                    .iter()
                    .enumerate()
                    .map(|(index, option)| {
                        let label = option.get("label").and_then(Value::as_str).map(str::trim)
                .filter(|label| !label.is_empty())
                .ok_or("request_user_input: each question needs one to five labeled options")?;
                        Ok::<_, &str>(genehub_proto::InteractionOption {
                            id: index.to_string(),
                            label: label.into(),
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()?;
            Ok(genehub_proto::InteractionQuestion {
                id,
                prompt,
                allow_multiple: false,
                allow_freeform: true,
                options,
            })
        })
        .collect()
}

pub(crate) fn call_item(
    id: &str,
    name: &str,
    arguments: &Value,
    result: Option<&ToolResult>,
) -> genehub_proto::TimelineItem {
    use genehub_proto::{TimelineItem, ToolCallDetail as Detail, ToolStatus};

    let text = result
        .map(|result| result.text.as_str())
        .unwrap_or_default();
    let metadata = result
        .and_then(|result| result.details.as_ref())
        .unwrap_or(&Value::Null);
    let arg = |key| arg_str(arguments, key).unwrap_or_default();
    let detail = match name {
        "bash" => Detail::Shell {
            command: arg("command"),
            output: text.into(),
            exit_code: result.and_then(|result| {
                if result.is_error {
                    text.rsplit("Command exited with code ")
                        .next()?
                        .trim()
                        .parse()
                        .ok()
                } else {
                    Some(0)
                }
            }),
        },
        "read" => Detail::Read {
            path: arg("path"),
            content: text.into(),
            truncated: metadata["truncation"]["truncated"] == true,
        },
        "write" => Detail::Write {
            path: arg("path"),
            content: arg("content"),
        },
        "edit" => Detail::Edit {
            path: arg("path"),
            diff: metadata["diff"].as_str().unwrap_or(text).into(),
        },
        "grep" | "find" | "ls" => {
            let query = match name {
                "grep" => arg("pattern"),
                "find" => arg("pattern"),
                _ => arg_str(arguments, "path")
                    .filter(|path| !path.is_empty())
                    .unwrap_or_else(|| ".".into()),
            };
            let matches = text
                .lines()
                .filter(|line| !line.is_empty() && *line != "(empty directory)")
                .take(500)
                .map(|line| {
                    let mut parts = line.splitn(3, ':');
                    if let (Some(path), Some(number), Some(preview)) =
                        (parts.next(), parts.next(), parts.next())
                    {
                        if let Ok(number) = number.parse() {
                            return genehub_proto::SearchMatch {
                                path: path.into(),
                                line: Some(number),
                                preview: preview.into(),
                            };
                        }
                    }
                    genehub_proto::SearchMatch {
                        path: line.into(),
                        line: None,
                        preview: String::new(),
                    }
                })
                .collect();
            Detail::Search { query, matches }
        }
        _ => {
            let mut raw = json!({ "arguments": arguments });
            if result.is_some() {
                raw["output"] = json!(text);
                if !metadata.is_null() {
                    raw["details"] = metadata.clone();
                }
            }
            Detail::Unknown { raw }
        }
    };
    let status = match result {
        None => ToolStatus::Pending,
        Some(result) if result.is_error => ToolStatus::Error,
        Some(_) => ToolStatus::Ok,
    };
    TimelineItem::ToolCall {
        id: id.into(),
        name: name.into(),
        status,
        detail,
        images: Vec::new(),
        started_at_ms: None,
        finished_at_ms: None,
    }
}

pub fn resolve_path(cwd: &Path, raw: &str) -> PathBuf {
    let path = Path::new(raw);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

pub fn arg_str(args: &Value, key: &str) -> Option<String> {
    args.get(key)?.as_str().map(|s| s.to_string())
}

pub fn arg_usize(args: &Value, key: &str) -> Option<usize> {
    let value = args.get(key)?;
    value
        .as_u64()
        .or_else(|| value.as_f64().map(|f| f as u64))
        .map(|v| v as usize)
}

pub fn arg_bool(args: &Value, key: &str) -> bool {
    args.get(key).and_then(|v| v.as_bool()).unwrap_or(false)
}

fn line_count(content: &str) -> usize {
    if content.is_empty() {
        return 0;
    }
    content.lines().count()
}

/// Keeps the head of the output; used by everything except bash.
pub fn truncate_head(source: &str, max_lines: usize, max_bytes: usize) -> TruncationResult {
    let lines: Vec<&str> = source.lines().collect();
    let mut kept: Vec<&str> = Vec::new();
    let mut bytes = 0usize;
    let mut truncated_by = None;
    let mut first_line_exceeds_limit = false;

    for (index, line) in lines.iter().enumerate() {
        if index >= max_lines {
            truncated_by = Some("lines");
            break;
        }
        let projected = bytes + line.len() + usize::from(index > 0);
        if projected > max_bytes {
            truncated_by = Some("bytes");
            first_line_exceeds_limit = index == 0;
            break;
        }
        bytes = projected;
        kept.push(line);
    }

    TruncationResult::build(
        kept.join("\n"),
        source,
        max_lines,
        max_bytes,
        truncated_by,
        false,
        first_line_exceeds_limit,
    )
}

/// Keeps the tail; what you want for command logs.
pub fn truncate_tail(source: &str, max_lines: usize, max_bytes: usize) -> TruncationResult {
    let lines: Vec<&str> = source.lines().collect();
    let mut start = 0usize;
    let mut truncated_by = None;

    if lines.len() > max_lines {
        start = lines.len() - max_lines;
        truncated_by = Some("lines");
    }

    let mut kept = lines[start..].join("\n");
    while kept.len() > max_bytes && start < lines.len() {
        start += 1;
        truncated_by = Some("bytes");
        kept = lines[start..].join("\n");
    }

    TruncationResult::build(
        kept,
        source,
        max_lines,
        max_bytes,
        truncated_by,
        false,
        false,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_tool_items_keep_commands_and_located_search_results() {
        use genehub_proto::{TimelineItem::ToolCall, ToolCallDetail, ToolStatus};
        let command = json!({ "command": "false" });
        let pending = call_item("x", "bash", &command, None);
        let failed = call_item(
            "x",
            "bash",
            &command,
            Some(&ToolResult::error("Command exited with code 7")),
        );
        assert!(
            matches!(pending, ToolCall { status: ToolStatus::Pending, detail: ToolCallDetail::Shell { command, exit_code: None, .. }, .. } if command == "false")
        );
        assert!(matches!(
            failed,
            ToolCall {
                status: ToolStatus::Error,
                detail: ToolCallDetail::Shell {
                    exit_code: Some(7),
                    ..
                },
                ..
            }
        ));
        let search = call_item(
            "y",
            "grep",
            &json!({"pattern": "answer"}),
            Some(&ToolResult::ok("a.rs:12:answer\nb.txt")),
        );
        assert!(
            matches!(search, ToolCall { detail: ToolCallDetail::Search { query, matches }, .. }
            if query == "answer" && matches[0].line == Some(12) && matches[0].preview == "answer"
                && matches[1].path == "b.txt" && matches[1].line.is_none())
        );
    }

    #[test]
    fn every_definition_has_a_dispatch_arm() {
        let names: Vec<String> = definitions()
            .iter()
            .map(|d| d["name"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(names.len(), 9);
        for name in [
            "read",
            "read_media",
            "write",
            "edit",
            "ls",
            "grep",
            "find",
            "bash",
            "request_user_input",
        ] {
            assert!(names.contains(&name.to_string()), "missing {name}");
        }
    }

    #[test]
    fn user_input_requires_bounded_structured_questions() {
        assert!(user_input(&json!({"questions": [{
            "id": "challenge",
            "header": "项目接管",
            "question": "是否应用？",
            "options": [{"label": "确认", "description": "apply once"}]
        }]}))
        .is_ok());
        assert!(user_input(&json!({"questions": []})).is_err());
        assert!(user_input(&json!({"questions": [{"id": "x"}]})).is_err());
    }

    #[test]
    fn head_truncation_reports_which_limit_was_hit() {
        let text = (1..=10)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        let result = truncate_head(&text, 3, DEFAULT_MAX_BYTES);
        assert_eq!(result.content, "1\n2\n3");
        assert!(result.truncated);
        assert_eq!(result.truncated_by, Some("lines"));
        assert_eq!(result.total_lines, 10);
        assert_eq!(result.output_lines, 3);

        let byte_limited = truncate_head(&text, 100, 5);
        assert_eq!(byte_limited.truncated_by, Some("bytes"));
    }

    #[test]
    fn untruncated_output_is_marked_as_such() {
        let result = truncate_head("a\nb", DEFAULT_MAX_LINES, DEFAULT_MAX_BYTES);
        assert!(!result.truncated);
        assert_eq!(result.truncated_by, None);
        assert_eq!(result.content, "a\nb");
    }

    #[test]
    fn tail_truncation_keeps_the_last_lines() {
        let text = (1..=10)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        let result = truncate_tail(&text, 3, DEFAULT_MAX_BYTES);
        assert_eq!(result.content, "8\n9\n10");
        assert_eq!(result.truncated_by, Some("lines"));
    }

    #[test]
    fn truncation_details_are_only_attached_when_truncated() {
        let clean = truncate_head("a", DEFAULT_MAX_LINES, DEFAULT_MAX_BYTES);
        assert!(ToolResult::ok("a")
            .with_truncation(&clean)
            .details
            .is_none());

        let cut = truncate_head("a\nb\nc", 1, DEFAULT_MAX_BYTES);
        let details = ToolResult::ok("a").with_truncation(&cut).details.unwrap();
        assert_eq!(details["truncation"]["truncatedBy"], "lines");
        assert_eq!(details["truncation"]["totalLines"], 3);
        assert!(details["truncation"].get("content").is_none());
    }

    #[test]
    fn errors_carry_an_empty_details_object_like_pi() {
        let result = ToolResult::error("boom");
        assert!(result.is_error);
        assert_eq!(result.details.unwrap(), json!({}));
    }

    #[test]
    fn relative_paths_resolve_against_cwd() {
        assert_eq!(
            resolve_path(Path::new("/work"), "src/main.rs"),
            Path::new("/work/src/main.rs")
        );
        assert_eq!(
            resolve_path(Path::new("/work"), "/etc/hosts"),
            Path::new("/etc/hosts")
        );
    }
}
