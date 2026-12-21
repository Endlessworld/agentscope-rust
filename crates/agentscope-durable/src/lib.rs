//! Recoverable, harness-neutral execution runtime.
//!
//! A turn is a durable state machine, not a stack frame: every state change is a fenced
//! commit against a single-writer lease, and every external tool effect carries an
//! execution identity so a restart can tell `applied`, `accepted` and `unknown` apart
//! instead of guessing.
//!
//! This crate is deliberately free of any harness or model dependency; the binding to a
//! concrete agent implementation lives in `agentscope-durable-adapter-agentscope`.

pub mod backend;
pub mod delegation;
pub mod error;
pub mod event_filter;
pub mod execution_store;
pub mod executor;
pub mod harness_adapter;
pub mod job;
mod json;
pub mod preview;
pub mod protocol;
pub mod runtime;
pub mod session;
pub mod session_backend;
pub mod session_push;
pub mod store;
pub mod tool_binding;
pub mod traffic;
pub mod types;
pub mod wakeups;

pub use backend::local::LocalBackend;
pub use delegation::{child_thread_id, fork_thread, DelegationExecutor};
pub use error::{DurableError, ErrorCode, Result};
pub use event_filter::{is_terminal_event, DeltaFilter, EventStreamOptions};
pub use execution_store::{
    Admission, DispatchRecord, DispatchState, ExecutionStore, MemoryExecutionStore, Publication,
    RecordStoreExecutionStore, DEFAULT_PUBLICATION_LEASE_MILLIS,
};
pub use executor::{Executor, ExecutorCapabilities, ExecutorRegistry, DEFAULT_EXECUTOR};
pub use harness_adapter::{AdapterCapabilities, EventSink, HarnessAdapter, HarnessContext};

/// Metadata key on a settled turn's `output` message carrying the warnings its adapter
/// reported (an array of `{ kind, callId, toolName?, executionId?, message? }` objects).
/// Protocol layers copy it to the client (`_meta.warnings`) next to the final reply.
pub const TURN_WARNINGS_KEY: &str = "agentscope_turn_warnings";
pub use job::{JobAction, JobCommand, JobFilter, JobPage, JobView};
pub use preview::{emit_preview, Preview, PreviewSink};
pub use runtime::{ActiveTurnCancellation, CancelTarget, DurableRuntime, TickOutcome};
pub use session::DurableSession;
pub use session_backend::{BackendCapabilities, SessionBackend};
pub use session_push::{
    CommittedLog, LocalSessionEventPush, SessionEventPush, SessionEventWatch, DEFAULT_PUSH_CAPACITY,
};
pub use tool_binding::{MapCatalog, ToolBinding, ToolCatalog};
pub use types::*;
pub use wakeups::{LocalWakeups, SubscriptionId, Wakeup, WakeupReason, WakeupSink, Wakeups};

/// The only clock a durable decision may use outside a store transaction.
pub fn now_millis() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or_default()
}
