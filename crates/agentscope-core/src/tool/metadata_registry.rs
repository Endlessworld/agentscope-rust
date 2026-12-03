//! Out-of-band store for tool-result metadata that only the event stream consumes.
//!
//! Filesystem tools report the whole old/new text of every edit under `acp_diffs`, and a
//! transport renders it into a client-side diff without ever storing it. Carrying that payload
//! inside `EventData::metadata` means every hop keeps its own copy — the unbounded event queue,
//! the notification, the JSON round trip — of content that can be megabytes per file.
//!
//! With a registry installed the agent moves the payload here instead, keyed by tool-call id, and
//! the transport takes it while mapping the `ToolResultEnd` event. The event stays small, and the
//! payload is dropped as soon as it has been rendered.

use std::collections::VecDeque;
use std::sync::Mutex;

use crate::message::JsonMap;

/// Payloads kept before the oldest is dropped. A single turn rarely reports more than a handful;
/// the cap only protects against a consumer that never maps an event (no client attached).
pub const DEFAULT_CAPACITY: usize = 256;

/// Tool-result payloads waiting to be taken by a transport, keyed by tool-call id.
#[derive(Debug)]
pub struct ToolMetadataRegistry {
    pending: Mutex<VecDeque<PendingEntry>>,
    capacity: usize,
}

#[derive(Debug)]
struct PendingEntry {
    tool_call_id: String,
    metadata: JsonMap,
}

impl Default for ToolMetadataRegistry {
    fn default() -> Self {
        Self::new(DEFAULT_CAPACITY)
    }
}

impl ToolMetadataRegistry {
    /// Creates a registry that keeps at most `capacity` payloads.
    pub fn new(capacity: usize) -> Self {
        Self {
            pending: Mutex::new(VecDeque::new()),
            capacity: capacity.max(1),
        }
    }

    /// Stores `metadata` for `tool_call_id`, replacing an earlier payload for the same call
    /// (a retried call reports once) and dropping the oldest entry when the cap is reached.
    pub fn insert(&self, tool_call_id: &str, metadata: JsonMap) {
        if metadata.is_empty() {
            return;
        }
        let mut pending = self.lock();
        if let Some(entry) = pending
            .iter_mut()
            .find(|entry| entry.tool_call_id == tool_call_id)
        {
            entry.metadata = metadata;
            return;
        }
        while pending.len() >= self.capacity {
            pending.pop_front();
        }
        pending.push_back(PendingEntry {
            tool_call_id: tool_call_id.to_string(),
            metadata,
        });
    }

    /// Removes and returns the payload stored for `tool_call_id`.
    pub fn take(&self, tool_call_id: &str) -> Option<JsonMap> {
        let mut pending = self.lock();
        let index = pending
            .iter()
            .position(|entry| entry.tool_call_id == tool_call_id)?;
        pending.remove(index).map(|entry| entry.metadata)
    }

    /// Drops every pending payload (a turn ended and no consumer asked for them).
    pub fn clear(&self) {
        self.lock().clear();
    }

    /// Number of payloads waiting to be taken.
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    /// Whether no payload is waiting to be taken.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, VecDeque<PendingEntry>> {
        // A panic while holding the lock must not take the session down with it: the registry
        // holds render-only payload, so a poisoned queue is still usable.
        self.pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload(value: i64) -> JsonMap {
        let mut metadata = JsonMap::new();
        metadata.insert("acp_diffs".to_string(), serde_json::json!(value));
        metadata
    }

    #[test]
    fn a_taken_payload_is_removed() {
        let registry = ToolMetadataRegistry::new(4);
        registry.insert("call-1", payload(1));
        assert_eq!(registry.len(), 1);
        assert!(registry.take("call-1").is_some());
        assert!(registry.take("call-1").is_none());
        assert!(registry.is_empty());
    }

    #[test]
    fn a_repeated_insert_replaces_instead_of_growing() {
        let registry = ToolMetadataRegistry::new(4);
        registry.insert("call-1", payload(1));
        registry.insert("call-1", payload(2));
        assert_eq!(registry.len(), 1);
        let taken = registry.take("call-1").expect("payload was dropped");
        assert_eq!(taken["acp_diffs"], serde_json::json!(2));
    }

    #[test]
    fn the_oldest_payload_is_dropped_at_capacity() {
        let registry = ToolMetadataRegistry::new(2);
        registry.insert("call-1", payload(1));
        registry.insert("call-2", payload(2));
        registry.insert("call-3", payload(3));
        assert_eq!(registry.len(), 2);
        assert!(registry.take("call-1").is_none());
        assert!(registry.take("call-3").is_some());
    }

    #[test]
    fn an_empty_payload_is_not_stored() {
        let registry = ToolMetadataRegistry::new(2);
        registry.insert("call-1", JsonMap::new());
        assert!(registry.is_empty());
    }
}
