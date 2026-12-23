//! Durable adapter for ACP (Agent Client Protocol) agents.
//!
//! Two layers, composable:
//!
//! - [`AcpHarnessAdapter`] (`HarnessAdapter`): one durable turn is one ACP `session/prompt`.
//! - [`AcpAgentExecutor`] (`Executor`): one durable tool call is one ACP `session/prompt`.
//!
//! Everything durable is authoritative; the ACP connection is only the transport of effects.
//! Streaming updates are best-effort previews; boundary events are committed with the
//! checkpoint. Design: `docs/rust/durable-adapter-acp/ACP_ADAPTER_DESIGN.md`.

pub mod adapter;
pub mod checkpoint;
pub mod config;
pub mod events;
pub mod executor;
pub mod input;
pub mod recovery;
pub mod scripted;
#[cfg(feature = "stdio")]
pub mod stdio;
pub mod transport;

pub use adapter::AcpHarnessAdapter;
pub use config::{
    AcpAdapterConfig, AcpAgentProfile, FsPolicy, PermissionPolicy, PromptReplay, TerminalPolicy,
    DEFAULT_DEFINITION_VERSION, DEFAULT_HARNESS, DEFAULT_TOOL_NAME, HARNESS_TYPE, STATE_VERSION,
};
pub use executor::AcpAgentExecutor;
pub use transport::{
    AcpPeer, AgentCapabilities, ClientInit, InteractionRequest, PeerEvent, PeerFactory,
    PromptHandle, PromptResult,
};
