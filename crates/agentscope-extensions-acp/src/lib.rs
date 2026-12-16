//! ACP (Agent Client Protocol) CodingAgent integration.
//!
//! This module provides an ACP **agent** (server role) that wraps the core
//! [`ReActAgent`](agentscope_core::agent::ReActAgent) and communicates with an
//! ACP client (IDE/CLI) over stdio. It mirrors the Kotlin `AgiHarnessAgent`
//! and Java `HarnessCodingAgent` from the ai-agents project.
//!
//! Reference SDK: `agent-client-protocol` 2.2 (crates.io; schema 1.9, protocol v1).

// The `acp-v2` router wraps a handler graph that is already six `ChainedHandler` layers deep,
// and proving the connect future is `Send` overruns the default recursion budget of 128
// (`recursion_depth_exceeding_limit`, rust-lang/rust#159228). The budget is a compile-time
// parameter only: no runtime effect and no change to codegen.
#![recursion_limit = "256"]

pub mod coding_agent;
pub mod config;
pub mod cursors;
#[cfg(feature = "durable")]
pub mod deferred_effects;
pub mod elicitation;
pub mod event;
#[cfg(feature = "durable")]
mod event_queue;
pub mod ext;
mod file_patch;
pub mod mcp_over_acp;
pub mod mem;
pub mod model_config;
mod native_driver;
pub mod panic_log;
pub mod permission_store;
pub mod provider;
pub mod providers_admin;
pub mod recording;
pub mod retention;
pub mod roots;
pub mod session;
mod session_history;
pub mod setup;
pub mod support;
pub mod turn_driver;
/// Protocol v2 (draft) handler graph. Compiled only with the `acp-v2` feature.
#[cfg(feature = "acp-v2")]
pub mod v2;

pub use coding_agent::{
    compaction_context_window, compaction_trigger_for, compaction_window_tokens,
    release_catalog_if_unused, AcpCodingAgent, AcpCodingAgentBuilder, AcpCodingAgentService,
    ImageSupport, SessionBuild, ACP_CONTEXT_WINDOW_TOKENS,
};
pub use elicitation::{AskUserTool, ElicitationClient, ElicitationSlot};
pub use mcp_over_acp::{McpAcpConnection, McpAcpTool};
pub use provider::{ProviderDescriptor, ProviderRegistry};
pub use session::AcpAgentSession;
pub use support::ClientSupport;
