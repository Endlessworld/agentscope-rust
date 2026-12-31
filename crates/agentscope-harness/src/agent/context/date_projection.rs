//! Request-only temporal projection for cross-day conversations, mirroring
//! `io.agentscope.harness.agent.context.ConversationDateProjection`.
//!
//! Same-day sessions pass through unchanged; cross-day sessions prepend immutable
//! `<CONVERSATION_DATE>` blocks onto request copies of compaction summaries, each day group's
//! first genuine user turn, and cross-day tool resumes without mutating durable state.

use agentscope_core::message::{ContentBlock, Msg, MsgRole, TextBlock, ToolResultBlock};
use chrono::{FixedOffset, Local, NaiveDate};
use serde_json::Value;

use super::message_dates::{
    format_date, is_real_user_message, parse_date, resolve_summary_date_range,
};
use crate::agent::memory::compaction::SUMMARY_MSG_NAME;

/// Metadata key recording the annotation mode on a projected message copy.
pub const METADATA_DATE_ANNOTATED: &str = "agentscope.context.date_annotated";
const MODE_USER: &str = "user_prefix";
const MODE_TOOL: &str = "tool_prefix";
const TAG_OPEN: &str = "<CONVERSATION_DATE>";
const TAG_CLOSE: &str = "</CONVERSATION_DATE>";

/// Removes the date annotation from a previously projected message list.
pub fn strip(input: Vec<Msg>) -> Vec<Msg> {
    if input.is_empty() || !has_annotations(&input) {
        return input;
    }
    input.into_iter().map(strip_message).collect()
}

/// Whether any message in `messages` carries a date annotation.
pub fn has_annotations(messages: &[Msg]) -> bool {
    messages.iter().any(is_annotated)
}

/// Pass-scoped projection state: the frozen turn date and the display zone.
///
/// Java keeps an identity-map cache of annotated copies; here messages are cloned per compile
/// and never compared by identity, so the projection recomputes instead of caching.
pub struct Session {
    turn_date: Option<NaiveDate>,
    zone: FixedOffset,
}

impl Session {
    /// Creates a session for `turn_date` (the frozen turn date, may be `None`) and `zone`.
    pub fn new(turn_date: Option<NaiveDate>, zone: Option<FixedOffset>) -> Self {
        Self {
            turn_date,
            zone: zone.unwrap_or_else(|| *Local::now().offset()),
        }
    }

    fn zone(&self) -> Option<&FixedOffset> {
        Some(&self.zone)
    }

    /// Projects `input` for a request: strips stale annotations and, when the conversation spans
    /// calendar days, anchors the date-bearing message copies.
    pub fn project(&self, input: Vec<Msg>) -> Vec<Msg> {
        let stripped = strip(input);
        if !self.is_cross_day(&stripped) {
            return stripped;
        }
        let mut active_user_date: Option<NaiveDate> = None;
        let mut last_observed_date: Option<NaiveDate> = None;
        let mut changed = false;
        let mut out: Vec<Msg> = Vec::with_capacity(stripped.len());
        for msg in &stripped {
            if msg.name.as_deref() == Some(SUMMARY_MSG_NAME) {
                if let Some(range) = resolve_summary_date_range(msg, self.zone()) {
                    out.push(annotate_user(msg, &range.format()));
                    changed = true;
                    last_observed_date = Some(range.end);
                    if range.is_single_day() {
                        active_user_date = Some(range.end);
                    }
                    continue;
                }
            } else if is_real_user_message(msg) {
                if let Some(date) = parse_date(&msg.timestamp, self.zone()) {
                    if active_user_date != Some(date) {
                        active_user_date = Some(date);
                        last_observed_date = Some(date);
                        out.push(annotate_user(msg, &format_date(date)));
                        changed = true;
                        continue;
                    }
                }
            } else if msg.role == MsgRole::Tool {
                if let Some(date) = parse_date(&msg.timestamp, self.zone()) {
                    let crosses_day = last_observed_date.is_some_and(|last| date > last)
                        && self.turn_date.is_none_or(|turn| date <= turn);
                    if crosses_day {
                        let annotated = annotate_tool(msg, &format_date(date));
                        if annotated != *msg {
                            active_user_date = Some(date);
                            last_observed_date = Some(date);
                            changed = true;
                        }
                        out.push(annotated);
                        continue;
                    }
                }
            }
            out.push(msg.clone());
        }
        if changed {
            out
        } else {
            stripped
        }
    }

