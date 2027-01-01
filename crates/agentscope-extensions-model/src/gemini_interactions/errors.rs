//! Error translation for the Gemini Interactions adapter.
//!
//! Mirrors the message-level behaviour of Java `InteractionsErrorTranslator`
//! (error codes, retryable classification, message prefixes). Java translates
//! Google GenAI SDK exception types; Rust has no such SDK, so the wire-level
//! pieces (SSE `error` event, HTTP status classification and the explicit
//! prefix constructors) are modelled as free functions producing a core
//! [`Error`] through [`ModelError`].

use agentscope_core::Error;
use serde_json::Value;

use crate::common::ModelError;
use crate::gemini_interactions::constants::PROVIDER_ID;

/// Error codes that represent a transient failure safe for retry.
const RETRYABLE_ERROR_CODES: [&str; 10] = [
    "rate_limit_exceeded",
    "resource_exhausted",
    "unavailable",
    "internal",
    "internal_error",
    "deadline_exceeded",
    "timeout",
    "overloaded",
    "service_unavailable",
    "too_many_requests",
];

/// Whether an HTTP status code represents a transient failure safe for retry
/// (408, 409, 429 or 5xx).
pub fn is_retryable_http_status(status: i64) -> bool {
    status == 408 || status == 409 || status == 429 || (500..600).contains(&status)
}

/// Whether an Interactions API error code represents a transient failure.
pub fn is_retryable_error_code(error_code: Option<&str>) -> bool {
    let Some(code) = error_code else {
        return false;
    };
    let code = code.trim();
    if code.is_empty() {
        return false;
    }
    RETRYABLE_ERROR_CODES.contains(&code.to_ascii_lowercase().as_str())
}

/// Translates an SSE `error` event payload (`{"error":{"code","message"}}`)
/// into a non-HTTP-status error preserving code and retryability.
pub fn from_error_event(error: Option<&Value>) -> Error {
    let code = error
        .and_then(|value| value.get("code"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|code| !code.is_empty());
    let message = error
        .and_then(|value| value.get("message"))
        .and_then(Value::as_str)
        .filter(|message| !message.is_empty())
        .unwrap_or("Gemini Interactions stream error");
    let full_message = match &code {
        Some(code) => format!("Gemini Interactions stream error [{code}]: {message}"),
        None => format!("Gemini Interactions stream error: {message}"),
    };
    let retryable = is_retryable_error_code(code.as_deref());
    ModelError::from_parts(PROVIDER_ID, 0, full_message, None, code)
        .with_retry_override(Some(retryable))
        .to_core()
}

/// A request-validation failure: never retryable.
pub fn invalid_request(message: impl Into<String>) -> Error {
    Error::Model(format!(
        "Invalid Gemini Interactions request: {}",
        message.into()
    ))
}

/// A response-deserialization failure: never retryable.
pub fn deserialization_error(detail: impl Into<String>) -> Error {
    Error::Model(format!(
        "Gemini Interactions response deserialization failed: {}",
        detail.into()
    ))
}

/// A transport / I/O / timeout failure: retryable.
pub fn transport_failure(detail: impl Into<String>) -> Error {
    Error::Http(format!(
        "Gemini Interactions transport failure: {}",
        detail.into()
    ))
}

fn build_message(prefix: &str, status: i64, detail: &str) -> String {
    if status > 0 {
        format!("{prefix} (HTTP {status}): {detail}")
    } else {
        format!("{prefix}: {detail}")
    }
}

/// Translates an HTTP client/server error response shaped as
/// `Gemini Interactions client error (HTTP n): detail [code]`.
///
/// `server_error` selects the server prefix; a blank `error_code` is omitted.
pub fn http_error(
    status: i64,
    detail: &str,
    error_code: Option<&str>,
    server_error: bool,
) -> Error {
    let code = error_code.map(str::trim).filter(|code| !code.is_empty());
    let prefix = if server_error {
        "Gemini Interactions server error"
    } else {
        "Gemini Interactions client error"
    };
    let mut message = build_message(prefix, status, detail);
    if let Some(code) = code {
        message.push_str(&format!(" [{code}]"));
    }
    let retryable = is_retryable_http_status(status)
        || (server_error && status <= 0)
        || is_retryable_error_code(code);
    let status_u16 = status.clamp(0, u16::MAX as i64) as u16;
    ModelError::from_parts(
        PROVIDER_ID,
        status_u16,
        message,
        None,
        code.map(str::to_string),
    )
    .with_retry_override(Some(retryable))
    .to_core()
}

/// Authentication failure prefix (`Gemini Interactions authentication failed`).
pub fn authentication_failure(status: i64, detail: &str) -> Error {
    let status = if status > 0 { status } else { 401 };
    let message = build_message("Gemini Interactions authentication failed", status, detail);
    ModelError::from_parts(PROVIDER_ID, status as u16, message, None, None)
        .with_retry_override(Some(false))
        .to_core()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn retryable_http_statuses_match_java() {
        for status in [408, 409, 429, 500, 503, 599] {
            assert!(is_retryable_http_status(status), "{status}");
        }
        for status in [0, 200, 400, 401, 404, 600] {
            assert!(!is_retryable_http_status(status), "{status}");
        }
    }

    #[test]
    fn retryable_error_codes_are_case_insensitive_and_trimmed() {
        assert!(is_retryable_error_code(Some(" RESOURCE_EXHAUSTED ")));
        assert!(is_retryable_error_code(Some("timeout")));
        assert!(!is_retryable_error_code(Some("invalid_argument")));
        assert!(!is_retryable_error_code(Some("  ")));
        assert!(!is_retryable_error_code(None));
    }

    #[test]
    fn error_event_message_carries_code_and_retryability() {
        let retryable = from_error_event(Some(
            &json!({"code": "rate_limit_exceeded", "message": "slow down"}),
        ));
        assert!(retryable.is_retryable());
        assert!(retryable
            .to_string()
            .contains("Gemini Interactions stream error [rate_limit_exceeded]: slow down"));

        let fatal = from_error_event(Some(&json!({"code": "invalid_argument", "message": "bad"})));
        assert!(!fatal.is_retryable());
        assert!(fatal.to_string().contains("[invalid_argument]: bad"));

        let bare = from_error_event(None);
        assert!(!bare.is_retryable());
        assert!(bare
            .to_string()
            .contains("Gemini Interactions stream error"));
    }

    #[test]
    fn static_prefixes_are_stable() {
        let invalid = invalid_request("bad");
        assert!(!invalid.is_retryable());
        assert!(invalid
            .to_string()
            .contains("Invalid Gemini Interactions request: bad"));

        let deser = deserialization_error("oops");
        assert!(!deser.is_retryable());
        assert!(deser
            .to_string()
            .contains("Gemini Interactions response deserialization failed: oops"));

        let transport = transport_failure("reset");
        assert!(transport.is_retryable());
        assert!(transport
            .to_string()
            .contains("Gemini Interactions transport failure: reset"));
    }

    #[test]
    fn http_error_prefixes_and_flags() {
        let client = http_error(400, "bad field", Some("invalid_argument"), false);
        assert!(!client.is_retryable());
        assert!(client
            .to_string()
            .contains("Gemini Interactions client error (HTTP 400): bad field [invalid_argument]"));

        let server = http_error(503, "boom", None, true);
        assert!(server.is_retryable());
        assert!(server
            .to_string()
            .contains("Gemini Interactions server error (HTTP 503): boom"));

        let code_retry = http_error(400, "try later", Some("overloaded"), false);
        assert!(code_retry.is_retryable());
    }
}
