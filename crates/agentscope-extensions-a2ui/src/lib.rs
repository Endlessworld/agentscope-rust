//! `agentscope-extensions-a2ui` — the A2UI v1.0 protocol extension.
//!
//! Ported from the Java `agentscope-extensions-a2ui` module (commit `30b371b1e`). The official
//! A2UI v1.0 documents (Basic Catalog with 18 components, `common_types.json`, the
//! agent-to-renderer / renderer-to-agent schemas) are bundled verbatim under
//! `resources/a2ui/v1_0/`; they originate from the A2UI specification and are redistributed
//! under the repository's Apache-2.0 license.
//!
//! ## D1 scope
//!
//! * [`config`] — [`A2uiConfig`] defaults and builder (catalog selection, limits, renderer knobs).
//! * [`envelope`] — protocol constants, [`envelope::A2uiEnvelope`], `(de)serialization` helpers,
//!   [`envelope::tree_normalizer`] (nested / legacy / JSON-string trees → flat v1.0 list) and
//!   [`envelope::validator`] (per-component JSON Schema + graph reachability + data-model bindings).
//! * [`catalog`] — bundled [`catalog::A2uiCatalog`] loading, component allowlist pruning, and
//!   cross-catalog ownership (`catalogId` stamping metadata).
//!
//! ## KV cache deviation from Java (裁定 R4=b)
//!
//! Java's `A2uiMiddleware#onReasoning` rewrites already-sent `a2ui_render` tool results into short
//! prose on subsequent model calls. That changes the prefix of every request and invalidates the
//! provider prompt cache, which violates the repository's highest constraint (`AGENTS.md`). Rust
//! therefore keeps the model-visible tool result text as a fixed short prose summary **from the
//! first turn**, and carries the full envelope in `ToolResultBlock.metadata` (for UI/event
//! consumers, not the model). `on_system_prompt` may only append construction-time constants
//! (the static system-prompt block and a wiring-time preference block).
//!
//! ## D2 scope
//!
//! * [`state`] — [`state::A2uiSurfaceRegistry`] (session surfaces via `AgentStateStore`),
//!   [`state::A2uiRunState`] / [`state::A2uiRunStates`] (per-run idempotency holder).
//! * [`render`] — [`A2uiRenderer`]: validation, surface resolution, envelope construction and the
//!   fixed prose summary.
//! * [`tool`] — [`A2uiRenderTool`] (`a2ui_render`) and [`AskUserQuestionTool`] (`ask_user_question`,
//!   plain mode).
//! * [`middleware`] — [`A2uiMiddleware`] (`on_agent` run holder, static `on_system_prompt` append).
//! * [`extension`] — [`A2uiExtension`]: `install(&mut Toolkit)` + `middleware()`.
//!
//! ## D3 scope
//!
//! * [`render_manager`] — [`A2uiRenderManager`]: throwaway `ReActAgent` render sub-agent with the
//!   internal `a2ui_present` tool (`render_max_iters`, `render_timeout`, optional render model).
//! * Custom catalogs: `http(s)` sources are fetched and layered over the basic catalog.
//!
//! ## D4 scope
//!
//! * [`clarification`] — [`ClarificationMiddleware`]: the plain `ask_user_question` tool install
//!   (no A2UI runtime needed).
//! * [`AskUserQuestionTool`] A2UI form flavour: `mode="a2ui"` (or `ask_user_question_a2ui(true)`)
//!   compiles the declarative form spec into a v1.0 component tree and suspends with the envelope.
//! * Public tree tools: [`A2uiPresentTool`] (`a2ui_present`) and [`A2uiCatalogTool`] (`a2ui_catalog`).
//! * KV cache regression suite: the sent message prefix stays byte-identical across turns; the
//!   envelope never reaches the model-visible text and the middleware never touches
//!   `on_reasoning`.

pub mod catalog;
pub mod clarification;
pub mod config;
pub mod envelope;
pub mod error;
pub mod extension;
#[cfg(test)]
mod kv_cache_tests;
pub mod middleware;
pub mod render;
pub mod render_manager;
pub mod state;
#[cfg(test)]
pub(crate) mod test_support;
pub mod tool;

pub use catalog::{A2uiCatalog, A2uiSchemas};
pub use clarification::ClarificationMiddleware;
pub use config::A2uiConfig;
pub use envelope::A2uiEnvelope;
pub use error::A2uiError;
pub use extension::A2uiExtension;
pub use middleware::A2uiMiddleware;
pub use render::{A2uiRenderer, RenderedEnvelope};
pub use render_manager::A2uiRenderManager;
pub use state::{
    A2uiRunState, A2uiRunStates, A2uiSurfaceRegistry, A2uiSurfaceState, RunScope, SurfaceRef,
};
pub use tool::{
    A2uiCatalogTool, A2uiPresentTool, A2uiRenderTool, AskUserQuestionTool, EnvelopeSink,
    RejectionSink,
};
