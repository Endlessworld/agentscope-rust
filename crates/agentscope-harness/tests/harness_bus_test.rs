//! Integration tests for the harness bus module: the filesystem-backed message
//! bus (drain queue / replay log / inbox / wakeup / session events) and the
//! async-tool registry.
use std::sync::Arc;

use agentscope_harness::{
    AsyncToolRecord, AsyncToolRegistry, Filesystem, LocalFilesystem, MessageBus,
    WorkspaceAsyncToolRegistry, WorkspaceMessageBus,
};
use chrono::{Duration as ChronoDuration, Utc};
use serde_json::json;

async fn temp_dir(tag: &str) -> std::path::PathBuf {
    let base = std::env::temp_dir().join(format!(
        "agentscope_harness_bus_{tag}_{}",
        std::process::id()
    ));
    let _ = tokio::fs::remove_dir_all(&base).await;
    tokio::fs::create_dir_all(&base).await.unwrap();
    base
}

// ---- Mode A: drain queue ----

#[tokio::test]
async fn queue_drain_consumes_atomically() {
    let dir = temp_dir("queue").await;
    let fs: Arc<dyn Filesystem> = Arc::new(LocalFilesystem::sandboxed(&dir));
    let bus = WorkspaceMessageBus::new(fs, "/bus");

    let id1 = bus.queue_push("q", json!({"n": 1})).await.unwrap();
    let id2 = bus.queue_push("q", json!({"n": 2})).await.unwrap();
    assert_ne!(id1, id2);

    let drained = bus.queue_drain("q", 10).await.unwrap();
    assert_eq!(drained.len(), 2);
    assert_eq!(drained[0].id, id1);
    assert_eq!(drained[1].id, id2);
    assert_eq!(drained[1].payload["n"], 2);

    // Second drain returns nothing: entries were consumed atomically.
    let again = bus.queue_drain("q", 10).await.unwrap();
    assert!(again.is_empty());

    let _ = tokio::fs::remove_dir_all(&dir).await;
}

#[tokio::test]
async fn queue_peek_and_delete() {
    let dir = temp_dir("queue_peek").await;
    let fs: Arc<dyn Filesystem> = Arc::new(LocalFilesystem::sandboxed(&dir));
    let bus = WorkspaceMessageBus::new(fs, "/bus");

    assert!(!bus.queue_peek("peek-q").await.unwrap());
    bus.queue_push("peek-q", json!({"a": 1})).await.unwrap();
    assert!(bus.queue_peek("peek-q").await.unwrap());

    bus.queue_delete("peek-q").await.unwrap();
    assert!(!bus.queue_peek("peek-q").await.unwrap());
    // Delete is idempotent.
    bus.queue_delete("peek-q").await.unwrap();

    let _ = tokio::fs::remove_dir_all(&dir).await;
}

#[tokio::test]
async fn queue_drain_honors_max_count() {
    let dir = temp_dir("queue_max").await;
    let fs: Arc<dyn Filesystem> = Arc::new(LocalFilesystem::sandboxed(&dir));
    let bus = WorkspaceMessageBus::new(fs, "/bus");

    for i in 0..5 {
        bus.queue_push("partial", json!({"i": i})).await.unwrap();
    }
    let drained = bus.queue_drain("partial", 2).await.unwrap();
    assert_eq!(drained.len(), 2);
    assert_eq!(drained[0].payload["i"], 0);
    assert_eq!(drained[1].payload["i"], 1);

    // The remaining three are still there.
    let rest = bus.queue_drain("partial", 10).await.unwrap();
    assert_eq!(rest.len(), 3);
    assert_eq!(rest[0].payload["i"], 2);

    let _ = tokio::fs::remove_dir_all(&dir).await;
}

/// Every file name across all queue directories under `busRoot`.
fn queue_files(dir: &std::path::Path) -> Vec<String> {
    let mut names = Vec::new();
    let Ok(queues) = std::fs::read_dir(dir.join("bus").join("queues")) else {
        return names;
    };
    for queue in queues {
        for file in std::fs::read_dir(queue.unwrap().path()).unwrap() {
            names.push(file.unwrap().file_name().to_string_lossy().into_owned());
        }
    }
    names.sort();
    names
}

