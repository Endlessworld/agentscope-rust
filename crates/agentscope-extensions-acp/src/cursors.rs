//! Session cursor state and anchor extraction (ACP unstable session cursors).

use std::collections::HashMap;

use agent_client_protocol::v1::schema::{
    CursorAnchor, CursorAnchorPosition, CursorMessageAnchor, CursorToolCallAnchor, SessionUpdate,
};

/// Where a cursor cuts the session history when forked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ForkCut {
    pub history_messages: usize,
    pub journal_seq: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct CursorEntry {
    pub anchor: CursorAnchor,
    pub fork: bool,
    pub rewind: bool,
    pub cut: ForkCut,
}

/// Cursors announced in one session. Shared across session clones.
#[derive(Debug, Default)]
pub struct CursorStore {
    next_seq: u64,
    entries: HashMap<String, CursorEntry>,
    order: Vec<String>,
}

impl CursorStore {
    /// Drops every cursor announced for the old history; ids keep advancing so no id is reused.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
    }

    /// Registers a new cursor with a fresh id and returns it.
    pub fn register(
        &mut self,
        anchor: CursorAnchor,
        fork: bool,
        rewind: bool,
        cut: ForkCut,
    ) -> String {
        self.next_seq += 1;
        let id = format!("cursor-{}", self.next_seq);
        self.order.push(id.clone());
        self.entries.insert(
            id.clone(),
            CursorEntry {
                anchor,
                fork,
                rewind,
                cut,
            },
        );
        id
    }

    /// Resolves a cursor id to the fork cut it authorizes, or an error message for -32602.
    pub fn fork_cut(&self, id: &str) -> Result<ForkCut, String> {
        let entry = self
            .entries
            .get(id)
            .ok_or_else(|| "unknown or expired session cursor".to_string())?;
        if !entry.fork {
            return Err("session cursor does not support fork".to_string());
        }
        Ok(entry.cut)
    }

    /// Resolves a cursor id to the rewind cut it authorizes, or an error message for -32602.
    pub fn rewind_cut(&self, id: &str) -> Result<ForkCut, String> {
        let entry = self
            .entries
            .get(id)
            .ok_or_else(|| "unknown or expired session cursor".to_string())?;
        if !entry.rewind {
            return Err("session cursor does not support rewind".to_string());
        }
        Ok(entry.cut)
    }

    /// Drops the cursor and every cursor announced after it. Earlier cursors stay valid.
    pub fn invalidate_from(&mut self, id: &str) {
        let Some(index) = self.order.iter().position(|existing| existing == id) else {
            return;
        };
        for expired in self.order.drain(index..) {
            self.entries.remove(&expired);
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Extracts the anchorable entity a session update positions a cursor after.
///
/// Only entity-bearing updates count: chunks with a message id and tool calls.
pub fn anchor_of_update(update: &SessionUpdate) -> Option<CursorAnchor> {
    match update {
        SessionUpdate::AgentMessageChunk(chunk) => chunk.message_id.as_ref().map(|id| {
            CursorAnchor::AgentMessage(CursorMessageAnchor::new(
                id.clone(),
                CursorAnchorPosition::After,
            ))
        }),
        SessionUpdate::AgentThoughtChunk(chunk) => chunk.message_id.as_ref().map(|id| {
            CursorAnchor::AgentThought(CursorMessageAnchor::new(
                id.clone(),
                CursorAnchorPosition::After,
            ))
        }),
        SessionUpdate::UserMessageChunk(chunk) => chunk.message_id.as_ref().map(|id| {
            CursorAnchor::UserMessage(CursorMessageAnchor::new(
                id.clone(),
                CursorAnchorPosition::After,
            ))
        }),
        SessionUpdate::ToolCall(call) => Some(CursorAnchor::ToolCall(CursorToolCallAnchor::new(
            call.tool_call_id.clone(),
            CursorAnchorPosition::After,
        ))),
        SessionUpdate::ToolCallUpdate(update) => Some(CursorAnchor::ToolCall(
            CursorToolCallAnchor::new(update.tool_call_id.clone(), CursorAnchorPosition::After),
        )),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::v1::schema::{
        ContentBlock, ContentChunk, MessageId, TextContent, ToolCall, ToolCallStatus,
        ToolCallUpdate,
    };

    fn msg_anchor(id: &str) -> CursorAnchor {
        CursorAnchor::AgentMessage(CursorMessageAnchor::new(
            MessageId::new(id.to_string()),
            CursorAnchorPosition::After,
        ))
    }

    #[test]
    fn register_and_resolve_returns_cut() {
        let mut store = CursorStore::default();
        let cut = ForkCut {
            history_messages: 4,
            journal_seq: Some(12),
        };
        let id = store.register(msg_anchor("m1"), true, false, cut);
        assert_eq!(store.fork_cut(&id), Ok(cut));
        assert!(store.rewind_cut(&id).is_err());
        assert!(store.fork_cut("missing").is_err());
        store.clear();
        assert!(store.fork_cut(&id).is_err());
        let next = store.register(
            msg_anchor("m2"),
            false,
            false,
            ForkCut {
                history_messages: 5,
                journal_seq: None,
            },
        );
        assert_ne!(
            next, id,
            "ids are never reused after a replay clears the store"
        );
        assert!(store.fork_cut(&next).is_err());
    }

    #[test]
    fn rewind_requires_the_flag_and_invalidates_from_the_target() {
        let mut store = CursorStore::default();
        let cut = ForkCut {
            history_messages: 2,
            journal_seq: Some(3),
        };
        let first = store.register(msg_anchor("m1"), true, true, cut);
        let second = store.register(msg_anchor("m2"), true, true, cut);
        let third = store.register(msg_anchor("m3"), true, true, cut);
        assert_eq!(store.rewind_cut(&first), Ok(cut));
        assert_eq!(
            store.fork_cut(&first),
            Ok(cut),
            "fork does not consume the cursor"
        );
        store.invalidate_from(&second);
        assert!(store.fork_cut(&second).is_err());
        assert!(store.rewind_cut(&second).is_err());
        assert!(store.fork_cut(&third).is_err());
        assert_eq!(
            store.fork_cut(&first),
            Ok(cut),
            "earlier cursors stay valid"
        );
        assert_eq!(store.len(), 1);
    }

    #[test]
    fn anchors_follow_message_chunks_and_tool_calls() {
        let chunk = SessionUpdate::AgentMessageChunk(
            ContentChunk::new(ContentBlock::Text(TextContent::new("hi")))
                .message_id(MessageId::new("m-1")),
        );
        assert_eq!(anchor_of_update(&chunk), Some(msg_anchor("m-1")));
        let call = SessionUpdate::ToolCall(
            ToolCall::new("call-1", "Read").status(ToolCallStatus::InProgress),
        );
        assert_eq!(
            anchor_of_update(&call),
            Some(CursorAnchor::ToolCall(CursorToolCallAnchor::new(
                agent_client_protocol::v1::schema::ToolCallId::new("call-1"),
                CursorAnchorPosition::After,
            )))
        );
        let update = SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
            "call-1",
            agent_client_protocol::v1::schema::ToolCallUpdateFields::default(),
        ));
        assert!(matches!(
            anchor_of_update(&update),
            Some(CursorAnchor::ToolCall(_))
        ));
        let usage =
            SessionUpdate::UsageUpdate(agent_client_protocol::v1::schema::UsageUpdate::new(1, 2));
        assert_eq!(anchor_of_update(&usage), None);
    }
}
