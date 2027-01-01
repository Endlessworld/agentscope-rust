//! Constants shared across the Gemini Interactions adapter.
//!
//! Mirrors `GeminiInteractionsConstants` plus the module-level connection
//! defaults reused from the existing Gemini adapter ([`crate::gemini::credential`]).

/// SPI provider identifier and URI prefix (`gemini-interactions:<model>`).
pub const PROVIDER_ID: &str = "gemini-interactions";

/// Prefix of the `provider:model` ids claimed by
/// [`crate::gemini_interactions::GeminiInteractionsModelProvider`].
pub const PREFIX: &str = "gemini-interactions:";

/// Default Gemini model name used when none is configured.
pub const DEFAULT_MODEL: &str = "gemini-2.5-flash";

/// REST endpoint path (stateless Interactions `create` call).
pub const INTERACTIONS_PATH: &str = "/v1/interactions";

/// Environment variable consulted when no explicit base URL is supplied.
pub const BASE_URL_ENV: &str = "GEMINI_BASE_URL";

/// Environment variable read when the creation context carries no API key.
pub const API_KEY_ENV: &str = crate::gemini::credential::API_KEY_ENV;

/// API-key header (Google's REST convention).
pub const API_KEY_HEADER: &str = crate::gemini::credential::API_KEY_HEADER;

/// Default Google Generative Language API base URL.
pub const DEFAULT_BASE_URL: &str = crate::gemini::credential::DEFAULT_BASE_URL;

/// `ThinkingBlock` metadata key holding ordered Interactions thought entries
/// (a JSON array of objects with `signature` and optional `summary`).
pub const METADATA_THOUGHTS: &str = "gemini.interactions.thoughts";

/// Key inside each [`METADATA_THOUGHTS`] entry storing `ThoughtStep.signature`.
pub const THOUGHT_SIGNATURE_KEY: &str = "signature";

/// Optional key inside each [`METADATA_THOUGHTS`] entry storing joined summary
/// text from `ThoughtStep.summary`.
pub const THOUGHT_SUMMARY_KEY: &str = "summary";

/// Response metadata key recording the interaction identifier returned by the API.
pub const METADATA_INTERACTION_ID: &str = "gemini.interactions.id";

/// Response metadata key recording the terminal or latest interaction status.
pub const METADATA_STATUS: &str = "gemini.interactions.status";

/// Response metadata key recording the creation timestamp returned by the API.
pub const METADATA_CREATED: &str = "gemini.interactions.created";

/// Response metadata key recording the last-updated timestamp returned by the API.
pub const METADATA_UPDATED: &str = "gemini.interactions.updated";

/// Response metadata key recording the service tier returned by the API.
pub const METADATA_SERVICE_TIER: &str = "gemini.interactions.service_tier";

/// Response metadata key recording `continuation_token` when the API returns
/// `requires_continuation`.
pub const METADATA_CONTINUATION_TOKEN: &str = "gemini.interactions.continuation_token";

/// Builds the stateless Interactions URL for a configured base URL.
///
/// A base URL that already ends with `/v1/interactions` is used as-is so a
/// caller-configured full endpoint never gets the path duplicated.
pub fn interactions_url(base_url: &str) -> String {
    let trimmed = base_url.trim_end_matches('/');
    if trimmed.ends_with(INTERACTIONS_PATH) {
        trimmed.to_string()
    } else {
        format!("{trimmed}{INTERACTIONS_PATH}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interactions_url_appends_the_path_once() {
        assert_eq!(
            interactions_url("https://generativelanguage.googleapis.com"),
            "https://generativelanguage.googleapis.com/v1/interactions"
        );
        assert_eq!(
            interactions_url("https://proxy.test/"),
            "https://proxy.test/v1/interactions"
        );
        assert_eq!(
            interactions_url("https://proxy.test/v1/interactions"),
            "https://proxy.test/v1/interactions"
        );
    }
}