#[tokio::test]
async fn queue_entries_publish_a_ready_marker_after_the_payload() {
    let dir = temp_dir("queue_layout").await;
    let fs: Arc<dyn Filesystem> = Arc::new(LocalFilesystem::sandboxed(&dir));
    let bus = WorkspaceMessageBus::new(fs, "/bus");

    let id = bus.queue_push("lay", json!({"n": 1})).await.unwrap();
    assert_eq!(
        queue_files(&dir)
            .into_iter()
            .filter(|f| f != ".keep") // directory marker written by `ensure_dir`
            .collect::<Vec<_>>(),
        vec![format!("{id}.payload"), format!("{id}.ready")]
    );

    // Draining removes the marker, its payload and the claim.
    assert_eq!(bus.queue_drain("lay", 10).await.unwrap().len(), 1);
    assert!(
        queue_files(&dir).iter().all(|f| f == ".keep"),
        "{:?}",
        queue_files(&dir)
    );

    let _ = tokio::fs::remove_dir_all(&dir).await;
}

#[tokio::test]
async fn a_payload_without_a_ready_marker_is_not_drainable() {
    let dir = temp_dir("queue_pending").await;
    let fs: Arc<dyn Filesystem> = Arc::new(LocalFilesystem::sandboxed(&dir));
    let bus = WorkspaceMessageBus::new(fs, "/bus");

    let id = bus.queue_push("pending", json!({"n": 1})).await.unwrap();
    // Simulate a producer that wrote the payload but has not published it yet.
    let queue_dir = std::fs::read_dir(dir.join("bus").join("queues"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    std::fs::remove_file(queue_dir.join(format!("{id}.ready"))).unwrap();

    assert!(!bus.queue_peek("pending").await.unwrap());
    assert!(bus.queue_drain("pending", 10).await.unwrap().is_empty());

    // Once published, the entry becomes drainable.
    std::fs::write(queue_dir.join(format!("{id}.ready")), "").unwrap();
    let drained = bus.queue_drain("pending", 10).await.unwrap();
    assert_eq!(drained.len(), 1);
    assert_eq!(drained[0].payload["n"], 1);

    let _ = tokio::fs::remove_dir_all(&dir).await;
}

#[tokio::test]
async fn a_claimed_entry_is_not_returned_to_a_second_drainer() {
    let dir = temp_dir("queue_claim").await;
    let fs: Arc<dyn Filesystem> = Arc::new(LocalFilesystem::sandboxed(&dir));
    let bus = WorkspaceMessageBus::new(fs, "/bus");

    let id = bus.queue_push("claim", json!({"n": 1})).await.unwrap();
    let queue_dir = std::fs::read_dir(dir.join("bus").join("queues"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    // Another drainer won the claim for this entry.
    std::fs::write(queue_dir.join(format!("{id}.ready.claim")), "").unwrap();

    assert!(bus.queue_drain("claim", 10).await.unwrap().is_empty());

    // The entry survives and is delivered once the claim is released.
    std::fs::remove_file(queue_dir.join(format!("{id}.ready.claim"))).unwrap();
    let drained = bus.queue_drain("claim", 10).await.unwrap();
    assert_eq!(drained.len(), 1);
    assert_eq!(drained[0].id, id);

    let _ = tokio::fs::remove_dir_all(&dir).await;
}

#[tokio::test]
async fn legacy_json_queue_entries_are_still_drained() {
    let dir = temp_dir("queue_legacy").await;
    let fs: Arc<dyn Filesystem> = Arc::new(LocalFilesystem::sandboxed(&dir));
    let bus = WorkspaceMessageBus::new(fs, "/bus");

    // Create the queue directory, then drop a pre-upgrade entry into it.
    bus.queue_push("legacy", json!({"old": false}))
        .await
        .unwrap();
    assert_eq!(bus.queue_drain("legacy", 10).await.unwrap().len(), 1);
    let queue_dir = std::fs::read_dir(dir.join("bus").join("queues"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    std::fs::write(
        queue_dir.join("00000000000000000009.json"),
        "{\"old\":true}",
    )
    .unwrap();

    let drained = bus.queue_drain("legacy", 10).await.unwrap();
    assert_eq!(drained.len(), 1);
    assert_eq!(drained[0].id, "00000000000000000009");
    assert_eq!(drained[0].payload["old"], true);
    assert!(bus.queue_drain("legacy", 10).await.unwrap().is_empty());

    let _ = tokio::fs::remove_dir_all(&dir).await;
}

// ---- Mode C: replay log ----

#[tokio::test]
async fn log_append_read_with_since_cursor() {
    let dir = temp_dir("log").await;
    let fs: Arc<dyn Filesystem> = Arc::new(LocalFilesystem::sandboxed(&dir));
    let bus = WorkspaceMessageBus::new(fs, "/bus");

    let e1 = bus.log_append("log", json!({"i": 1}), 100).await.unwrap();
    let e2 = bus.log_append("log", json!({"i": 2}), 100).await.unwrap();
    let e3 = bus.log_append("log", json!({"i": 3}), 100).await.unwrap();

    // Read from the beginning.
    let all = bus.log_read("log", None, 100).await.unwrap();
    assert_eq!(all.len(), 3);
    assert_eq!(all[0].id, e1);
    assert_eq!(all[2].id, e3);

    // Read strictly after cursor e1.
    let after = bus.log_read("log", Some(&e1), 100).await.unwrap();
    assert_eq!(after.len(), 2);
    assert_eq!(after[0].id, e2);
    assert_eq!(after[1].id, e3);

    // maxCount caps results.
    let capped = bus.log_read("log", None, 2).await.unwrap();
    assert_eq!(capped.len(), 2);

    // Non-destructive: reading again returns the same entries.
    let all_again = bus.log_read("log", None, 100).await.unwrap();
    assert_eq!(all_again.len(), 3);

    let _ = tokio::fs::remove_dir_all(&dir).await;
}

#[tokio::test]
async fn log_append_trims_to_max_len() {
    let dir = temp_dir("log_cap").await;
    let fs: Arc<dyn Filesystem> = Arc::new(LocalFilesystem::sandboxed(&dir));
    let bus = WorkspaceMessageBus::new(fs, "/bus");

    for i in 0..5 {
        bus.log_append("cap", json!({"i": i}), 3).await.unwrap();
    }
    let all = bus.log_read("cap", None, 100).await.unwrap();
    assert_eq!(all.len(), 3);
    assert_eq!(all[0].payload["i"], 2); // oldest two trimmed
    assert_eq!(all[2].payload["i"], 4);

    let _ = tokio::fs::remove_dir_all(&dir).await;
}

#[tokio::test]
async fn log_trim_removes_entries() {
    let dir = temp_dir("log_trim").await;
    let fs: Arc<dyn Filesystem> = Arc::new(LocalFilesystem::sandboxed(&dir));
    let bus = WorkspaceMessageBus::new(fs, "/bus");

    bus.log_append("lt", json!({"x": 1}), 100).await.unwrap();
    bus.log_append("lt", json!({"x": 2}), 100).await.unwrap();
    assert_eq!(bus.log_read("lt", None, 100).await.unwrap().len(), 2);

    bus.log_trim("lt").await.unwrap();
    assert!(bus.log_read("lt", None, 100).await.unwrap().is_empty());
    bus.log_trim("lt").await.unwrap(); // idempotent

    let _ = tokio::fs::remove_dir_all(&dir).await;
}

// ---- Domain helpers: inbox ----

#[tokio::test]
async fn inbox_push_drain_has_messages() {
    let dir = temp_dir("inbox").await;
    let fs: Arc<dyn Filesystem> = Arc::new(LocalFilesystem::sandboxed(&dir));
    let bus = WorkspaceMessageBus::new(fs, "/bus");

    assert!(!bus.inbox_has_messages("sess-1").await.unwrap());

    bus.inbox_push("sess-1", json!({"kind": "hint", "text": "hello"}))
        .await
        .unwrap();
    bus.inbox_push("sess-1", json!({"kind": "hint", "text": "world"}))
        .await
        .unwrap();
    assert!(bus.inbox_has_messages("sess-1").await.unwrap());

    let drained = bus.inbox_drain("sess-1", 10).await.unwrap();
    assert_eq!(drained.len(), 2);
    assert_eq!(drained[0].payload["text"], "hello");
    assert_eq!(drained[1].payload["text"], "world");

    // Inbox is isolated per session.
    assert!(!bus.inbox_has_messages("sess-2").await.unwrap());
    assert!(!bus.inbox_has_messages("sess-1").await.unwrap());

    let _ = tokio::fs::remove_dir_all(&dir).await;
}

// ---- Domain helpers: session events ----

#[tokio::test]
async fn session_publish_and_read_events() {
    let dir = temp_dir("events").await;
    let fs: Arc<dyn Filesystem> = Arc::new(LocalFilesystem::sandboxed(&dir));
    let bus = WorkspaceMessageBus::new(fs, "/bus");

    let e1 = bus
        .session_publish_event("sess-9", json!({"type": "start"}))
        .await
        .unwrap();
    let e2 = bus
        .session_publish_event("sess-9", json!({"type": "finish"}))
        .await
        .unwrap();
    assert_ne!(e1, e2);

    let events = bus.session_read_events("sess-9", None, 100).await.unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].id, e1);
    assert_eq!(events[1].payload["type"], "finish");

    // Cursor-based replay.
    let tail = bus
        .session_read_events("sess-9", Some(&e1), 100)
        .await
        .unwrap();
    assert_eq!(tail.len(), 1);
    assert_eq!(tail[0].id, e2);

    // Trimming clears the log for late subscribers.
    bus.session_trim_events("sess-9").await.unwrap();
    assert!(bus
        .session_read_events("sess-9", None, 100)
        .await
        .unwrap()
        .is_empty());

    // Events are isolated per session.
    bus.session_publish_event("other", json!({"type": "x"}))
        .await
        .unwrap();
    let other = bus.session_read_events("other", None, 100).await.unwrap();
    assert_eq!(other.len(), 1);
    assert!(bus
        .session_read_events("sess-9", None, 100)
        .await
        .unwrap()
        .is_empty());

    let _ = tokio::fs::remove_dir_all(&dir).await;
}

// ---- Domain helpers: wakeup ----

#[tokio::test]
async fn enqueue_wakeup_writes_wakeups_queue() {
    let dir = temp_dir("wakeup").await;
    let fs: Arc<dyn Filesystem> = Arc::new(LocalFilesystem::sandboxed(&dir));
    let bus = WorkspaceMessageBus::new(fs, "/bus");

    bus.enqueue_wakeup("user-1", "sess-1", "agent-1")
        .await
        .unwrap();

    let drained = bus.queue_drain("agentscope:wakeups", 10).await.unwrap();
    assert_eq!(drained.len(), 1);
    assert_eq!(drained[0].payload["userId"], "user-1");
    assert_eq!(drained[0].payload["sessionId"], "sess-1");
    assert_eq!(drained[0].payload["agentId"], "agent-1");

    let _ = tokio::fs::remove_dir_all(&dir).await;
}

#[tokio::test]
async fn an_unrestricted_filesystem_still_drains_its_queues() {
    // `HarnessAgent` defaults to an *unrestricted* `LocalFilesystem`, which resolves a
    // leading `/` as absolute. `Filesystem::ls` reports root-relative paths with that
    // leading slash, so a drain that fed them straight back to `read` silently returned
    // nothing (and left the entries behind) — every inbox hint and wakeup was lost.
    let dir = temp_dir("unrestricted").await;
    let fs: Arc<dyn Filesystem> = Arc::new(LocalFilesystem::new(&dir));
    // A relative bus root, as `HarnessAgent` uses: an unrestricted filesystem resolves a
    // leading `/` as absolute.
    let bus = WorkspaceMessageBus::new(fs, ".agentscope/bus");

    bus.enqueue_wakeup("user-1", "sess-1", "agent-1")
        .await
        .unwrap();
    let drained = bus.queue_drain("agentscope:wakeups", 10).await.unwrap();
    assert_eq!(drained.len(), 1, "the wakeup must be readable back");
    assert_eq!(drained[0].payload["sessionId"], "sess-1");
    assert!(
        bus.queue_drain("agentscope:wakeups", 10)
            .await
            .unwrap()
            .is_empty(),
        "a drained entry must be deleted"
    );

    bus.inbox_push("sess-1", serde_json::json!({"hint": "hi"}))
        .await
        .unwrap();
    let hints = bus.inbox_drain("sess-1", 10).await.unwrap();
    assert_eq!(hints.len(), 1, "the inbox hint must be readable back");
    assert_eq!(hints[0].payload["hint"], "hi");

    let _ = tokio::fs::remove_dir_all(&dir).await;
}

// ---- Mode D: degraded pub/sub ----

#[tokio::test]
async fn subscribe_returns_empty_poll_stream() {
    let dir = temp_dir("subscribe").await;
    let fs: Arc<dyn Filesystem> = Arc::new(LocalFilesystem::sandboxed(&dir));
    let bus = WorkspaceMessageBus::new(fs, "/bus");

    // Degraded pub/sub: no payload arrives immediately; ticks land every 3s.
    let mut rx = bus.subscribe("chan");
    assert!(rx.try_recv().is_err());
    let mut wakeup = bus.subscribe_wakeup();
    assert!(wakeup.try_recv().is_err());
    let mut events = bus.session_subscribe_events("sess-x");
    assert!(events.try_recv().is_err());

    let _ = tokio::fs::remove_dir_all(&dir).await;
}

// ---- AsyncToolRegistry ----

#[tokio::test]
async fn async_tool_registry_register_and_complete() {
    let dir = temp_dir("tools").await;
    let fs: Arc<dyn Filesystem> = Arc::new(LocalFilesystem::sandboxed(&dir));
    let reg = WorkspaceAsyncToolRegistry::new(fs, "/bus/async-tools");

    let rec = AsyncToolRecord::new("rec-1", "sess-1", "shell_execute", "call-1", Utc::now());
    reg.register(rec).await.unwrap();

    // A fresh RUNNING record is not stale.
    let stale = reg
        .find_stale("sess-1", ChronoDuration::minutes(30))
        .await
        .unwrap();
    assert!(stale.is_empty());

    reg.complete("rec-1", "ok").await.unwrap();
    let stale = reg
        .find_stale("sess-1", ChronoDuration::seconds(0))
        .await
        .unwrap();
    assert!(stale.is_empty(), "completed records are not stale");

    let _ = tokio::fs::remove_dir_all(&dir).await;
}

#[tokio::test]
async fn async_tool_registry_find_stale_and_mark_timeout() {
    let dir = temp_dir("tools_stale").await;
    let fs: Arc<dyn Filesystem> = Arc::new(LocalFilesystem::sandboxed(&dir));
    let reg = WorkspaceAsyncToolRegistry::new(fs, "/bus/async-tools");

    // A RUNNING record created long ago is stale.
    let old = Utc::now() - ChronoDuration::hours(2);
    let rec = AsyncToolRecord::new("rec-old", "sess-1", "shell_execute", "call-old", old);
    reg.register(rec).await.unwrap();

    // A fresh RUNNING record is not stale.
    let fresh = AsyncToolRecord::new("rec-new", "sess-1", "shell_execute", "call-new", Utc::now());
    reg.register(fresh).await.unwrap();

    let stale = reg
        .find_stale("sess-1", ChronoDuration::minutes(30))
        .await
        .unwrap();
    assert_eq!(stale.len(), 1);
    assert_eq!(stale[0].id, "rec-old");

    // markTimeout flips the status so the record is no longer returned.
    reg.mark_timeout("rec-old").await.unwrap();
    let stale = reg
        .find_stale("sess-1", ChronoDuration::minutes(30))
        .await
        .unwrap();
    assert!(stale.is_empty());

    let _ = tokio::fs::remove_dir_all(&dir).await;
}

#[tokio::test]
async fn async_tool_registry_fail_sets_status() {
    let dir = temp_dir("tools_fail").await;
    let fs: Arc<dyn Filesystem> = Arc::new(LocalFilesystem::sandboxed(&dir));
    let reg = WorkspaceAsyncToolRegistry::new(fs, "/bus/async-tools");

    let rec = AsyncToolRecord::new("rec-f", "sess-1", "shell_execute", "call-f", Utc::now());
    reg.register(rec).await.unwrap();
    reg.fail("rec-f", "boom").await.unwrap();

    // Even with a zero TTL, a FAILED record is never stale.
    let stale = reg
        .find_stale("sess-1", ChronoDuration::seconds(0))
        .await
        .unwrap();
    assert!(stale.is_empty());

    let _ = tokio::fs::remove_dir_all(&dir).await;
}

#[tokio::test]
async fn async_tool_registry_updates_unknown_id_is_noop() {
    let dir = temp_dir("tools_noop").await;
    let fs: Arc<dyn Filesystem> = Arc::new(LocalFilesystem::sandboxed(&dir));
    let reg = WorkspaceAsyncToolRegistry::new(fs, "/bus/async-tools");

    reg.complete("does-not-exist", "x").await.unwrap();
    reg.mark_timeout("does-not-exist").await.unwrap();
    reg.fail("does-not-exist", "x").await.unwrap();

    let _ = tokio::fs::remove_dir_all(&dir).await;
}

// ---- Unconfirmed completions (#4530) ----

#[tokio::test]
async fn a_completion_stays_unconfirmed_until_it_is_acknowledged() {
    let dir = temp_dir("completions").await;
    let fs: Arc<dyn Filesystem> = Arc::new(LocalFilesystem::sandboxed(&dir));
    let bus = WorkspaceMessageBus::new(fs, "/bus");

    bus.push_background_completion("s1", json!({"taskId": "t1", "hasResult": true}))
        .await
        .unwrap();
    assert!(bus.has_background_wakeup("s1").await.unwrap());

    // Reading is non-destructive: the same entry comes back twice.
    let first = bus.background_completions("s1", 10).await.unwrap();
    let second = bus.background_completions("s1", 10).await.unwrap();
    assert_eq!(first.len(), 1);
    assert_eq!(second.len(), 1, "a read must not consume the ledger entry");
    assert_eq!(first[0].payload["taskId"], "t1");

    bus.acknowledge_background_completion("s1", &first[0].id)
        .await
        .unwrap();
    assert!(bus
        .background_completions("s1", 10)
        .await
        .unwrap()
        .is_empty());
    assert!(!bus.has_background_wakeup("s1").await.unwrap());
    // Acknowledging twice is not an error.
    bus.acknowledge_background_completion("s1", &first[0].id)
        .await
        .unwrap();

    let _ = tokio::fs::remove_dir_all(&dir).await;
}

#[tokio::test]
async fn an_inbox_hint_alone_still_counts_as_pending_work() {
    let dir = temp_dir("completions_inbox").await;
    let fs: Arc<dyn Filesystem> = Arc::new(LocalFilesystem::sandboxed(&dir));
    let bus = WorkspaceMessageBus::new(fs, "/bus");

    assert!(!bus.has_background_wakeup("s1").await.unwrap());
    bus.inbox_push("s1", json!({"type": "hint"})).await.unwrap();
    assert!(bus.has_background_wakeup("s1").await.unwrap());

    let _ = tokio::fs::remove_dir_all(&dir).await;
}

#[tokio::test]
async fn a_corrupt_completion_entry_is_skipped_and_readable_entries_still_surface() {
    let dir = temp_dir("completions_corrupt").await;
    let fs: Arc<dyn Filesystem> = Arc::new(LocalFilesystem::sandboxed(&dir));
    let bus = WorkspaceMessageBus::new(fs, "/bus");

    bus.push_background_completion("s1", json!({"taskId": "t1"}))
        .await
        .unwrap();

    // Queue keys are hashed, so locate the session's completion queue by its published
    // `.ready` marker instead of recomputing the key, then drop a corrupt legacy `.json`
    // entry beside it.
    let queues = dir.join("bus").join("queues");
    let completion_dir = std::fs::read_dir(&queues)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            std::fs::read_dir(path)
                .map(|mut entries| {
                    entries.any(|e| e.unwrap().file_name().to_string_lossy().ends_with(".ready"))
                })
                .unwrap_or(false)
        })
        .expect("a completion queue directory exists");
    let corrupt = completion_dir.join("corrupt.json");
    std::fs::write(&corrupt, "System this is not json").unwrap();

    let completions = bus.background_completions("s1", 10).await.unwrap();
    assert_eq!(completions.len(), 1, "the corrupt entry is skipped");
    assert_eq!(completions[0].payload["taskId"], "t1");
    assert!(bus.has_background_wakeup("s1").await.unwrap());

    // Polling again stays healthy, and the corrupt completion is left in place: it may still
    // be acknowledged by the parent, so it is skipped rather than deleted.
    let again = bus.background_completions("s1", 10).await.unwrap();
    assert_eq!(again.len(), 1);
    assert_eq!(again[0].payload["taskId"], "t1");
    assert!(corrupt.exists(), "a corrupt completion must not be deleted");
    assert_eq!(
        std::fs::read_to_string(&corrupt).unwrap(),
        "System this is not json"
    );

    let _ = tokio::fs::remove_dir_all(&dir).await;
}