    fn is_cross_day(&self, messages: &[Msg]) -> bool {
        let mut dates: Vec<NaiveDate> = Vec::with_capacity(2);
        let mut add = |date: NaiveDate| -> bool {
            if !dates.contains(&date) {
                dates.push(date);
            }
            dates.len() >= 2
        };
        for msg in messages {
            if msg.role == MsgRole::System {
                continue;
            }
            if msg.name.as_deref() == Some(SUMMARY_MSG_NAME) {
                if let Some(range) = resolve_summary_date_range(msg, self.zone()) {
                    if add(range.start) || add(range.end) {
                        return true;
                    }
                }
            } else if is_real_user_message(msg) {
                if let Some(date) = parse_date(&msg.timestamp, self.zone()) {
                    if add(date) {
                        return true;
                    }
                }
            } else if msg.role == MsgRole::Tool {
                if let Some(date) = parse_date(&msg.timestamp, self.zone()) {
                    if self.turn_date.is_none_or(|turn| date <= turn) && add(date) {
                        return true;
                    }
                }
            }
        }
        self.turn_date
            .is_some_and(|turn| dates.iter().any(|date| *date < turn))
    }
}

fn annotate_user(msg: &Msg, label: &str) -> Msg {
    let mut blocks = Vec::with_capacity(msg.content.len() + 1);
    blocks.push(date_block(label));
    blocks.extend(msg.content.iter().cloned());
    with_annotation_metadata(&msg.with_content(blocks), MODE_USER)
}

fn annotate_tool(msg: &Msg, label: &str) -> Msg {
    let blocks = msg.content.as_ref();
    for (index, block) in blocks.iter().enumerate() {
        if let ContentBlock::ToolResult(tr) = block {
            let mut output = Vec::with_capacity(tr.output.len() + 1);
            output.push(date_block(label));
            output.extend(tr.output.iter().cloned());
            let mut updated = blocks.clone();
            updated[index] = ContentBlock::ToolResult(with_output(tr, output));
            return with_annotation_metadata(&msg.with_content(updated), MODE_TOOL);
        }
    }
    msg.clone()
}

fn strip_message(msg: Msg) -> Msg {
    if !is_annotated(&msg) {
        return msg;
    }
    let mode = msg
        .metadata
        .get(METADATA_DATE_ANNOTATED)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let mut restored = msg.clone();
    let content = msg.content.as_ref();
    if mode == MODE_USER && !content.is_empty() && is_date_block(&content[0]) {
        restored = msg.with_content(content[1..].to_vec());
    } else if mode == MODE_TOOL {
        for (index, block) in content.iter().enumerate() {
            if let ContentBlock::ToolResult(tr) = block {
                if !tr.output.is_empty() && is_date_block(&tr.output[0]) {
                    let mut updated = content.clone();
                    updated[index] =
                        ContentBlock::ToolResult(with_output(tr, tr.output[1..].to_vec()));
                    restored = msg.with_content(updated);
                    break;
                }
            }
        }
    }
    let mut cleaned = restored.metadata.clone();
    cleaned.remove(METADATA_DATE_ANNOTATED);
    restored.metadata = cleaned;
    restored
}

fn with_output(tr: &ToolResultBlock, output: Vec<ContentBlock>) -> ToolResultBlock {
    let mut updated = tr.clone();
    updated.output = output;
    updated
}

fn with_annotation_metadata(msg: &Msg, mode: &str) -> Msg {
    let mut updated = msg.clone();
    updated.metadata.insert(
        METADATA_DATE_ANNOTATED.to_string(),
        Value::String(mode.to_string()),
    );
    updated
}

fn is_annotated(msg: &Msg) -> bool {
    msg.metadata.contains_key(METADATA_DATE_ANNOTATED)
}

fn date_block(label: &str) -> ContentBlock {
    ContentBlock::Text(TextBlock::new(format!("{TAG_OPEN}{label}{TAG_CLOSE}")))
}

