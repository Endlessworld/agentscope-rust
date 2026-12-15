//! Context window table for well-known models, mirroring `ModelContextWindows`.
//!
//! Resolution is done by **longest prefix match**: a model id like
//! `gpt-4o-2024-05-13` matches the `gpt-4o` entry. Unknown models fall back to
//! the default (256k).

/// Longest-prefix-match table of model id prefixes to context window token counts.
pub const CONTEXT_WINDOW_TABLE: &[(&str, usize)] = &[
    // OpenAI / GPT
    ("gpt-6", 1_050_000),
    ("gpt-5.6", 1_050_000),
    ("gpt-5.5", 1_050_000),
    ("gpt-5.4-mini", 400_000),
    ("gpt-5.4", 1_050_000),
    ("gpt-5.2", 400_000),
    ("gpt-5.1", 400_000),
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
    ("o1-mini", 128_000),
    ("o1", 200_000),
    // DeepSeek: current models are >=200k and the catalog supersedes this table;
    // no 64k entries here. Unknown DeepSeek ids fall back to 256k.
    // GLM / Zhipu
    ("glm-5.4", 1_000_000),
    ("glm-5.3", 1_000_000),
    ("glm-5.2", 1_000_000),
    ("glm-5.1", 200_000),
    ("glm-4", 128_000),
    ("glm", 128_000),
    // Qwen
    ("qwen4-max", 1_000_000),
    ("qwen4-35b", 1_000_000),
    ("qwen3.8", 1_000_000),
    ("qwen3.7", 1_000_000),
    ("qwen3.6", 1_000_000),
    ("qwen3.5", 1_000_000),
    ("qwen-max", 32_000),
    ("qwen-plus", 131_072),
    ("qwen-turbo", 1_000_000),
    ("qwen-long", 10_000_000),
    ("qwen2.5", 131_072),
    ("qvq", 131_072),
    ("qwq", 131_072),
    ("qwen", 131_072),
    // MinMax
    ("minimax-m4", 1_000_000),
    ("minimax-m3", 1_000_000),
    // Moonshot / Kimi
    ("kimi-k3.1-pro", 1_048_576),
    ("kimi-k3", 1_048_576),
    ("moonshot", 128_000),
    ("kimi", 128_000),
    // Anthropic
    ("claude-fable-5", 1_000_000),
    ("claude-mythos-5", 1_000_000),
    ("claude-opus-5", 1_000_000),
    ("claude-sonnet-5", 1_000_000),
    ("claude-haiku-5", 1_000_000),
    ("claude-opus-4-8", 1_000_000),
    ("claude-opus-4-7", 1_000_000),
    ("claude-opus-4-6", 1_000_000),
    ("claude-sonnet-4-6", 1_000_000),
    ("claude", 200_000),
    // xAI
    ("grok-4.7", 500_000),
    ("grok-4.6", 500_000),
    ("grok-4.5", 500_000),
    ("grok-4.3", 1_000_000),
    ("grok-4.20", 1_000_000),
    ("grok-4-fast", 2_000_000),
    ("grok-build-0.1", 256_000),
    ("grok-", 131_072),
    // Meta
    ("llama", 131_072),
    ("muse-spark-open", 1_048_576),
    // Gemini (the `gemini-3` default is 1M, like 2.5/2.0; 1.5 doubles it)
    ("gemini-4", 1_048_576),
    ("gemini-3", 1_048_576),
    ("gemini-2.5", 1_048_576),
    ("gemini-2.0", 1_048_576),
    ("gemini-1.5", 2_097_152),
    ("gemini", 1_048_576),
    // StepFun
    ("step-5-preview", 1_000_000),
    ("step-5", 1_000_000),
    ("step-3.7-flash", 262_144),
    ("step-3.5-flash", 262_144),
    // ByteDance Doubao
    ("doubao-seed-evolving", 1_048_576),
    ("doubao-seed-2-1", 262_144),
    ("doubao-seed-2-0-lite", 262_144),
    // Tencent Hunyuan
    ("hy4", 1_000_000),
    ("hy3", 262_144),
    // Baidu ERNIE
    ("ernie-5.5", 1_000_000),
    ("ernie-light-dt", 1_000_000),
    ("ernie-5.1", 131_072),
    // iFlytek Spark
    ("spark-x2.6-preview", 262_144),
    ("spark-x2.6", 1_000_000),
    // Mistral
    ("mistral-large-4", 1_000_000),
    ("mistral", 32_768),
    // Cohere Command
    ("command-a-plus", 131_072),
    ("command-a", 262_144),
    // Google Gemma
    ("gemma-4-e2b", 131_072),
    ("gemma-4-e4b", 131_072),
    ("gemma-4", 262_144),
    // Xiaomi MiMo
    ("mimo-v2.6-flash", 1_000_000),
    // SenseNova
    ("sensenova-loop-9b-preview", 262_144),
    ("sensenova-loop-9b", 524_288),
    // Amazon Nova
    ("nova-2", 1_000_000),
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
    fn recent_model_families_are_covered() {
        assert_eq!(resolve_context_window("qwen4-max"), 1_000_000);
        assert_eq!(resolve_context_window("qwen4-35b-a3b"), 1_000_000);
        assert_eq!(resolve_context_window("qwen3.8-max"), 1_000_000);
        assert_eq!(resolve_context_window("glm-5.4"), 1_000_000);
        assert_eq!(resolve_context_window("glm-5.3"), 1_000_000);
        assert_eq!(resolve_context_window("glm-5.1"), 200_000);
        assert_eq!(resolve_context_window("minimax-m4"), 1_000_000);
        assert_eq!(resolve_context_window("minimax-m3"), 1_000_000);
        assert_eq!(resolve_context_window("kimi-k3.1-pro"), 1_048_576);
        assert_eq!(resolve_context_window("kimi-k3"), 1_048_576);
        assert_eq!(resolve_context_window("gpt-5.4-mini"), 400_000);
        assert_eq!(resolve_context_window("gpt-5.6"), 1_050_000);
        assert_eq!(resolve_context_window("o1-mini"), 128_000);
        assert_eq!(resolve_context_window("step-5"), 1_000_000);
        assert_eq!(resolve_context_window("step-3.7-flash"), 262_144);
        assert_eq!(resolve_context_window("doubao-seed-evolving"), 1_048_576);
        assert_eq!(resolve_context_window("doubao-seed-2-1-pro"), 262_144);
        assert_eq!(resolve_context_window("hy4-flash"), 1_000_000);
        assert_eq!(resolve_context_window("hy3"), 262_144);
        assert_eq!(resolve_context_window("ernie-5.5-flash-preview"), 1_000_000);
        assert_eq!(resolve_context_window("ernie-light-dt-1.0"), 1_000_000);
        assert_eq!(resolve_context_window("spark-x2.6"), 1_000_000);
        assert_eq!(resolve_context_window("spark-x2.6-preview"), 262_144);
        assert_eq!(resolve_context_window("mistral-large-4"), 1_000_000);
        assert_eq!(resolve_context_window("command-a-plus"), 131_072);
        assert_eq!(resolve_context_window("muse-spark-open"), 1_048_576);
        assert_eq!(resolve_context_window("gemma-4-e2b"), 131_072);
        assert_eq!(resolve_context_window("gemma-4-26b-a4b"), 262_144);
        assert_eq!(resolve_context_window("mimo-v2.6-flash"), 1_000_000);
        assert_eq!(resolve_context_window("sensenova-loop-9b"), 524_288);
        assert_eq!(resolve_context_window("nova-2"), 1_000_000);
        assert_eq!(resolve_context_window("claude-opus-4-6"), 1_000_000);
        assert_eq!(resolve_context_window("grok-4.7"), 500_000);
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
