//! Hands the agent only the part of a resent input its conversation does not hold.
//! Mirrors `io.agentscope.core.agui.middleware.InputMessageDeduplicationMiddleware`.
//!
//! An AG-UI front end resends the whole conversation on every run. Appending that transcript
//! verbatim stores the same user message twice, so the agent answers its own history again.
//! This middleware rewrites the call's input — the messages handed to the agent for this call
//! only — in place. It never touches the restored conversation or the frozen system prompt, so
//! an already-sent prefix stays byte-identical and the provider prompt cache is preserved.
//!
//! Register it only on an agent that keeps its conversation across calls: on any other agent
//! the front end's messages are the only copy.

use std::collections::{HashMap, HashSet};

use crate::agent::RuntimeContext;
use crate::message::{Msg, MsgRole};
use crate::state::AgentState;

use super::middleware::{ExtensionPoint, Middleware};

/// [`Middleware::order`] of the deduplication, mirroring Java
/// `InputMessageDeduplicationMiddleware.ORDER`: it runs before the default-order business
/// middlewares, so they observe the deduplicated input.
pub const INPUT_DEDUP_ORDER: i32 = 1000;

/// Drops the input messages the conversation already holds.
pub struct InputDedupMiddleware;

impl Middleware for InputDedupMiddleware {
    fn order(&self) -> i32 {
        INPUT_DEDUP_ORDER
    }

    fn active_points(&self) -> Vec<ExtensionPoint> {
        vec![ExtensionPoint::OnAgentStateReady]
    }

    fn on_agent_state_ready(
        &self,
        _ctx: &RuntimeContext,
        state: &mut AgentState,
        input_messages: &mut Vec<Msg>,
    ) {
        dedup_input(input_messages, state.context());
    }
}

/// Drops every message of `input` that `conversation` already holds, keeping the order.
///
/// A message is known by its id when it has one; an id-less message is compared by its role
/// and text content. The text fingerprints are counted, so two stored copies of a text absorb
/// two resent copies and no more: a message written again after every stored copy is matched is
/// new input. A message with no text contributes no text fingerprint, so it is never matched
/// that way (a tool call would otherwise look like every other id-less tool call).
///
/// Only `input` is filtered, and only while it holds a repeated message — otherwise the list is
/// left byte-identical. The conversation is read-only (its first message included), and a
/// `System` message is never dropped: the system prompt is not part of the input and touching it
/// would invalidate the whole prompt cache.
pub fn dedup_input(input: &mut Vec<Msg>, conversation: &[Msg]) {
    if input.is_empty() || conversation.is_empty() {
        return;
    }
    let known_ids: HashSet<&str> = conversation
        .iter()
        .map(|message| message.id.as_str())
        .filter(|id| !id.is_empty())
        .collect();
    let mut known_text: HashMap<(MsgRole, String), usize> = HashMap::new();
    for message in conversation {
        let text = message.text_content();
        if !text.is_empty() {
            *known_text.entry((message.role, text)).or_default() += 1;
        }
    }

    input.retain(|message| {
        // The system prompt is never rebuilt by a request rewrite (module docs rule 2).
        if message.role == MsgRole::System {
            return true;
        }
        if !message.id.is_empty() {
            return !known_ids.contains(message.id.as_str());
        }
        let text = message.text_content();
        if text.is_empty() {
            return true;
        }
        match known_text.get_mut(&(message.role, text)) {
            Some(remaining) if *remaining > 0 => {
                *remaining -= 1;
                false
            }
            _ => true,
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::MsgRole;

    fn user_with_id(id: &str, text: &str) -> Msg {
        Msg::builder()
            .id(id)
            .role(MsgRole::User)
            .text_content(text)
            .build()
    }

    fn assistant_with_id(id: &str, text: &str) -> Msg {
        Msg::builder()
            .id(id)
            .role(MsgRole::Assistant)
            .text_content(text)
            .build()
    }

    fn idless_user(text: &str) -> Msg {
        let mut message = Msg::builder()
            .role(MsgRole::User)
            .text_content(text)
            .build();
        // The builder mints an id; a message a client sent without one reaches us without one,
        // and only that case is matched by role and text.
        message.id.clear();
        message
    }

    fn dedup(state: &mut AgentState, input: &mut Vec<Msg>) {
        InputDedupMiddleware.on_agent_state_ready(&RuntimeContext::default(), state, input);
    }

    #[test]
    fn a_resent_transcript_only_keeps_what_the_conversation_lacks() {
        let mut state = AgentState::builder()
            .context(vec![
                user_with_id("u1", "first"),
                assistant_with_id("a1", "first reply"),
            ])
            .build();
        let mut input = vec![
            user_with_id("u1", "first"),
            assistant_with_id("a1", "first reply"),
            user_with_id("u2", "second"),
        ];

        dedup(&mut state, &mut input);

        let kept: Vec<&str> = input.iter().map(|message| message.id.as_str()).collect();
        assert_eq!(kept, vec!["u2"], "only the new tail may reach the agent");
        assert_eq!(state.context().len(), 2, "the conversation is not modified");
    }

    #[test]
    fn messages_without_ids_are_deduped_by_role_and_text() {
        let mut state = AgentState::builder()
            .context(vec![user_with_id("u1", "repeat me")])
            .build();
        let mut input = vec![idless_user("repeat me"), idless_user("new question")];

        dedup(&mut state, &mut input);

        let texts: Vec<String> = input.iter().map(Msg::text_content).collect();
        assert_eq!(texts, vec!["new question"]);
    }

    #[test]
    fn a_text_written_more_often_than_the_stored_copies_is_new_input() {
        let mut state = AgentState::builder()
            .context(vec![idless_user("continue")])
            .build();
        let mut input = vec![idless_user("continue"), idless_user("continue")];

        dedup(&mut state, &mut input);

        assert_eq!(
            input.len(),
            1,
            "each stored copy absorbs one resend, the extra one is new"
        );
        assert_eq!(state.context().len(), 1, "the conversation is not modified");
    }

    #[test]
    fn an_empty_or_fresh_input_is_left_alone() {
        let mut state = AgentState::builder()
            .context(vec![user_with_id("u1", "hello")])
            .build();

        let mut empty: Vec<Msg> = Vec::new();
        dedup(&mut state, &mut empty);
        assert!(empty.is_empty());

        let mut fresh = vec![user_with_id("u2", "hello")];
        dedup(&mut state, &mut fresh);
        assert_eq!(fresh.len(), 1, "a different id is new input");
        assert_eq!(state.context().len(), 1, "no duplicates: context untouched");
    }

    #[test]
    fn a_system_message_is_never_dropped() {
        let mut state = AgentState::builder()
            .context(vec![user_with_id("u1", "hello")])
            .build();
        let system = Msg::builder()
            .id("u1")
            .role(MsgRole::System)
            .text_content("hello")
            .build();
        let mut input = vec![system];

        dedup(&mut state, &mut input);

        assert_eq!(input.len(), 1);
    }
}