fn is_date_block(block: &ContentBlock) -> bool {
    match block {
        ContentBlock::Text(tb) => tb.text.starts_with(TAG_OPEN) && tb.text.ends_with(TAG_CLOSE),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utc() -> Option<FixedOffset> {
        FixedOffset::east_opt(0)
    }

    fn dated(role: MsgRole, text: &str, timestamp: &str) -> Msg {
        Msg::builder()
            .role(role)
            .text_content(text)
            .timestamp(timestamp)
            .build()
    }

    fn session(turn_date: Option<NaiveDate>) -> Session {
        Session::new(turn_date, utc())
    }

    #[test]
    fn same_day_session_passes_through_unchanged() {
        let messages = vec![
            dated(MsgRole::User, "q1", "2026-12-08 09:00:00"),
            dated(MsgRole::Assistant, "a1", "2026-12-08 09:01:00"),
            dated(MsgRole::Tool, "r1", "2026-12-08 09:02:00"),
            dated(MsgRole::User, "q2", "2026-12-08 10:00:00"),
        ];
        let projected =
            session(Some(NaiveDate::from_ymd_opt(2026, 11, 1).unwrap())).project(messages.clone());
        assert_eq!(projected, messages);
        assert!(!has_annotations(&projected));
        // An explicit turn date equal to the conversation day is still a same-day session.
        let turn = NaiveDate::from_ymd_opt(2026, 12, 8);
        let projected = session(turn).project(messages.clone());
        assert_eq!(projected, messages);
    }

    #[test]
    fn cross_day_annotates_first_real_user_per_day_and_strips_back() {
        let turn = None;
        let messages = vec![
            dated(MsgRole::User, "day one question", "2026-12-08 09:00:00"),
            dated(MsgRole::Assistant, "day one answer", "2026-12-08 09:01:00"),
            dated(MsgRole::User, "day one follow-up", "2026-12-08 09:05:00"),
            dated(MsgRole::User, "day two question", "2026-12-09 10:00:00"),
            dated(MsgRole::Assistant, "day two answer", "2026-12-09 10:01:00"),
        ];
        let projected = session(turn).project(messages.clone());
        assert_eq!(projected.len(), messages.len());
        let text_of = |msg: &Msg| -> Vec<String> {
            msg.content
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::Text(t) => Some(t.text.clone()),
                    _ => None,
                })
                .collect()
        };
        assert_eq!(
            text_of(&projected[0]),
            vec![
                "<CONVERSATION_DATE>2026-12-08 (Tuesday)</CONVERSATION_DATE>".to_string(),
                "day one question".to_string()
            ]
        );
        assert_eq!(
            projected[0]
                .metadata
                .get(METADATA_DATE_ANNOTATED)
                .and_then(Value::as_str),
            Some(MODE_USER)
        );
        assert_eq!(text_of(&projected[1]), vec!["day one answer"]);
        // A second user turn on the same day carries no repeated date block.
        assert_eq!(text_of(&projected[2]), vec!["day one follow-up"]);
        assert_eq!(
            text_of(&projected[3]),
            vec![
                "<CONVERSATION_DATE>2026-12-09 (Wednesday)</CONVERSATION_DATE>".to_string(),
                "day two question".to_string()
            ]
        );
        assert!(text_of(&projected[4])[0].starts_with("day two answer"));
        // The original history was not mutated.
        assert!(!has_annotations(&messages));
        // Stripping restores the original list exactly.
        assert_eq!(strip(projected), messages);
    }

    #[test]
    fn synthetic_users_are_skipped_and_missing_timestamps_do_not_reset_the_day() {
        let synthetic = Msg::builder()
            .role(MsgRole::User)
            .text_content("reminder")
            .timestamp("2026-12-09 00:30:00")
            .metadata_entry(Msg::METADATA_SYNTHETIC, Value::Bool(true))
            .build();
        let untimed = Msg::builder()
            .role(MsgRole::User)
            .text_content("no timestamp")
            .timestamp("")
            .build();
        let messages = vec![
            dated(MsgRole::User, "first day", "2026-12-08 09:00:00"),
            synthetic,
            untimed,
            dated(MsgRole::User, "second day", "2026-12-09 09:00:00"),
        ];
        let projected = session(None).project(messages);
        assert!(!projected[1].content.iter().any(is_date_block));
        assert!(!projected[1].metadata.contains_key(METADATA_DATE_ANNOTATED));
        assert!(!projected[2].content.iter().any(is_date_block));
        assert!(!projected[2].metadata.contains_key(METADATA_DATE_ANNOTATED));
        assert!(projected[3].content.iter().any(is_date_block));
    }

    #[test]
    fn tool_only_resume_from_a_new_day_annotates_the_tool_result_output() {
        let tool = Msg::tool_blocks(vec![ToolResultBlock::new(
            "call-1",
            "read_file",
            vec![ContentBlock::Text(TextBlock::new("file body"))],
        )]);
        let tool = Msg {
            timestamp: "2026-12-09 08:00:00".to_string(),
            ..tool
        };
        let messages = vec![
            dated(MsgRole::User, "question", "2026-12-08 23:00:00"),
            dated(MsgRole::Assistant, "answer", "2026-12-08 23:01:00"),
            tool,
        ];
        let projected = session(None).project(messages.clone());
        let ContentBlock::ToolResult(tr) = &projected[2].content[0] else {
            panic!("expected tool_result block");
        };
        assert!(
            matches!(&tr.output[0], ContentBlock::Text(t) if t.text == "<CONVERSATION_DATE>2026-12-09 (Wednesday)</CONVERSATION_DATE>"),
            "{tr:?}"
        );
        assert_eq!(
            projected[2]
                .metadata
                .get(METADATA_DATE_ANNOTATED)
                .and_then(Value::as_str),
            Some(MODE_TOOL)
        );
        // Stripping removes only the injected block, keeping the tool result intact.
        let restored = strip(projected);
        assert_eq!(restored[2].content, messages[2].content);
        assert!(!restored[2].metadata.contains_key(METADATA_DATE_ANNOTATED));
    }

    #[test]
    fn a_tool_resume_after_the_frozen_turn_date_is_not_annotated() {
        let turn = NaiveDate::from_ymd_opt(2026, 12, 9).unwrap();
        let tool = Msg::tool_blocks(vec![ToolResultBlock::new(
            "call-1",
            "read_file",
            vec![ContentBlock::Text(TextBlock::new("body"))],
        )]);
        let tool = Msg {
            timestamp: "2026-12-10 08:00:00".to_string(),
            ..tool
        };
        let messages = vec![
            dated(MsgRole::User, "question", "2026-12-08 23:00:00"),
            dated(MsgRole::Assistant, "answer", "2026-12-08 23:01:00"),
            tool,
        ];
        let projected = session(Some(turn)).project(messages);
        assert!(!projected[2].metadata.contains_key(METADATA_DATE_ANNOTATED));
    }

    #[test]
    fn summary_ranges_are_annotated_and_cross_day_tool_resumes_detect_the_span() {
        let summary = Msg::builder()
            .role(MsgRole::User)
            .name(SUMMARY_MSG_NAME)
            .text_content("summary")
            .metadata_entry(
                "agentscope.compaction.covered_date_start",
                Value::String("2026-12-08".into()),
            )
            .metadata_entry(
                "agentscope.compaction.covered_date_end",
                Value::String("2026-12-09".into()),
            )
            .build();
        let messages = vec![
            summary,
            dated(MsgRole::User, "next day", "2026-12-09 09:00:00"),
        ];
        let projected =
            session(Some(NaiveDate::from_ymd_opt(2026, 12, 9).unwrap())).project(messages);
        assert!(
            matches!(&projected[0].content[0], ContentBlock::Text(t) if t.text == "<CONVERSATION_DATE>2026-12-08 (Tuesday) to 2026-12-09 (Wednesday)</CONVERSATION_DATE>"),
            "{projected:?}"
        );
        // The multi-day summary leaves the active user date open, so the next user turn is
        // still dated.
        assert!(projected[1].metadata.contains_key(METADATA_DATE_ANNOTATED));

        // User on day one, assistant, then a tool resume on day two: no turn date known.
        let tool = Msg::tool_blocks(vec![ToolResultBlock::new(
            "call-1",
            "read_file",
            vec![ContentBlock::Text(TextBlock::new("body"))],
        )]);
        let tool = Msg {
            timestamp: "2026-12-09 09:00:00".to_string(),
            ..tool
        };
        let messages = vec![
            dated(MsgRole::User, "q", "2026-12-08 09:00:00"),
            dated(MsgRole::Assistant, "a", "2026-12-08 09:00:01"),
            tool,
        ];
        let projected = session(None).project(messages.clone());
        assert!(projected[2].metadata.contains_key(METADATA_DATE_ANNOTATED));
        // Re-projecting an already projected list is idempotent.
        assert_eq!(session(None).project(projected.clone()), projected);
    }

    #[test]
    fn a_single_day_summary_closes_the_active_day() {
        let summary = Msg::builder()
            .role(MsgRole::User)
            .name(SUMMARY_MSG_NAME)
            .text_content("summary")
            .metadata_entry(
                "agentscope.compaction.covered_date_start",
                Value::String("2026-12-08".into()),
            )
            .metadata_entry(
                "agentscope.compaction.covered_date_end",
                Value::String("2026-12-08".into()),
            )
            .build();
        let messages = vec![
            summary,
            dated(MsgRole::User, "same day", "2026-12-08 09:00:00"),
            dated(MsgRole::Tool, "no", "2026-12-09 09:00:00"),
        ];
        let projected = session(None).project(messages);
        assert!(projected[0].metadata.contains_key(METADATA_DATE_ANNOTATED));
        // The summary covered the same day, so the following user turn is not re-dated.
        assert!(!projected[1].metadata.contains_key(METADATA_DATE_ANNOTATED));
    }

    #[test]
    fn a_cross_day_conversation_with_a_newer_turn_date_is_still_detected() {
        let turn = NaiveDate::from_ymd_opt(2026, 12, 10).unwrap();
        let messages = vec![dated(MsgRole::User, "yesterday", "2026-12-09 09:00:00")];
        let projected = session(Some(turn)).project(messages);
        assert!(projected[0].metadata.contains_key(METADATA_DATE_ANNOTATED));
        assert!(
            matches!(&projected[0].content[0], ContentBlock::Text(t) if t.text == "<CONVERSATION_DATE>2026-12-09 (Wednesday)</CONVERSATION_DATE>")
        );
    }
}
