//! Stateless Gemini Interactions API adapter (MODEL-51 / Java `e35ead604`).
//!
//! Slice A of the Java migration: a stateless adapter for the Gemini
//! Interactions API (`POST {base_url}/v1/interactions`, `store=false`,
//! `automatic_continuation=false`).
//!
//! ## Java -> Rust mapping
//!
//! | Java | Rust |
//! |---|---|
//! | `GeminiInteractionsConstants` | [`constants`] |
//! | `InteractionsErrorTranslator` | [`errors`] |
//! | `InteractionsMediaConverter` | [`media`] |
//! | `InteractionsRequestMapper` + `InteractionsMultiAgentFormatter` | [`mapper`] |
//! | `InteractionsResponseParser` | [`parser`] |
//! | `InteractionsStreamingAssembler` | [`streaming`] |
//! | `GeminiInteractionsChatModel` | [`model`] |
//! | `GeminiInteractionsModelProvider` | [`provider`] |
//!
//! ## Wire shape (inferred)
//!
//! Java builds GAOS SDK objects (`CreateModelInteraction`, `Step`, `Content`,
//! `Interaction`, ...) which the SDK serialisers render as JSON. Rust has no such
//! SDK, so every request/response/SSE payload is built and read by hand using
//! the GAOS snake_case field names. The shapes are pinned by this crate's unit
//! tests; exact field names other than the Java-tested `response_format` wire
//! shape are a Rust-side inference.
//!
//! ## Known differences
//!
//! - Java translates Google GenAI SDK exception types; Rust has no SDK, so
//!   errors are produced at the wire layer through [`errors`] and
//!   `agentscope_core::Error` (`Error::Model` / `Error::Http`, retryability via
//!   `ModelError::with_retry_override`).
//! - Vertex AI (`project` / `location` / `vertexAI` options + `GoogleCredentials`)
//!   is not supported by this offline adapter (rejected by [`provider`], same as
//!   the Gemini provider).
//! - The provider claims only prefixed `gemini-interactions:<model>` ids, so
//!   `ModelRegistry::can_resolve` is false for them; use `resolve_with` (same
//!   shape as the MODEL-48/49/50 providers).
//! - Because SSE frames are read field-by-field, the Java SDK's "unknown event
//!   patched from raw JSON" recovery (missing `id` / `status`) has no Rust
//!   counterpart; absent fields are treated as blank instead of failing
//!   deserialization.

pub mod constants;
pub mod errors;
pub mod mapper;
pub mod media;
pub mod model;
pub mod parser;
pub mod provider;
pub mod streaming;

pub use constants::{
    interactions_url, API_KEY_ENV, API_KEY_HEADER, BASE_URL_ENV, DEFAULT_BASE_URL, DEFAULT_MODEL,
    INTERACTIONS_PATH, METADATA_CONTINUATION_TOKEN, METADATA_CREATED, METADATA_INTERACTION_ID,
    METADATA_SERVICE_TIER, METADATA_STATUS, METADATA_THOUGHTS, METADATA_UPDATED, PREFIX,
    PROVIDER_ID, THOUGHT_SIGNATURE_KEY, THOUGHT_SUMMARY_KEY,
};
pub use errors::{
    authentication_failure, deserialization_error, from_error_event, http_error, invalid_request,
    is_retryable_error_code, is_retryable_http_status, transport_failure,
};
pub use mapper::{
    format_direct_steps, format_multi_agent_steps, map_request, wrap_stateless_request,
    FormattedSteps, DEFAULT_CONVERSATION_HISTORY_PROMPT,
};
pub use media::{infer_mime_from_path, to_content, to_function_result_subcontent};
pub use model::{default_transport, GeminiInteractionsChatModel};
pub use parser::{
    build_metadata, map_finish_reason, parse, parse_from_sse_interaction, serialize_arguments,
    to_chat_usage,
};
pub use provider::GeminiInteractionsModelProvider;
pub use streaming::InteractionsStreamingAssembler;
