//! Process-wide `session/update` fan-out.
//!
//! The WebSocket/HTTP server builds **one agent per connection** (deliberately isomorphic to the
//! stdio `one process, one conversation` model), so a client reload detaches from the agent
//! that is running the turn and resumes the session through a fresh instance. A turn's
//! notifications used to be written to the connection that sent the prompt; after a reload that
//! socket is gone, so the agent kept generating into the void and the new connection saw
//! nothing until the turn had finished and been persisted.
//!
//! This registry gives every session a small broadcast channel inside the process: a turn
//! publishes into it, and whichever connection is attached to that session (`session/new` or
//! `session/resume`) forwards the frames. Reloading mid-turn now continues the stream instead
//! of truncating it.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, OnceLock};

use agent_client_protocol::v2::schema as v2;
use agent_client_protocol::{v2::ConnectionTo, Client};
use tokio::sync::{broadcast, watch};

/// Backlog per session. Same spirit as the desktop bridge: a client that falls behind loses
/// old frames instead of stalling the turn.
const CAPACITY: usize = 4096;

/// One frame: the session it belongs to, its `_meta`, and the update itself.
pub(crate) type Frame = (v2::SessionId, Option<v2::Meta>, v2::SessionUpdate);

/// One session's fan-out state: the frame channel plus the token that retires the forwarder
/// registered by an earlier attach.
struct Attachment {
    frames: broadcast::Sender<Frame>,
    /// Bumped on every (re-)attach. The previous forwarder exits when it observes the change;
    /// without it a reload would leave one forwarder behind per reconnect (see `attach`).
    generation: watch::Sender<u64>,
}

fn registry() -> &'static Mutex<HashMap<String, Attachment>> {
    static REGISTRY: OnceLock<Mutex<HashMap<String, Attachment>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lock() -> MutexGuard<'static, HashMap<String, Attachment>> {
    registry()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Publishes one update to every connection attached to the session.
///
/// No attached connection means the frame is dropped: output from a turn nobody is watching
/// must not pile up in memory while the client reloads.
pub(crate) fn publish(frame: Frame) {
    let key = frame.0 .0.clone();
    publish_routed(&key, frame);
}

/// Publishes one update under an explicit routing key.
///
/// A frame's id and its routing key differ for subagent cards: they are routed by the parent
/// session (the one a client attaches to) while still naming the child session they belong to.
pub(crate) fn publish_routed(key: &str, frame: Frame) {
    let sender = {
        let registry = lock();
        registry.get(key).map(|entry| entry.frames.clone())
    };
    if let Some(sender) = sender {
        if sender.send(frame).is_err() {
            tracing::trace!("session/update dropped: no connection is attached to the session");
        }
    }
}

/// Registers one attach and retires the forwarder registered before it.
///
/// Returns this attach's frame receiver, the token that retires it, and how many forwarders were
/// retired (one per earlier attach still running).
fn subscribe(session_id: &str) -> (broadcast::Receiver<Frame>, watch::Receiver<u64>, usize) {
    let mut registry = lock();
    let entry = registry
        .entry(session_id.to_string())
        .or_insert_with(|| Attachment {
            frames: broadcast::channel(CAPACITY).0,
            generation: watch::channel(0u64).0,
        });
    // Bump before subscribing: this receiver must only see frames published afterwards.
    let next = entry.generation.borrow().wrapping_add(1);
    let retired = entry.frames.receiver_count();
    let _ = entry.generation.send(next);
    (
        entry.frames.subscribe(),
        entry.generation.subscribe(),
        retired,
    )
}

/// Attaches a connection to a session's frame stream.
///
/// Exactly one forwarder per session survives: attaching again retires the previous one. That
/// matters because the stdio bridge keeps the child (and its single connection) alive across a
/// page reload, so `terminated()` never fires — the forwarder registered before the reload would
/// otherwise keep writing every frame, and the client would receive each `session/update` once per
/// reload (`agent_message_chunk` bodies then show up adjacent/doubled).
pub(crate) fn attach(session_id: v2::SessionId, cx: ConnectionTo<Client>) {
    let (mut rx, mut generation, retired) = subscribe(&session_id.0);
    if retired > 0 {
        tracing::debug!(
            session = %session_id.0,
            retired,
            "v2 session bus: re-attach, retiring the previous forwarder"
        );
    }
    tracing::debug!(session = %session_id.0, "v2 session bus: connection attached");
    let task_cx = cx.clone();
    let _ = cx.spawn(async move {
        loop {
            // Biased so a retired forwarder leaves instead of draining more frames.
            let frame = tokio::select! {
                biased;
                _ = generation.changed() => break,
                frame = rx.recv() => frame,
                _ = task_cx.terminated() => break,
            };
            match frame {
                Ok((sid, meta, update)) => {
                    let mut out = v2::UpdateSessionNotification::new(sid, update);
                    if let Some(meta) = meta {
                        out = out.meta(meta);
                    }
                    if task_cx.send_notification(out).is_err() {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(dropped)) => {
                    tracing::warn!(dropped, "session/update frames outran the client; dropped");
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
        Ok(())
    });
}

/// Drops a session's channel once the session itself is gone.
pub(crate) fn forget(session_id: &str) {
    lock().remove(session_id);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A reload keeps the child (and its connection) alive, so the previous forwarder never sees
    /// `terminated()`. Re-attaching must retire it, or every frame goes out once per reload.
    #[test]
    fn reattaching_retires_the_previous_forwarder() {
        let (_first, mut first_generation, retired) = subscribe("bus-test-reattach");
        assert_eq!(retired, 0);
        let (_second, _second_generation, retired) = subscribe("bus-test-reattach");
        assert_eq!(retired, 1);
        assert!(matches!(first_generation.has_changed(), Ok(true)));
        forget("bus-test-reattach");
        assert!(first_generation.has_changed().is_err());
    }
}
