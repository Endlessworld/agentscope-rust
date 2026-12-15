//! Binds the durable runtime to the AgentScope core/harness contracts.
//!
//! The bridge owns the *same* transaction on both sides: a native journal batch and the turn
//! revision it belongs to are committed by one durable commit, so a reader never sees one
//! without the other.

pub mod backend_thread_journal;
mod checkpoint;
pub mod execution_host;
pub mod harness_adapter;
mod model_facts;
pub mod native_recovery;
mod tool_facts;
pub mod tool_phase;

pub use backend_thread_journal::BackendThreadJournal;
pub use checkpoint::STATE_VERSION;
pub use execution_host::{
    pin, AgentScopeExecutionHost, FINALIZATION_COMPLETED, FINALIZATION_STARTED,
};
pub use harness_adapter::AgentScopeHarnessAdapter;
pub use native_recovery::{
    terminal, Dispatch, Evidence, EvidenceLookup, NativeToolRecovery, Replay,
};
pub use tool_phase::{
    Decision, DurableTool, StateDefinition, StateValue, ToolPhaseContext, ToolPhaseRunner,
};
