//! Round records and trunk pagination.
//!
//! A `RoundRecord` in the history archive represents the folded state of
//! one user request (`docs/session-storage.md` §3.1). It carries no item ids
//! and no trunk summaries on purpose — work items are located by path
//! (`history/r-NNN/t-NNNN.jsonl`) and trunk summaries live in that round's own
//! index — so nothing here grows with how long the round ran.
//!
//! Deliberately narrower than the proposal's full shape: no `contended` or
//! `workspaceDelta` field, because nothing populates them yet
//! (`docs/agent-analysis-substrate-proposal.md` §8 step 5) — an empty-looking
//! field would be a false claim of completeness (rule D).

use std::borrow::Borrow;
use std::collections::HashMap;

use genehub_proto::{
    BlobKind, BlobOverview, RoundBatch, RoundBatchSummary, RoundTiming, RoundTrunk,
    RoundTrunkSummary, TimelineItem, ToolCallDetail,
};
use serde::{Deserialize, Serialize};

use super::overview;

/// Bumped whenever `RoundRecord`'s on-disk shape changes in a way an old
/// reader could misread rather than merely ignore. A reader that meets a
/// version it does not know must fall back to a read-only, ledger-less view
/// of the session rather than guess at the new fields' meaning.
///
/// 4: the path-as-index relayout. `itemIds` and `trunkSummaries` are gone,
/// `ord` and `trunkCount` arrived, and `outcome` became optional so a round is
/// on disk the moment it opens rather than only once it settles.
pub const SCHEMA_VERSION: u32 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RoundOutcome {
    Completed,
    Failed,
    /// The interaction that was blocking this round ended without a
    /// continuation (a permission denied, or an interaction canceled) — no
    /// further adapter turn will happen for this request.
    Canceled,
    /// A later `session.send` did not name this round with `continuesRound`,
    /// so it was cut loose rather than left open forever (§3.2 direction 0).
    Superseded,
}

/// One round: the durable, referenceable unit of "what happened for one user
/// request" (G8).
///
/// Written twice — once provisionally when the round opens, once complete when
/// it settles — and read last-wins per `round_id`, so the file stays
/// append-only while a crashed daemon still leaves evidence that the request
/// existed. `outcome` is `None` on the provisional line; a `None` read back
/// from disk for a round nobody is running means the daemon died mid-request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoundRecord {
    pub schema_version: u32,
    pub round_id: String,
    /// Position in the session, and the round's own directory name
    /// (`history/r-{ord:03}`). This is the whole mapping from the protocol's
    /// `roundId` to storage — resolved from the history, which any reader has
    /// already loaded before it can ask for a round.
    pub ord: u32,
    /// The user message that opened this round, if it had one.
    #[serde(default)]
    pub user_item_id: Option<String>,
    pub started_at_ms: i64,
    pub ended_at_ms: i64,
    /// `None` while the round is still open.
    #[serde(default)]
    pub outcome: Option<RoundOutcome>,
    /// Upstream adapter turn ids folded into this round, in order.
    #[serde(default)]
    pub adapter_turn_ids: Vec<String>,
    /// Time this round spent waiting on a human, across every pause. Not
    /// counted as the agent's own working time.
    #[serde(default)]
    pub blocked_ms: i64,
    /// `true` for a record backfilled from a session that predates the round
    /// ledger, where one adapter turn is treated as one round because the
    /// real stitching (approvals, guidance, `continuesRound`) was never
    /// recorded. A round settled live by the daemon always reports `false`.
    #[serde(default)]
    pub synthesized: bool,
    /// How many trunks this round closed. The trunk summaries themselves live
    /// in each archived trunk header; keeping only the count here is what
    /// stops a day-long round from writing a quarter-megabyte line.
    #[serde(default)]
    pub trunk_count: u32,
    /// Optional single-line preview of the user message that opened this round,
    /// so Agents searching `history/` can match user intent to `roundId`
    /// on the same line without changing the schema version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_preview: Option<String>,
}

pub type TrunkSummary = RoundTrunkSummary;

/// Once a batch has accumulated this many LLM rounds, the next reasoning block
/// is useful enough to become the title of a fresh semantic batch.
pub const BATCH_REASONING_ROUND_THRESHOLD: u32 = 16;
/// A tool-only run still needs a bounded fallback when the agent provides no
/// narration or reasoning boundary at all.
pub const BATCH_MAX_ROUNDS: u32 = 64;
/// Reasoning is a blob too. Keep a wider storage safety bound so a malformed
/// or unusually chatty adapter cannot grow one batch without limit, while
/// leaving normal grouping driven by semantic tool boundaries.
pub const BATCH_MAX_BLOBS: u32 = 128;
/// Once a trunk has passed this many LLM rounds, its next semantic batch starts
/// a new trunk. This is deliberately a soft threshold: a batch is never cut in
/// half merely to make the number exact.
pub const TRUNK_ROUND_THRESHOLD: u32 = 100;
/// Hard storage bound for one trunk. An adapter that never reports LLM rounds
/// (or a model that never narrates) would otherwise grow a single trunk
/// without limit; at a batch boundary past this many blobs the trunk closes
/// regardless of the round counter.
pub const TRUNK_MAX_BLOBS: u32 = 500;

