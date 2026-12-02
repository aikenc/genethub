//! Shared token accounting for every adapter.
//!
//! Providers disagree on field names and on whether `input` already includes
//! the cached portion. This module only reads numbers; the UI subtracts cache
//! when it can and keeps tool output as its own column.

use std::collections::HashSet;

use genehub_proto::{
    ItemDelta, SessionEvent, TimelineItem, TokenUsageStatus, ToolCallDetail, ToolStatus, Usage,
};
use serde_json::Value;

/// Roughly chars/4, matching the estimator the frontend uses for the same
/// strings. Exact tokenizer counts are not available on every adapter wire.
pub fn estimate_tokens(text: &str) -> u64 {
    text.chars().count().div_ceil(4) as u64
}

pub fn merge_progress(tracked: &mut Usage, incoming: &Usage) {
    let status = incoming.token_status();
    tracked.token_usage_status = Some(
        if status == TokenUsageStatus::Unavailable
            && tracked.token_status() != TokenUsageStatus::Unavailable
        {
            TokenUsageStatus::Partial
        } else {
            status
        },
    );
    if incoming.input_tokens > 0 {
        tracked.input_tokens = incoming.input_tokens;
    }
    if incoming.output_tokens > 0 {
        tracked.output_tokens = incoming.output_tokens;
    }
    if incoming.cache_read_tokens > 0 {
        tracked.cache_read_tokens = incoming.cache_read_tokens;
    }
    if incoming.cache_write_tokens > 0 {
        tracked.cache_write_tokens = incoming.cache_write_tokens;
    }
    if incoming.llm_rounds > tracked.llm_rounds {
        tracked.llm_rounds = incoming.llm_rounds;
    }
    if incoming.tool_output_tokens > tracked.tool_output_tokens {
        tracked.tool_output_tokens = incoming.tool_output_tokens;
    }
    if incoming.cost_usd.is_some() {
        tracked.cost_usd = incoming.cost_usd;
    }
    if incoming.avg_ttft_ms.is_some() {
        tracked.avg_ttft_ms = incoming.avg_ttft_ms;
    }
    if incoming.avg_output_rate_tps.is_some() {
        tracked.avg_output_rate_tps = incoming.avg_output_rate_tps;
        tracked.output_rate_estimated = incoming.output_rate_estimated;
    }
    if incoming.compaction_count > tracked.compaction_count {
        tracked.compaction_count = incoming.compaction_count;
    }
}

