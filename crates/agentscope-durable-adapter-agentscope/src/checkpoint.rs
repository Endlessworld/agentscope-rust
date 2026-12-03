//! Native `AgentState` ↔ durable checkpoint mapping.
//!
//! The durable checkpoint is opaque to the backend: this module owns its shape. A snapshot is
//! encoded as the state's own JSON, so an unchanged state always hashes to the same digest and
//! the backend can tell "same content" from "new content" without knowing what changed
//! ("unchanged" keeps the existing checkpoint position, see `write_checkpoint`).

use agentscope_core::error::Result;
use agentscope_core::journal::{journal_error, JournalEvent};
use agentscope_core::state::AgentState;
use serde_json::Value;

/// The journal event types whose payload carries a native state, matching the journal
/// projection (`state/checkpoint`, a baseline, an explicit restore).
const STATE_EVENTS: [&str; 3] = ["state/checkpoint", "migration/baseline", "state/restored"];

/// Version of the native state a checkpoint carries (a `core::state::AgentState` snapshot).
///
/// Advertised through [`AdapterCapabilities::state_version`](agentscope_durable::harness_adapter::AdapterCapabilities)
/// and frozen into the thread binding, so a checkpoint can be told apart from one written
/// under a different state shape before it is decoded into this one.
///
/// Deliberately **not** Java's `agentscope-thread-journal-v2`: the native journal is a
/// per-harness implementation, and a checkpoint written here is not meant to be read by a Java
/// host. The name says which implementation wrote it, so a peer refuses it by version instead
/// of decoding a shape it does not know.
pub const STATE_VERSION: &str = "agentscope-rust-journal-v1";

/// The value earlier Rust builds shipped. Bindings created then still name it, so it stays
/// readable under the current version instead of costing every existing thread a reset.
pub const LEGACY_STATE_VERSION: &str = "agentscope/state/1";

/// Which native journal this adapter writes, alongside [`STATE_VERSION`].
///
/// Java names its own `"agentscope-java"`; the pair is what a peer matches a binding against.
pub const HARNESS_TYPE: &str = "agentscope-rust";

/// Encodes a state snapshot as the checkpoint value of a commit.
pub(crate) fn encode(state: &AgentState) -> Result<Value> {
    serde_json::to_value(state)
        .map_err(|error| journal_error(format!("Cannot encode agent state: {error}")))
}

/// Decodes a committed checkpoint back into a state.
///
/// `state_version` is the version the checkpoint was written under
/// ([`CheckpointMetadata::state_version`](agentscope_durable::CheckpointMetadata)). A snapshot
/// from another version describes another shape, so decoding it as this one would silently
/// misread it: it is refused instead, naming both versions.
pub(crate) fn decode(value: &Value, state_version: &str) -> Result<AgentState> {
    if state_version != STATE_VERSION && state_version != LEGACY_STATE_VERSION {
        return Err(journal_error(format!(
            "Committed checkpoint was written under state version `{state_version}`, \
             which this adapter cannot restore (expected `{STATE_VERSION}`)"
        )));
    }
    let mut state: AgentState = serde_json::from_value(value.clone())
        .map_err(|error| journal_error(format!("Committed checkpoint is not a state: {error}")))?;
    // A snapshot written before the ids were serialized with a default decodes with empty
    // values. Every consumer assumes an id names something (the thread key falls back to it),
    // so mint the missing ones instead of carrying an unnamed state forward.
    if state.session_id.trim().is_empty() || state.reply_id.trim().is_empty() {
        let fresh = AgentState::default();
        if state.session_id.trim().is_empty() {
            state.session_id = fresh.session_id;
        }
        if state.reply_id.trim().is_empty() {
            state.reply_id = fresh.reply_id;
        }
    }
    Ok(state)
}

/// Decodes a committed checkpoint and reports whether it is a prefix frame.
///
/// A prefix frame carries no conversation: the caller must splice the `message/*` facts back
/// in (see `agentscope_core::journal::JournalProjection`). A full frame already carries it.
pub(crate) fn decode_frame(value: &Value, state_version: &str) -> Result<(AgentState, bool)> {
    let prefix = context_from_events(value);
    let snapshot = if prefix {
        let json = value
            .get("stateJson")
            .and_then(Value::as_str)
            .ok_or_else(|| journal_error("Prefix checkpoint carries no state"))?;
        serde_json::from_str(json)
            .map_err(|error| journal_error(format!("Prefix checkpoint state: {error}")))?
    } else {
        value.clone()
    };
    Ok((decode(&snapshot, state_version)?, prefix))
}

/// The snapshot a journal batch commits, when the batch carries one.
///
/// The last state-carrying entry wins: it is the newest native state in the batch.
pub(crate) fn from_batch(events: &[JournalEvent]) -> Result<Option<Value>> {
    let mut snapshot = None;
    for event in events {
        if !STATE_EVENTS.contains(&event.event_type.as_str()) {
            continue;
        }
        let Ok(data) = event.data() else {
            continue;
        };
        let Some(json) = data.get("stateJson").and_then(Value::as_str) else {
            continue;
        };
        // A prefix frame deliberately leaves `context` out and names the `message/*` facts that
        // carry it. Keep the payload as written so the flag survives to recovery: decoding it
        // into a state here would drop both the conversation and the flag.
        if context_from_events(&data) {
            snapshot = Some(data.clone());
            continue;
        }
        let state = AgentState::from_json_str(json)
            .map_err(|error| journal_error(format!("Cannot decode journaled state: {error}")))?;
        snapshot = Some(encode(&state)?);
    }
    Ok(snapshot)
}

/// Whether a state payload leaves the conversation to the `message/*` facts.
fn context_from_events(data: &Value) -> bool {
    data.get("contextFromEvents")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_native_version_is_not_java_s() {
        // The protocol is shared; the journal inside a checkpoint is not. If these ever matched,
        // a host would decode our frames as its own.
        assert_ne!(STATE_VERSION, "agentscope-thread-journal-v2");
    }

    #[test]
    fn a_checkpoint_written_under_the_legacy_version_still_restores() {
        let encoded = encode(&AgentState::default()).expect("encode");
        decode(&encoded, LEGACY_STATE_VERSION).expect("the legacy version stays readable");
        decode(&encoded, STATE_VERSION).expect("the current version restores");
    }

    #[test]
    fn a_foreign_checkpoint_is_refused_by_version() {
        let encoded = encode(&AgentState::default()).expect("encode");
        let error = decode(&encoded, "agentscope-thread-journal-v2")
            .expect_err("a foreign journal must not be decoded");
        assert!(error.to_string().contains(STATE_VERSION), "{error}");
    }
}
