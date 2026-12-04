//! Context window table for well-known models, mirroring `ModelContextWindows`.
//!
//! Resolution is done by **longest prefix match**: a model id like
//! `gpt-4o-2024-05-13` matches the `gpt-4o` entry. Unknown models fall back to
//! the default (256k).

/// Longest-prefix-match table of model id prefixes to context window token counts.
pub const CONTEXT_WINDOW_TABLE: &[(&str, usize)] = &[
    // OpenAI / GPT
    ("gpt-4o-mini", 128_000),
    ("gpt-4o", 128_000),
    ("gpt-4.1-mini", 1_000_000),
    ("gpt-4.1-nano", 1_000_000),
    ("gpt-4.1", 1_000_000),
    ("gpt-4-turbo", 128_000),
    ("gpt-4", 8_192),
    ("gpt-3.5-turbo", 16_385),
    ("o4-mini", 200_000),
    ("o3-mini", 200_000),
    ("o3", 200_000),
    ("o1", 200_000),
    // DeepSeek: current models are >=200k and the catalog supersedes this table;
    // no 64k entries here. Unknown DeepSeek ids fall back to 256k.
    // GLM / Zhipu
    ("glm-4", 128_000),
    ("glm", 128_000),
    // Qwen
    ("qwen-max", 32_000),
    ("qwen-plus", 131_072),
    ("qwen-turbo", 1_000_000),
    ("qwen2.5", 131_072),
    ("qwen", 131_072),
    // Moonshot / Kimi
    ("moonshot", 128_000),
    ("kimi", 128_000),
    // xAI
    ("grok-", 131_072),
    // Meta
    ("llama", 131_072),
    // Anthropic
    ("claude", 200_000),
    // Gemini (the `gemini-3` default is 1M, like 2.5/2.0; 1.5 doubles it)
    ("gemini-3", 1_048_576),
    ("gemini-2.5", 1_048_576),
    ("gemini-2.0", 1_048_576),
    ("gemini-1.5", 2_097_152),
    ("gemini", 1_048_576),
    // Mistral
    ("mistral", 32_768),
    // Local / Ollama defaults
    ("gemma", 8_192),
    ("phi", 128_000),
];

/// Default context window size (in tokens) used when no prefix matches.
pub const DEFAULT_CONTEXT_WINDOW: usize = 256_000;

/// Input budget for a model whose window is genuinely unknown (declared 0 and nothing
/// learned from an earlier overflow).
///
/// Deliberately smaller than [`DEFAULT_CONTEXT_WINDOW`]: an unknown model that is really
/// 64k must not have its first request compiled against 256k, because the provider answers
/// with a hard 400 before the overflow can be learned. Overflow learning
/// (`LearnedContextWindows`) raises this budget as soon as the provider states the real
/// limit.
pub const FALLBACK_INPUT_TOKENS: usize = 64_000;

/// Model-id shapes a provider namespace adds around the real id.
///
/// `openai/gpt-4o`, `gpt-4o@2024-05-13` and `gpt-4o:latest` all name the `gpt-4o` entry.
fn namespaceless_candidates(model_id: &str) -> Vec<&str> {
    let trimmed = model_id.trim();
    let mut candidates = vec![trimmed];
    if let Some((_, bare)) = trimmed.rsplit_once('/') {
        if !bare.is_empty() {
            candidates.push(bare);
        }
    }
    // A trailing `@date` / `:tag` is metadata, not part of the family prefix.
    for candidate in candidates.clone() {
        for separator in ['@', ':'] {
            if let Some((head, _)) = candidate.split_once(separator) {
                if !head.is_empty() && head != candidate {
                    candidates.push(head);
                }
            }
        }
    }
    candidates
}

/// Resolves the context window size for the given model id.
///
/// Each candidate shape (full id, bare id without a provider namespace, id without an
/// `@date` / `:tag` suffix) is matched by longest prefix against
/// [`CONTEXT_WINDOW_TABLE`]; the longest matching prefix across all candidates wins.
/// Returns [`DEFAULT_CONTEXT_WINDOW`] when nothing matches.
pub fn resolve_context_window(model_id: &str) -> usize {
    namespaceless_candidates(model_id)
        .into_iter()
        .flat_map(|candidate| {
            CONTEXT_WINDOW_TABLE
                .iter()
                .filter(move |(prefix, _)| candidate.starts_with(prefix))
        })
        .max_by_key(|(prefix, _)| prefix.len())
        .map(|(_, size)| *size)
        .unwrap_or(DEFAULT_CONTEXT_WINDOW)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn longest_prefix_wins() {
        assert_eq!(resolve_context_window("gpt-4o-2024-05-13"), 128_000);
        assert_eq!(resolve_context_window("gpt-4o-mini"), 128_000);
        // gpt-4.1 prefixes are longer than gpt-4; must win via length.
        assert_eq!(resolve_context_window("gpt-4.1-2025-04-14"), 1_000_000);
    }

    #[test]
    fn exact_and_family() {
        assert_eq!(resolve_context_window("deepseek-chat"), 256_000);
        assert_eq!(
            resolve_context_window("claude-3-7-sonnet-20250219"),
            200_000
        );
        assert_eq!(resolve_context_window("grok-3"), 131_072);
    }

    #[test]
    fn gemini_windows_follow_the_family_prefix() {
        // `gemini-3` is the default model family (see `GeminiChatModel`): a missing
        // entry would leave it on the unknown-model default of 256k.
        assert_eq!(resolve_context_window("gemini-3.8-flash"), 1_048_576);
        assert_eq!(resolve_context_window("gemini-2.5-flash"), 1_048_576);
        assert_eq!(resolve_context_window("gemini-1.5-pro"), 2_097_152);
    }

    #[test]
    fn unknown_falls_back_to_default() {
        assert_eq!(
            resolve_context_window("some-custom-model"),
            DEFAULT_CONTEXT_WINDOW
        );
        assert_eq!(resolve_context_window(""), DEFAULT_CONTEXT_WINDOW);
    }

    #[test]
    fn provider_namespace_and_model_suffixes_are_tolerated() {
        assert_eq!(resolve_context_window("openai/gpt-4o"), 128_000);
        assert_eq!(resolve_context_window("gpt-4o@2024-05-13"), 128_000);
        assert_eq!(resolve_context_window("gpt-4o:latest"), 128_000);
        assert_eq!(
            resolve_context_window("azure/gpt-4.1-mini@2025-04-14"),
            1_000_000
        );
        // A namespace alone must not turn an unknown id into a known one.
        assert_eq!(
            resolve_context_window("openai/some-custom-model"),
            DEFAULT_CONTEXT_WINDOW
        );
    }

    #[test]
    fn the_input_fallback_is_smaller_than_the_default_window() {
        assert!(FALLBACK_INPUT_TOKENS < DEFAULT_CONTEXT_WINDOW);
    }
}