pub fn tool_output_text(detail: &ToolCallDetail) -> String {
    match detail {
        ToolCallDetail::Overview { output, .. } | ToolCallDetail::Shell { output, .. } => {
            output.clone()
        }
        ToolCallDetail::Read { content, .. } => content.clone(),
        ToolCallDetail::Edit { diff, .. } => diff.clone(),
        ToolCallDetail::Write { .. } => String::new(),
        ToolCallDetail::Search { matches, .. } => matches
            .iter()
            .map(|entry| {
                if entry.preview.is_empty() {
                    entry.path.clone()
                } else {
                    format!("{}:{}", entry.path, entry.preview)
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        ToolCallDetail::Fetch { summary, .. } => summary.clone(),
        ToolCallDetail::Plan { markdown } => markdown.clone(),
        ToolCallDetail::SubAgent { items, .. } => items
            .iter()
            .map(item_tool_output)
            .collect::<Vec<_>>()
            .join("\n"),
        ToolCallDetail::Unknown { raw } => unknown_tool_output(raw),
    }
}

/// Cursor ACP puts Read/Skill results on `rawOutput.content`, not `output`.
fn unknown_tool_output(raw: &Value) -> String {
    if let Some(text) = raw.get("output").and_then(Value::as_str) {
        if !text.is_empty() {
            return text.to_string();
        }
    }
    if let Some(text) = raw
        .get("rawOutput")
        .and_then(|value| value.get("content"))
        .and_then(Value::as_str)
    {
        if !text.is_empty() {
            return text.to_string();
        }
    }
    if let Some(text) = raw.get("content").and_then(Value::as_str) {
        if !text.is_empty() {
            return text.to_string();
        }
    }
    String::new()
}

fn item_tool_output(item: &TimelineItem) -> String {
    match item {
        TimelineItem::ToolCall { detail, .. } => tool_output_text(detail),
        _ => String::new(),
    }
}

pub fn fill_usage_from_items<'a>(
    usage: &mut Usage,
    items: impl IntoIterator<Item = &'a TimelineItem>,
) {
    let estimate_tool_output = usage.tool_output_tokens == 0;
    let (mut assistant_messages, mut has_work, mut compactions) = (0_u64, false, 0);
    for item in items {
        match item {
            TimelineItem::AssistantMessage { .. } => assistant_messages += 1,
            TimelineItem::ToolCall { detail, .. } => {
                has_work = true;
                if estimate_tool_output {
                    usage.tool_output_tokens += estimate_tokens(&tool_output_text(detail));
                }
            }
            TimelineItem::Reasoning { .. } => has_work = true,
            TimelineItem::Compaction { .. } => compactions += 1,
            _ => {}
        }
    }
    if usage.llm_rounds == 0 {
        usage.llm_rounds = assistant_messages.max(u64::from(has_work));
    }
    usage.compaction_count = compactions;
}

/// Tool results that have just settled on the original (pre-overview) event.
pub fn count_tool_output(
    event: &SessionEvent,
    counted: &mut HashSet<String>,
) -> Option<(String, u64)> {
    let (turn_id, tool_id, text) = match event {
        SessionEvent::Item {
            turn_id,
            item:
                TimelineItem::ToolCall {
                    id,
                    status: ToolStatus::Ok | ToolStatus::Error | ToolStatus::Canceled,
                    detail,
                    ..
                },
        } => (turn_id, id, tool_output_text(detail)),
        SessionEvent::ItemDelta {
            turn_id,
            item_id,
            delta:
                ItemDelta::ToolStatus {
                    status: ToolStatus::Ok | ToolStatus::Error | ToolStatus::Canceled,
                    detail: Some(detail),
                    ..
                },
        } => (turn_id, item_id, tool_output_text(detail)),
        _ => return None,
    };
    (!text.is_empty() && counted.insert(tool_id.clone()))
        .then(|| (turn_id.clone(), estimate_tokens(&text)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn estimate_is_chars_over_four() {
        assert_eq!(estimate_tokens("abcd"), 1);
        assert_eq!(estimate_tokens("abcde"), 2);
    }

    #[test]
    fn cursor_acp_raw_output_counts_as_tool_out() {
        let items = vec![TimelineItem::ToolCall {
            id: "c1".into(),
            name: "Read".into(),
            status: ToolStatus::Ok,
            detail: ToolCallDetail::Unknown {
                raw: json!({"rawOutput": {"content": "abcdefgh"}}),
            },
            images: vec![],
            started_at_ms: None,
            finished_at_ms: None,
        }];
        let mut usage = Usage::default();
        fill_usage_from_items(&mut usage, &items);
        assert_eq!(usage.tool_output_tokens, 2);
    }

    #[test]
    fn missing_provider_usage_stays_zero_but_counts_rounds_tools_and_compactions() {
        // Cursor ACP omits PromptResponse.usage entirely (verified against the
        // live CLI). Per the no-estimation rule we do not invent input/output
        // tokens for it; what we can still count exactly is rounds, tool
        // output, and compactions, because those are timeline facts.
        let mut usage = Usage::default();
        fill_usage_from_items(
            &mut usage,
            &[
                TimelineItem::UserMessage {
                    origin: None,
                    id: "u".into(),
                    text: "abcd".into(),
                    attachments: Vec::new(),
                },
                TimelineItem::AssistantMessage {
                    id: "a".into(),
                    text: "abcdefgh".into(),
                    received_at_ms: None,
                },
                TimelineItem::ToolCall {
                    id: "c1".into(),
                    name: "Read".into(),
                    status: ToolStatus::Ok,
                    detail: ToolCallDetail::Unknown {
                        raw: json!({"rawOutput": {"content": "abcdefghijkl"}}),
                    },
                    images: vec![],
                    started_at_ms: None,
                    finished_at_ms: None,
                },
                TimelineItem::Compaction {
                    id: "k1".into(),
                    reason: "auto".into(),
                    received_at_ms: None,
                },
            ],
        );
        assert_eq!(
            usage.output_tokens, 0,
            "no estimation: Cursor never reported"
        );
        assert_eq!(
            usage.input_tokens, 0,
            "no estimation: Cursor never reported"
        );
        assert_eq!(usage.tool_output_tokens, 3);
        assert_eq!(usage.llm_rounds, 1);
        assert_eq!(usage.compaction_count, 1);
    }
}