pub(super) enum TrunkItem {
    Monologue,
    Reasoning,
    ToolCall,
    /// A marker ends its own trunk after the preceding work.
    Compaction,
}

impl TrunkItem {
    pub(super) fn from_item(item: &TimelineItem) -> Option<Self> {
        Some(match item {
            TimelineItem::AssistantMessage { .. } => Self::Monologue,
            TimelineItem::Reasoning { .. } => Self::Reasoning,
            TimelineItem::ToolCall { .. } => Self::ToolCall,
            TimelineItem::Compaction { .. } => Self::Compaction,
            _ => return None,
        })
    }
}

/// Wall-clock and tool-time facts one item contributes to its batch/trunk.
#[derive(Debug, Clone, Copy, Default)]
struct ItemTiming {
    pub started_at_ms: Option<i64>,
    pub finished_at_ms: Option<i64>,
    pub tool_duration_ms: Option<u64>,
}

fn elapsed_ms(start: Option<i64>, end: Option<i64>) -> Option<u64> {
    u64::try_from(i128::from(end?) - i128::from(start?)).ok()
}

impl ItemTiming {
    fn include(&mut self, item: Self) {
        self.started_at_ms = self.started_at_ms.or(item.started_at_ms);
        self.finished_at_ms = self.finished_at_ms.max(item.finished_at_ms);
        if let Some(duration) = item.tool_duration_ms {
            self.tool_duration_ms = Some(
                self.tool_duration_ms
                    .unwrap_or_default()
                    .saturating_add(duration),
            );
        }
    }

