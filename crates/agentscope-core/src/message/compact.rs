//! Structural history compaction shared by the agent loop and its middlewares.
//!
//! Compaction here is purely structural: everything up to the last `System` message (the
//! frozen prompt, or an earlier hand-over record carried as a system message) stays
//! byte-identical so the provider's cached prefix survives; the newest `keep_last` messages
//! stay verbatim; a cut never separates a `tool_use` from its `tool_result`. Deciding what to
//! write about the discarded part is the caller's business (the model writes its own hand-over
//! record), which keeps this helper free of prompt and provider concerns.

use std::collections::HashSet;

use super::block::ContentBlock;
use super::msg::{Msg, MsgRole};

/// Rebuilds `messages` as `fixed prefix + safe recent tail`.
///
/// Returns the input untouched when the tail already fits `keep_last`. `keep_last` is clamped
/// to at least one message: a compaction that keeps nothing would leave the model without any
/// of its own recent work, and the pending `tool_use`/`tool_result` pair would be lost.
pub fn keep_recent_tail(messages: &[Msg], keep_last: usize) -> Vec<Msg> {
    let keep = keep_last.max(1);
    let prefix_end = messages
        .iter()
        .rposition(|message| message.role == MsgRole::System)
        .map(|index| index + 1)
        .unwrap_or(0);
    let tail = &messages[prefix_end..];
    if tail.len() <= keep {
        return messages.to_vec();
    }
    let cutoff = safe_cutoff(tail, tail.len() - keep);
    if cutoff == 0 {
        return messages.to_vec();
    }
    let mut compacted = Vec::with_capacity(prefix_end + tail.len() - cutoff);
    compacted.extend_from_slice(&messages[..prefix_end]);
    compacted.extend_from_slice(&tail[cutoff..]);
    compacted
}

/// Moves `target` earlier until the cut separates no `tool_use`/`tool_result` pair.
fn safe_cutoff(tail: &[Msg], target: usize) -> usize {
    let mut cutoff = target.min(tail.len().saturating_sub(1));
    loop {
        let kept_results: HashSet<&str> = tail[cutoff..]
            .iter()
            .flat_map(|message| message.content.iter())
            .filter_map(|block| match block {
                ContentBlock::ToolResult(result) => result.id.as_deref(),
                _ => None,
            })
            .collect();
        let starts_on_tool = tail[cutoff].role == MsgRole::Tool;
        let splits_a_pair = tail[..cutoff].iter().any(|message| {
            message.content.iter().any(|block| match block {
                ContentBlock::ToolUse(call) => kept_results.contains(call.id.as_str()),
                _ => false,
            })
        });
        if !starts_on_tool && !splits_a_pair {
            return cutoff;
        }
        if cutoff == 0 {
            return 0;
        }
        cutoff -= 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::block::{TextBlock, ToolResultBlock, ToolUseBlock};

    fn tool_use(id: &str) -> Msg {
        Msg::builder()
            .role(MsgRole::Assistant)
            .content(vec![ContentBlock::ToolUse(ToolUseBlock::new(
                id,
                "execute",
                Default::default(),
            ))])
            .build()
    }

    fn tool_result(id: &str) -> Msg {
        Msg::builder()
            .role(MsgRole::Tool)
            .content(vec![ContentBlock::ToolResult(ToolResultBlock::new(
                id,
                "execute",
                vec![ContentBlock::Text(TextBlock::new("out"))],
            ))])
            .build()
    }

    #[test]
    fn the_fixed_prefix_and_the_recent_tail_survive() {
        let messages = vec![
            Msg::system("prompt"),
            Msg::user("first"),
            Msg::assistant("second"),
            Msg::user("third"),
            Msg::assistant("fourth"),
        ];
        let compacted = keep_recent_tail(&messages, 2);
        assert_eq!(compacted.len(), 3, "{compacted:?}");
        assert_eq!(compacted[0].text_content(), "prompt");
        assert_eq!(compacted[1].text_content(), "third");
        assert_eq!(compacted[2].text_content(), "fourth");
    }

    #[test]
    fn a_cut_never_separates_a_tool_pair() {
        let messages = vec![
            Msg::system("prompt"),
            Msg::user("older"),
            tool_use("call-1"),
            tool_result("call-1"),
            Msg::assistant("after"),
        ];
        let compacted = keep_recent_tail(&messages, 1);
        let has_use = compacted.iter().any(|message| {
            message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::ToolUse(call) if call.id == "call-1"))
        });
        let has_result = compacted.iter().any(|message| {
            message.content.iter().any(|block| {
                matches!(block, ContentBlock::ToolResult(result) if result.id.as_deref() == Some("call-1"))
            })
        });
        assert_eq!(has_use, has_result, "{compacted:?}");
    }

    #[test]
    fn a_short_history_is_left_alone() {
        let messages = vec![Msg::system("prompt"), Msg::user("hi")];
        assert_eq!(keep_recent_tail(&messages, 3), messages);
    }

    #[test]
    fn a_history_without_a_system_prefix_keeps_its_tail() {
        let messages = vec![
            Msg::user("first"),
            Msg::assistant("second"),
            Msg::user("third"),
        ];
        let compacted = keep_recent_tail(&messages, 1);
        assert_eq!(compacted.len(), 1, "{compacted:?}");
        assert_eq!(compacted[0].text_content(), "third");
    }

    #[test]
    fn a_zero_keep_last_still_keeps_one_message() {
        let messages = vec![Msg::user("first"), Msg::assistant("second")];
        let compacted = keep_recent_tail(&messages, 0);
        assert_eq!(compacted.len(), 1, "{compacted:?}");
        assert_eq!(compacted[0].text_content(), "second");
    }

    #[test]
    fn an_empty_history_stays_empty() {
        assert!(keep_recent_tail(&[], 3).is_empty());
    }

    #[test]
    fn only_the_last_system_message_delimits_the_prefix() {
        let messages = vec![
            Msg::system("prompt"),
            Msg::user("older"),
            Msg::system("hand-over"),
            Msg::user("middle"),
            Msg::user("recent"),
        ];
        let compacted = keep_recent_tail(&messages, 1);
        // Everything through the last System message is the fixed prefix.
        assert_eq!(compacted.len(), 4, "{compacted:?}");
        assert_eq!(compacted[0].text_content(), "prompt");
        assert_eq!(compacted[1].text_content(), "older");
        assert_eq!(compacted[2].text_content(), "hand-over");
        assert_eq!(compacted[3].text_content(), "recent");
    }

    #[test]
    fn a_trailing_tool_use_is_never_dropped() {
        let messages = vec![
            Msg::system("prompt"),
            Msg::user("older"),
            tool_use("call-1"),
        ];
        let compacted = keep_recent_tail(&messages, 1);
        assert_eq!(compacted.len(), 2, "{compacted:?}");
        assert_eq!(compacted[0].text_content(), "prompt");
    }
}
