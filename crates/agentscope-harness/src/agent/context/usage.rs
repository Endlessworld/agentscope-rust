//! Provider-reported context accounting.
//!
//! The only authority for "how big is the context" is the `usage.input_tokens` the provider
//! reports for the request it just ran. Nothing here estimates text: a local estimate uses a
//! different tokenizer and drifts (it runs high on code-heavy histories, which made sessions
//! compact before the configured trigger). A request without a provider report is therefore
//! *unknown*, not guessed: [`UsageSource::Unavailable`] carries `0` tokens and every caller
//! that decides something from the number must treat `0` as "no data".

use agentscope_core::message::{ChatUsage, Msg, MsgRole};
use agentscope_core::model::ToolSchema;

/// The manifest method string when the count comes from real provider usage.
pub const PROVIDER_METHOD: &str = "provider-usage-v2";
/// The manifest method string when no provider usage is available.
pub const UNAVAILABLE_METHOD: &str = "provider-usage-unavailable-v1";

/// Which authority produced a [`ContextUsage`] count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageSource {
    /// Real provider `input_tokens` from the latest assistant message.
    Provider,
    /// No provider usage is available yet (first call, a compaction, a model switch).
    Unavailable,
}

/// The current context size as reported by the provider.
#[derive(Debug, Clone)]
pub struct ContextUsage {
    /// The provider's `input_tokens`; `0` when unknown.
    pub tokens: i64,
    /// Whether `tokens` came from a provider report.
    pub source: UsageSource,
    /// The provider's exact `input_tokens` for the previous request, when available.
    pub provider_input_tokens: Option<u64>,
}

impl ContextUsage {
    /// The manifest `countingMethod` string.
    pub fn method(&self) -> &'static str {
        match self.source {
            UsageSource::Provider => PROVIDER_METHOD,
            UsageSource::Unavailable => UNAVAILABLE_METHOD,
        }
    }

    /// Whether real provider usage was available.
    pub fn is_provider_anchored(&self) -> bool {
        self.source == UsageSource::Provider
    }
}

/// Counts a request from the latest provider-reported usage.
///
/// `messages` must be the messages that will be sent. `tools` is accepted for call-site
/// compatibility and ignored: a provider count already covers the whole request, and nothing
/// here estimates the schemas. `model` is the live model name; a usage record produced by a
/// different model is ignored because its tokenizer does not apply.
pub fn context_usage(messages: &[Msg], _tools: &[ToolSchema], model: Option<&str>) -> ContextUsage {
    let Some((_, usage)) = last_provider_usage(messages, model) else {
        return ContextUsage {
            tokens: 0,
            source: UsageSource::Unavailable,
            provider_input_tokens: None,
        };
    };
    ContextUsage {
        tokens: usage.input_tokens as i64,
        source: UsageSource::Provider,
        provider_input_tokens: Some(usage.input_tokens),
    }
}

fn last_provider_usage(messages: &[Msg], model: Option<&str>) -> Option<(usize, ChatUsage)> {
    messages
        .iter()
        .enumerate()
        .rev()
        .find_map(|(index, message)| {
            if message.role != MsgRole::Assistant {
                return None;
            }
            let usage = message.usage?;
            if usage.input_tokens == 0 {
                return None;
            }
            if let Some(model) = model {
                // Messages recorded before the model tag existed carry no tag and are
                // accepted; a tag that names another model invalidates the anchor.
                if let Some(recorded) = message
                    .metadata
                    .get(Msg::METADATA_USAGE_MODEL)
                    .and_then(|value| value.as_str())
                {
                    if canonical_model(recorded) != canonical_model(model) {
                        return None;
                    }
                }
            }
            Some((index, usage))
        })
}

/// Model identity used to decide whether a recorded usage still describes the current
/// request.
///
/// A model id may carry a provider prefix that names the gateway rather than the tokenizer:
/// `deepseek-v4.1-flash` and `workbuddy/deepseek-v4.1-flash` are the same model. Comparing
/// the raw strings would drop a perfectly valid provider anchor after a provider rename, and
/// the fallback local estimate runs ~20% high — which shows up as a conversation that
/// compacts *before* the configured trigger (and compacts again right after a session is
/// resumed).
fn canonical_model(name: &str) -> &str {
    name.rsplit('/').next().unwrap_or(name).trim()
}

/// Removes usage records that no longer describe the current request.
///
/// Compaction replaces the prefix with a summary while retaining a tail. Usage attached
/// to retained messages was produced against the old prefix, so anchoring on it would
/// count a request the provider never saw. The next post-compaction call re-establishes
/// a valid anchor.
pub fn strip_provider_usage(messages: Vec<Msg>) -> Vec<Msg> {
    messages
        .into_iter()
        .map(|mut message| {
            message.usage = None;
            message
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentscope_core::message::ChatUsage;

    fn usage(input: u64, output: u64) -> ChatUsage {
        ChatUsage {
            input_tokens: input,
            output_tokens: output,
            ..ChatUsage::default()
        }
    }

    fn assistant_with_usage(model: &str) -> Msg {
        let mut message = Msg::assistant("world");
        message.usage = Some(usage(1_000, 10));
        message.metadata.insert(
            Msg::METADATA_USAGE_MODEL.to_string(),
            serde_json::Value::String(model.to_string()),
        );
        message
    }

    #[test]
    fn the_provider_count_is_the_count() {
        let messages = vec![
            Msg::system("sys"),
            Msg::user("hello"),
            assistant_with_usage("model-a"),
        ];
        let usage = context_usage(&messages, &[], Some("model-a"));
        assert!(usage.is_provider_anchored());
        assert_eq!(usage.provider_input_tokens, Some(1_000));
        // Nothing is estimated for the newer request: the number is the provider's.
        assert_eq!(usage.tokens, 1_000);
        assert_eq!(usage.method(), PROVIDER_METHOD);
    }

    #[test]
    fn a_provider_prefix_does_not_invalidate_the_anchor() {
        // The history was recorded under the bare id; the live model is the same model behind a
        // provider-prefixed id. Dropping the anchor would fall back to the local estimate, which
        // runs high and compacts early (e.g. right after a session/load).
        let messages = vec![
            Msg::user("hello"),
            assistant_with_usage("deepseek-v4.1-flash"),
        ];
        let usage = context_usage(&messages, &[], Some("workbuddy/deepseek-v4.1-flash"));
        assert!(usage.is_provider_anchored());
        assert_eq!(usage.provider_input_tokens, Some(1_000));
    }

    #[test]
    fn a_usage_from_another_model_is_unknown_not_estimated() {
        let messages = vec![Msg::user("hello"), assistant_with_usage("model-a")];
        let usage = context_usage(&messages, &[], Some("model-b"));
        assert!(!usage.is_provider_anchored());
        assert_eq!(usage.provider_input_tokens, None);
        assert_eq!(usage.method(), UNAVAILABLE_METHOD);
        assert_eq!(usage.tokens, 0);
    }

    #[test]
    fn no_provider_usage_is_unknown_not_estimated() {
        let usage = context_usage(&[Msg::user("hello")], &[], None);
        assert!(!usage.is_provider_anchored());
        assert_eq!(usage.tokens, 0);
    }

    #[test]
    fn compaction_invalidates_retained_usage() {
        let stripped = strip_provider_usage(vec![assistant_with_usage("model-a")]);
        assert!(stripped[0].usage.is_none());
    }
}