    fn elapsed(self) -> Option<u64> {
        elapsed_ms(self.started_at_ms, self.finished_at_ms)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Boundary {
    Continue,
    Batch,
    TrunkBefore,
    TrunkAfter,
}

/// The same boundary calculation drives live rollover and the saved work view.
#[derive(Default, Debug, Clone)]
pub(super) struct TrunkBuilder {
    batch_rounds: u32,
    batch_blobs: u32,
    trunk_rounds: u32,
    trunk_blobs: u32,
    has_batch: bool,
}

impl TrunkBuilder {
    pub(super) fn push(&mut self, item: TrunkItem, rounds: u32) -> Boundary {
        if matches!(item, TrunkItem::Compaction) {
            *self = Self::default();
            return Boundary::TrunkAfter;
        }
        let blob = !matches!(item, TrunkItem::Monologue);
        let next_rounds = self.batch_rounds.saturating_add(rounds);
        let split = match item {
            TrunkItem::Monologue => self.has_batch,
            TrunkItem::Reasoning => next_rounds > BATCH_REASONING_ROUND_THRESHOLD,
            TrunkItem::ToolCall => next_rounds > BATCH_MAX_ROUNDS,
            TrunkItem::Compaction => unreachable!(),
        } || blob && self.batch_blobs >= BATCH_MAX_BLOBS;
        let boundary = if (split || !self.has_batch)
            && (self.trunk_rounds > TRUNK_ROUND_THRESHOLD || self.trunk_blobs >= TRUNK_MAX_BLOBS)
        {
            *self = Self::default();
            Boundary::TrunkBefore
        } else if split {
            self.batch_rounds = 0;
            self.batch_blobs = 0;
            Boundary::Batch
        } else {
            Boundary::Continue
        };
        self.has_batch = true;
        self.batch_rounds = self.batch_rounds.saturating_add(rounds);
        self.trunk_rounds = self.trunk_rounds.saturating_add(rounds);
        self.batch_blobs += u32::from(blob);
        self.trunk_blobs += u32::from(blob);
        boundary
    }
}

fn first_sentence(text: &str) -> String {
    let text = text.trim();
    let mut end = text.len();
    for (index, character) in text.char_indices() {
        if matches!(character, '。' | '！' | '？' | '.' | '!' | '?' | '\n') {
            let candidate = index + character.len_utf8();
            if text[..candidate]
                .chars()
                .filter(|character| !character.is_whitespace())
                .count()
                > 15
            {
                end = candidate;
                break;
            }
        }
    }
    overview::clip(text[..end].trim(), 100)
}

/// The wall-clock and tool-time facts one timeline item contributes to its
/// batch/trunk. Monologue and reasoning carry no timestamps; only tool calls
/// know when they started and finished.
fn item_timing(item: &TimelineItem) -> ItemTiming {
    match item {
        TimelineItem::ToolCall {
            started_at_ms,
            finished_at_ms,
            ..
        } => {
            let duration_ms = elapsed_ms(*started_at_ms, *finished_at_ms);
            ItemTiming {
                started_at_ms: *started_at_ms,
                finished_at_ms: *finished_at_ms,
                tool_duration_ms: duration_ms,
            }
        }
        // A monologue/reasoning/compaction marks its own instant: it starts
        // the batch clock when it leads and never extends the tool total.
        TimelineItem::AssistantMessage {
            received_at_ms: Some(at),
            ..
        }
        | TimelineItem::Reasoning {
            received_at_ms: Some(at),
            ..
        }
        | TimelineItem::Compaction {
            received_at_ms: Some(at),
            ..
        } => ItemTiming {
            started_at_ms: Some(*at),
            finished_at_ms: Some(*at),
            tool_duration_ms: None,
        },
        _ => ItemTiming::default(),
    }
}

/// A final reasoning stream may run for minutes without creating another
/// timeline item. Close the last batch at the terminal event rather than at
/// the first reasoning token, or its displayed duration omits that work.
pub fn extend_last_span(trunk: &mut RoundTrunk, finished_at_ms: i64) {
    let last = trunk
        .batches
        .iter_mut()
        .rev()
        .find(|batch| batch.summary.marker.is_none());
    let timing = std::iter::once(&mut trunk.summary.timing)
        .chain(last.map(|batch| &mut batch.summary.timing));
    for section in timing {
        if let Some(start) = section.started_at_ms {
            let elapsed = finished_at_ms.saturating_sub(start).max(0) as u64;
            section.duration_ms = Some(section.duration_ms.unwrap_or(0).max(elapsed));
        }
    }
}

/// Subtracts permission and guidance waits from time spent working.
pub fn exclude_blocked(trunk: &mut RoundTrunk, intervals: &[(i64, i64)]) {
    if intervals.is_empty() {
        return;
    }
    let sections = std::iter::once(&mut trunk.summary.timing).chain(
        trunk
            .batches
            .iter_mut()
            .map(|batch| &mut batch.summary.timing),
    );
    for section in sections {
        section.duration_ms = section
            .started_at_ms
            .zip(section.duration_ms)
            .map(|(start, duration)| net_of_blocked(start, duration, intervals));
    }
}

fn net_of_blocked(start: i64, duration: u64, intervals: &[(i64, i64)]) -> u64 {
    let end = start.saturating_add(duration as i64);
    let blocked: u64 = intervals
        .iter()
        .map(|&(block_start, block_end)| {
            (end.min(block_end) - start.max(block_start)).max(0) as u64
        })
        .sum();
    duration.saturating_sub(blocked)
}

/// Rebuilds trunks, batches and blob rows from the items the round owns.
pub fn trunks_from_items(items: &[TimelineItem]) -> Vec<RoundTrunk> {
    trunks_from_items_with_rounds(items, &HashMap::new())
}

pub fn trunks_from_items_with_rounds(
    items: &[impl Borrow<TimelineItem>],
    llm_round_deltas: &HashMap<String, u32>,
) -> Vec<RoundTrunk> {
    let delta = |item: &TimelineItem| llm_round_deltas.get(item.id()).copied().unwrap_or_default();
    let mut shape = TrunkBuilder::default();
    let mut start = None;
    let mut batches = Vec::new();
    let mut trunks = Vec::new();
    for (index, item) in items.iter().map(Borrow::borrow).enumerate() {
        let Some(kind) = TrunkItem::from_item(item) else {
            continue;
        };
        let boundary = shape.push(kind, delta(item));
        if boundary != Boundary::Continue {
            if let Some(from) = start.take() {
                batches.push(from..index);
            }
            if boundary == Boundary::TrunkAfter {
                batches.push(index..index + 1);
            }
            if matches!(boundary, Boundary::TrunkBefore | Boundary::TrunkAfter) {
                trunks.push(fold_trunk(items, trunks.len() as u32, &batches, delta));
                batches.clear();
            }
            if boundary == Boundary::TrunkAfter {
                continue;
            }
        }
        start.get_or_insert(index);
    }
    if let Some(from) = start {
        batches.push(from..items.len());
    }
    if !batches.is_empty() {
        trunks.push(fold_trunk(items, trunks.len() as u32, &batches, delta));
    }
    trunks
}

fn timing_summary(timing: ItemTiming, rounds: u32) -> RoundTiming {
    RoundTiming {
        llm_rounds: Some(u64::from(rounds)),
        started_at_ms: timing.started_at_ms,
        duration_ms: timing.elapsed(),
        tool_duration_ms: Some(timing.tool_duration_ms.unwrap_or_default()),
    }
}

fn fold_trunk(
    items: &[impl Borrow<TimelineItem>],
    index: u32,
    ranges: &[std::ops::Range<usize>],
    delta: impl Fn(&TimelineItem) -> u32,
) -> RoundTrunk {
    let mut trunk_timing = ItemTiming::default();
    let mut trunk_rounds = 0u32;
    let mut trunk_blobs = 0;
    let mut opening_monologue = None;
    let mut batches = Vec::with_capacity(ranges.len());
    for range in ranges {
        let first = items[range.start].borrow();
        let marker = match first {
            TimelineItem::Compaction { reason, .. } => Some(reason.clone()),
            _ => None,
        };
        let mut monologue = None;
        let mut reasoning = None;
        let (mut blob_count, mut tool_count, mut rounds) = (0, 0, 0u32);
        let mut timing = ItemTiming::default();
        let mut blobs = Vec::new();
        for item in items[range.clone()].iter().map(Borrow::borrow) {
            if TrunkItem::from_item(item).is_none() {
                continue;
            }
            rounds = rounds.saturating_add(delta(item));
            match item {
                TimelineItem::AssistantMessage { text, .. } => {
                    monologue.get_or_insert(text.as_str());
                    opening_monologue.get_or_insert(text.as_str());
                }
                TimelineItem::Reasoning { text, .. } => {
                    reasoning.get_or_insert(text.as_str());
                    blob_count += 1;
                }
                TimelineItem::ToolCall { .. } => {
                    tool_count += 1;
                    blob_count += 1;
                }
                TimelineItem::Compaction { .. } => continue,
                _ => continue,
            }
            let item_timing = item_timing(item);
            timing.include(item_timing);
            trunk_timing.include(item_timing);
            blobs.extend(blob_overviews(item));
        }
        let text = if marker.is_some() {
            "上下文压缩".to_owned()
        } else {
            monologue
                .into_iter()
                .chain(reasoning)
                .map(|text| overview::shorten(text, 100))
                .find(|text| !text.is_empty())
                .unwrap_or_else(|| format!("调用了 {tool_count} 次工具"))
        };
        trunk_rounds = trunk_rounds.saturating_add(rounds);
        trunk_blobs += blob_count;
        batches.push(RoundBatch {
            summary: RoundBatchSummary {
                index: batches.len() as u32,
                first_item_id: first.id().to_owned(),
                blob_count,
                text,
                marker,
                timing: timing_summary(timing, rounds),
            },
            monologue: monologue.filter(|text| !text.is_empty()).map(str::to_owned),
            blobs,
        });
    }
    let title = opening_monologue
        .map(first_sentence)
        .filter(|text| !text.is_empty())
        .or_else(|| {
            batches
                .iter()
                .find(|batch| batch.summary.marker.is_none())
                .map(|batch| overview::clip(&batch.summary.text, 32))
        })
        .unwrap_or_else(|| "工作过程".into());
    let batches = split_produced_image_batches(batches);
    RoundTrunk {
        summary: RoundTrunkSummary {
            index,
            first_item_id: items[ranges[0].start].borrow().id().to_owned(),
            blob_count: trunk_blobs,
            title,
            batches: batches.iter().map(|batch| batch.summary.clone()).collect(),
            timing: timing_summary(trunk_timing, trunk_rounds),
        },
        batches,
    }
}

/// Search-friendly overview, input (up to 160 chars preserving head/tail), and output tail (up to 2x80 chars) for on-disk `t-NNNN.jsonl` rows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BlobSearchHint {
    pub overview: Option<String>,
    pub input: Option<String>,
    pub output: Option<String>,
}

pub fn smart_clip_input(text: &str, max: usize) -> String {
    let clean = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let count = clean.chars().count();
    if count <= max {
        return clean;
    }
    if max <= 3 {
        return overview::clip(&clean, max);
    }
    let head_len = (max - 3) / 2;
    let tail_len = max - 3 - head_len;
    let head: String = clean.chars().take(head_len).collect();
    let tail: String = clean.chars().skip(count - tail_len).collect();
    format!("{head} … {tail}")
}

pub fn tail_excerpt_output(text: &str) -> Option<String> {
    let lines: Vec<String> = text
        .lines()
        .map(str::trim)
        .filter(|line| {
            !(line.is_empty() || line.starts_with("… 已省略 ") && line.ends_with(" 行 …"))
        })
        .map(|line| overview::clip(line, 80))
        .collect();
    if lines.is_empty() {
        return None;
    }
    let start = lines.len().saturating_sub(2);
    Some(lines[start..].join(" | "))
}

pub fn blob_search_hint(item: &TimelineItem) -> Option<BlobSearchHint> {
    match item {
        TimelineItem::Reasoning { text, .. } => {
            let shortened = overview::shorten(text, overview::TRUNK_REASONING_CHARS);
            (!shortened.is_empty()).then_some(BlobSearchHint {
                overview: Some(shortened),
                input: None,
                output: None,
            })
        }
        TimelineItem::ToolCall { detail, .. } => {
            let (_, raw_input, raw_output) = overview::tool_text(detail);
            let clean_input = smart_clip_input(&raw_input, 160);
            let clean_input = (!clean_input.is_empty()).then_some(clean_input);
            let clean_output = tail_excerpt_output(&raw_output);
            if clean_input.is_none() && clean_output.is_none() {
                None
            } else {
                Some(BlobSearchHint {
                    overview: None,
                    input: clean_input,
                    output: clean_output,
                })
            }
        }
        _ => None,
    }
}

/// The compact rows for one work item: one for the work itself, plus one per
/// image its result carried. Image rows take a synthetic id
/// (`<tool item>:img:<n>`) — the same id the pump's blob writer used — so the
/// regular ref merge addresses their produced-image payloads.
pub fn blob_overviews(item: &TimelineItem) -> Vec<BlobOverview> {
    let (kind, overview, started_at_ms, duration_ms, tool_kind, status) = match item {
        TimelineItem::Reasoning { text, .. } => {
            (BlobKind::Reasoning, text.clone(), None, None, None, None)
        }
        TimelineItem::ToolCall {
            name,
            detail,
            status,
            started_at_ms,
            finished_at_ms,
            ..
        } => {
            let (overview, tool_kind) = match detail {
                ToolCallDetail::Overview {
                    overview,
                    tool_kind,
                    ..
                } => (overview.clone(), Some(*tool_kind)),
                _ => (name.clone(), None),
            };
            let duration_ms = elapsed_ms(*started_at_ms, *finished_at_ms);
            (
                BlobKind::ToolCall,
                overview,
                *started_at_ms,
                duration_ms,
                tool_kind,
                Some(*status),
            )
        }
        _ => return Vec::new(),
    };
    let mut rows = vec![BlobOverview {
        item_id: item.id().to_string(),
        kind,
        overview,
        blob: None,
        thumb: None,
        path: None,
        started_at_ms,
        duration_ms,
        tool_kind,
        status,
    }];
    if let TimelineItem::ToolCall { id, images, .. } = item {
        for (index, image) in images.iter().enumerate() {
            rows.push(BlobOverview {
                item_id: format!("{id}:img:{index}"),
                kind: BlobKind::Image,
                overview: image.alt.clone(),
                blob: None,
                thumb: image.thumb.clone(),
                path: image.path.clone(),
                started_at_ms: None,
                duration_ms: None,
                tool_kind: None,
                status: None,
            });
        }
    }
    rows
}

/// Session-directory originals the agent produced. Read images keep a
/// workspace path outside this prefix and stay with the tool batch.
pub fn is_produced_image_path(path: &str) -> bool {
    let normalized = path.trim_start_matches('/');
    normalized.contains(".genethub/sessions/") && normalized.contains("/images/")
}

pub fn is_produced_image(row: &BlobOverview) -> bool {
    row.kind == BlobKind::Image
        && match row.path.as_deref() {
            Some(path) => is_produced_image_path(path),
            None => row.thumb.is_some(),
        }
}

/// Pulls produced-image rows out of each work batch and places them in the
/// following batch so the process stream is tools, then one gallery per
/// semantic batch — not one gallery per tool.
pub fn split_produced_image_batches(batches: Vec<RoundBatch>) -> Vec<RoundBatch> {
    let mut out = Vec::new();
    for batch in batches {
        if batch.summary.marker.is_some() {
            out.push(batch);
            continue;
        }
        let mut work = Vec::new();
        let mut produced = Vec::new();
        for row in batch.blobs {
            if is_produced_image(&row) {
                produced.push(row);
            } else {
                work.push(row);
            }
        }
        let has_work = !work.is_empty()
            || batch
                .monologue
                .as_ref()
                .is_some_and(|text| !text.trim().is_empty());
        if has_work || produced.is_empty() {
            out.push(RoundBatch {
                blobs: work,
                ..batch
            });
        }
        if let Some(first) = produced.first() {
            out.push(RoundBatch {
                summary: RoundBatchSummary {
                    index: 0,
                    first_item_id: first.item_id.clone(),
                    blob_count: produced.len() as u32,
                    text: format!("{} 张图片", produced.len()),
                    marker: None,
                    timing: RoundTiming::default(),
                },
                monologue: None,
                blobs: produced,
            });
        }
    }
    for (index, batch) in out.iter_mut().enumerate() {
        batch.summary.index = index as u32;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_result(i: u32) -> TimelineItem {
        TimelineItem::ToolCall {
            id: format!("tool-{i}"),
            name: "read".into(),
            status: genehub_proto::ToolStatus::Ok,
            detail: ToolCallDetail::Read {
                path: "fixture.txt".into(),
                content: "fixture".into(),
                truncated: false,
            },
            images: Vec::new(),
            started_at_ms: Some(i64::from(i) * 10),
            finished_at_ms: Some(i64::from(i) * 10 + 5),
        }
    }

    #[test]
    fn process_projection_keeps_all_items_and_timings_across_rollovers() {
        let note = |id: &str, text: &str| TimelineItem::AssistantMessage {
            id: id.into(),
            text: text.into(),
            received_at_ms: None,
        };
        let mut items: Vec<_> = (0..TRUNK_MAX_BLOBS).map(read_result).collect();
        items.extend([note("first", "开始写入"), note("second", "写入完成")]);
        let projected = trunks_from_items(&items);
        assert_eq!(projected.len(), 2);
        assert_eq!(projected[0].summary.blob_count, TRUNK_MAX_BLOBS);
        assert_eq!(
            projected[0].summary.timing.duration_ms,
            Some(u64::from(TRUNK_MAX_BLOBS) * 10 - 5)
        );
        assert_eq!(
            projected[0].summary.timing.tool_duration_ms,
            Some(u64::from(TRUNK_MAX_BLOBS) * 5)
        );
        assert_eq!(
            projected[0]
                .batches
                .iter()
                .map(|batch| batch.blobs.len())
                .sum::<usize>(),
            TRUNK_MAX_BLOBS as usize
        );
        assert!(projected[0]
            .batches
            .iter()
            .all(|batch| batch.summary.blob_count <= BATCH_MAX_BLOBS));
        assert_eq!(projected[1].summary.title, "开始写入");
        assert_eq!(
            projected[1]
                .batches
                .iter()
                .map(|batch| batch.monologue.as_deref())
                .collect::<Vec<_>>(),
            [Some("开始写入"), Some("写入完成")]
        );
    }

    #[test]
    fn reasoning_and_trunk_boundaries_follow_reported_rounds() {
        for before in [15, 16] {
            let mut items: Vec<_> = (0..before).map(read_result).collect();
            items.push(TimelineItem::Reasoning {
                id: "reason".into(),
                text: "开始检查".into(),
                received_at_ms: None,
            });
            let deltas = items.iter().map(|item| (item.id().into(), 1)).collect();
            let first = &trunks_from_items_with_rounds(&items, &deltas)[0];
            assert_eq!(first.batches.len(), if before == 16 { 2 } else { 1 });
            assert_eq!(first.batches.last().unwrap().summary.text, "开始检查");
        }
        let mut items: Vec<_> = (0..101).map(read_result).collect();
        items.push(TimelineItem::AssistantMessage {
            id: "next".into(),
            text: "下一阶段".into(),
            received_at_ms: None,
        });
        let deltas = items.iter().map(|item| (item.id().into(), 1)).collect();
        let trunks = trunks_from_items_with_rounds(&items, &deltas);
        assert_eq!(trunks.len(), 2);
        assert_eq!(trunks[0].summary.timing.llm_rounds, Some(101));
        assert_eq!(
            trunks[0]
                .batches
                .iter()
                .filter_map(|batch| batch.summary.timing.llm_rounds)
                .sum::<u64>(),
            101
        );
        assert_eq!(trunks[1].summary.first_item_id, "next");
    }

    #[test]
    fn empty_process_and_marker_only_trunks_remain_distinct() {
        assert!(trunks_from_items(&[]).is_empty());
        let marker = |id: &str, reason: &str| TimelineItem::Compaction {
            id: id.into(),
            reason: reason.into(),
            received_at_ms: None,
        };
        let trunks = trunks_from_items(&[
            marker("before", "auto"),
            marker("again", "manual"),
            read_result(0),
        ]);
        assert_eq!(trunks.len(), 3);
        assert_eq!(trunks[0].summary.batches[0].marker.as_deref(), Some("auto"));
        assert_eq!(
            trunks[1].summary.batches[0].marker.as_deref(),
            Some("manual")
        );
        assert_eq!(trunks[2].summary.title, "调用了 1 次工具");
    }

    #[test]
    fn a_tool_only_batch_closes_at_sixty_four_rounds_via_rebuild() {
        // The same shape must come out of a rebuild from items, because the
        // live round's open trunk is rebuilt from memory rather than read
        // from the builder that streamed it.
        let items: Vec<TimelineItem> = (0..BATCH_MAX_ROUNDS + 1)
            .map(|index| TimelineItem::ToolCall {
                id: format!("t{index}"),
                name: "grep".into(),
                status: genehub_proto::ToolStatus::Ok,
                detail: ToolCallDetail::Shell {
                    command: "grep".into(),
                    output: String::new(),
                    exit_code: Some(0),
                },
                images: vec![],
                started_at_ms: None,
                finished_at_ms: None,
            })
            .collect();
        let llm_rounds: HashMap<String, u32> = items
            .iter()
            .map(|item| (item.id().to_string(), 1))
            .collect();
        let trunks = trunks_from_items_with_rounds(&items, &llm_rounds);
        assert_eq!(trunks.len(), 1);
        assert_eq!(trunks[0].summary.batches.len(), 2);
        assert_eq!(trunks[0].summary.batches[0].blob_count, 64);
        assert_eq!(
            trunks[0].summary.batches[0].timing.llm_rounds,
            Some(BATCH_MAX_ROUNDS as u64)
        );
        assert_eq!(trunks[0].summary.batches[1].blob_count, 1);
        assert_eq!(trunks[0].summary.batches[1].timing.llm_rounds, Some(1));
    }

    #[test]
    fn blocked_intervals_are_subtracted_from_trunk_and_batch_durations() {
        let items = vec![
            TimelineItem::ToolCall {
                id: "t1".into(),
                name: "grep".into(),
                status: genehub_proto::ToolStatus::Ok,
                detail: ToolCallDetail::Shell {
                    command: "grep".into(),
                    output: String::new(),
                    exit_code: Some(0),
                },
                images: vec![],
                started_at_ms: Some(1_000),
                finished_at_ms: Some(2_000),
            },
            TimelineItem::ToolCall {
                id: "t2".into(),
                name: "grep".into(),
                status: genehub_proto::ToolStatus::Ok,
                detail: ToolCallDetail::Shell {
                    command: "grep".into(),
                    output: String::new(),
                    exit_code: Some(0),
                },
                images: vec![],
                started_at_ms: Some(62_000),
                finished_at_ms: Some(63_000),
            },
        ];
        let mut trunks = trunks_from_items(&items);
        assert_eq!(trunks[0].summary.timing.duration_ms, Some(62_000));
        // A permission wait from 5s to 60s sits between the two calls.
        exclude_blocked(&mut trunks[0], &[(5_000, 60_000)]);
        assert_eq!(trunks[0].summary.timing.duration_ms, Some(7_000));
        assert_eq!(trunks[0].batches[0].summary.timing.duration_ms, Some(7_000));
        // The tool's own duration is untouched: it never overlapped the wait.
        assert_eq!(trunks[0].summary.timing.tool_duration_ms, Some(2_000));
    }

    #[test]
    fn a_short_acknowledgement_is_not_the_whole_title_of_a_longer_monologue() {
        assert_eq!(
            first_sentence("收到。我现在继续检查流式更新期间的页面稳定性。后续内容"),
            "收到。我现在继续检查流式更新期间的页面稳定性。"
        );
        assert_eq!(first_sentence("收到。"), "收到。");
    }

    #[test]
    fn terminal_extends_a_reasoning_only_tail_without_inventing_tool_time() {
        let mut trunks = trunks_from_items(&[TimelineItem::Reasoning {
            id: "thinking".into(),
            text: "checking".into(),
            received_at_ms: Some(1_000),
        }]);
        let trunk = trunks.first_mut().expect("a reasoning trunk");
        assert_eq!(trunk.summary.timing.duration_ms, Some(0));

        extend_last_span(trunk, 9_000);
        exclude_blocked(trunk, &[(3_000, 4_000)]);
        assert_eq!(trunk.summary.timing.duration_ms, Some(7_000));
        assert_eq!(trunk.batches[0].summary.timing.duration_ms, Some(7_000));
        assert_eq!(trunk.summary.timing.tool_duration_ms, Some(0));
    }

    #[test]
    fn a_marker_batch_closes_its_trunk_and_the_next_monologue_opens_a_new_one() {
        let items = vec![
            TimelineItem::AssistantMessage {
                id: "a1".into(),
                text: "先读取配置".into(),
                received_at_ms: None,
            },
            TimelineItem::Compaction {
                id: "c1".into(),
                reason: "auto".into(),
                received_at_ms: None,
            },
            TimelineItem::AssistantMessage {
                id: "a2".into(),
                text: "再写入修改".into(),
                received_at_ms: None,
            },
        ];
        let trunks = trunks_from_items(&items);
        assert_eq!(trunks.len(), 2);
        let first = &trunks[0];
        assert_eq!(first.batches.len(), 2);
        assert_eq!(first.batches[0].monologue.as_deref(), Some("先读取配置"));
        let marker = &first.batches[1];
        assert_eq!(marker.summary.marker.as_deref(), Some("auto"));
        assert_eq!(marker.summary.first_item_id, "c1");
        assert!(
            marker.monologue.is_none() && marker.blobs.is_empty(),
            "the marker batch must not absorb neighbouring work"
        );
        let second = &trunks[1];
        assert_eq!(second.batches.len(), 1);
        assert_eq!(second.batches[0].monologue.as_deref(), Some("再写入修改"));
    }

    fn produced(id: &str, name: &str, path: &str) -> TimelineItem {
        TimelineItem::ToolCall {
            id: id.into(),
            name: name.into(),
            status: genehub_proto::ToolStatus::Ok,
            detail: ToolCallDetail::Overview {
                tool_kind: genehub_proto::ToolKind::Other,
                overview: name.into(),
                input: String::new(),
                output: String::new(),
            },
            images: vec![genehub_proto::ToolImage {
                alt: name.into(),
                mime: "image/png".into(),
                data_base64: None,
                thumb: Some(genehub_proto::ImageThumb {
                    mime: "image/jpeg".into(),
                    data_base64: "dGh1bWI=".into(),
                    width: 128,
                    height: 64,
                }),
                path: Some(path.into()),
            }],
            started_at_ms: None,
            finished_at_ms: None,
        }
    }

    #[test]
    fn produced_images_follow_the_tool_batch_as_one_gallery() {
        let items = vec![
            TimelineItem::AssistantMessage {
                id: "a1".into(),
                text: "开始画。".into(),
                received_at_ms: None,
            },
            produced(
                "t1",
                "imageGeneration",
                ".genethub/sessions/s1/images/aa.png",
            ),
            produced(
                "t2",
                "imageGeneration",
                ".genethub/sessions/s1/images/bb.png",
            ),
        ];
        let trunks = trunks_from_items(&items);
        assert_eq!(trunks.len(), 1);
        let batches = &trunks[0].batches;
        assert_eq!(batches.len(), 2, "one work batch then one image batch");
        assert_eq!(
            batches[0]
                .blobs
                .iter()
                .map(|row| row.kind)
                .collect::<Vec<_>>(),
            vec![BlobKind::ToolCall, BlobKind::ToolCall]
        );
        assert_eq!(batches[1].summary.text, "2 张图片");
        assert_eq!(batches[1].summary.first_item_id, "t1:img:0");
        assert_eq!(
            batches[1]
                .blobs
                .iter()
                .map(|row| row.item_id.as_str())
                .collect::<Vec<_>>(),
            vec!["t1:img:0", "t2:img:0"]
        );
        assert_eq!(trunks[0].summary.batches.len(), 2);
        assert_eq!(trunks[0].summary.batches[1].text, "2 张图片");
    }

    #[test]
    fn read_images_stay_in_the_tool_batch() {
        let items = vec![produced("t1", "Read", "assets/logo.png")];
        let batches = &trunks_from_items(&items)[0].batches;
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].blobs.len(), 2);
        assert_eq!(batches[0].blobs[1].kind, BlobKind::Image);
        assert_eq!(batches[0].blobs[1].path.as_deref(), Some("assets/logo.png"));
    }

    #[test]
    fn a_later_monologue_keeps_the_image_batch_between_work_and_narration() {
        let items = vec![
            produced(
                "t1",
                "imageGeneration",
                ".genethub/sessions/s1/images/aa.png",
            ),
            TimelineItem::AssistantMessage {
                id: "a2".into(),
                text: "画好了。".into(),
                received_at_ms: None,
            },
        ];
        let batches = &trunks_from_items(&items)[0].batches;
        assert_eq!(batches.len(), 3);
        assert!(batches[0]
            .blobs
            .iter()
            .all(|row| row.kind == BlobKind::ToolCall));
        assert_eq!(batches[1].summary.text, "1 张图片");
        assert_eq!(batches[2].monologue.as_deref(), Some("画好了。"));
        assert!(batches[2].blobs.is_empty());
    }

    #[test]
    fn splitting_twice_is_idempotent() {
        let items = vec![produced(
            "t1",
            "imageGeneration",
            ".genethub/sessions/s1/images/aa.png",
        )];
        let first = trunks_from_items(&items)[0].batches.clone();
        let second = split_produced_image_batches(first.clone());
        assert_eq!(first, second);
    }
}
