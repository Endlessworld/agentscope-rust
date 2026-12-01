//! Remembers context windows learned from provider overflow errors.
//!
//! Mirrors `io.agentscope.harness.agent.context.LearnedContextWindows`. Models whose window is
//! unknown (`Model::context_window_size` returns 0) fall back to a conservative budget. When
//! such a model overflows anyway, the provider error usually states the real limit; recording it
//! feeds the smaller window back to the compaction and input budgets, so the same model does not
//! keep overflowing.
//!
//! A declared window always wins: learning only applies while the model reports 0. Repeated
//! overflows keep the smaller parsed value, and at most [MAX_ENTRIES] models are remembered,
//! evicting the oldest one.

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};

use agentscope_core::agent::RuntimeContext;
use agentscope_core::middleware::{EventStream, ExtensionPoint, Middleware, ModelCallInput, Next};
use agentscope_core::model::Model;
use futures::StreamExt;
use regex::Regex;
use tracing::{debug, warn};

/// Upper bound on remembered models, so a long-lived agent cannot grow without limit.
pub const MAX_ENTRIES: usize = 64;

/// Below this, a number is a sub-limit (max tokens, article counts), not a window.
const MIN_PLAUSIBLE_TOKENS: usize = 1_024;

/// The process-wide store every context budget reads.
static GLOBAL: OnceLock<LearnedContextWindows> = OnceLock::new();

struct Learned {
    entries: HashMap<String, usize>,
    order: VecDeque<String>,
}

/// Remembers context windows learned from provider overflow errors.
pub struct LearnedContextWindows {
    learned: Mutex<Learned>,
}

impl Default for LearnedContextWindows {
    fn default() -> Self {
        Self::new()
    }
}

impl LearnedContextWindows {
    pub fn new() -> Self {
        Self {
            learned: Mutex::new(Learned {
                entries: HashMap::new(),
                order: VecDeque::new(),
            }),
        }
    }

    /// The store shared by every context builder in the process.
    pub fn global() -> &'static Self {
        GLOBAL.get_or_init(Self::new)
    }

    /// The window the model declares, else the one learned from an earlier overflow, else 0.
    pub fn effective_window(&self, model: &dyn Model) -> usize {
        let declared = model.context_window_size();
        if declared > 0 {
            return declared;
        }
        let key = key_of(model.model_name());
        self.learned
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&key)
    }

    /// Remembers a window stated by a provider overflow error.
    ///
    /// Ignored when the model already declares a window or the message carries no plausible
    /// number.
    pub fn record_overflow(&self, model: &dyn Model, message: &str) {
        if model.context_window_size() > 0 {
            return;
        }
        let name = model.model_name();
        if name.trim().is_empty() {
            return;
        }
        let window = parse_window(message);
        if window == 0 {
            warn!(
                model = name,
                "context overflow but the provider error states no token window; keeping the fallback budget"
            );
            return;
        }
        let key = key_of(name);
        let mut learned = self
            .learned
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let known = learned.get(&key);
        let next = if known > 0 { known.min(window) } else { window };
        if known == next {
            return;
        }
        learned.insert(key, next);
        debug!(
            model = name,
            window = next,
            "learned the provider context window from an overflow error"
        );
    }

    /// The remembered window for a model name, 0 when absent.
    pub fn remembered(&self, model_name: &str) -> usize {
        self.learned
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&key_of(model_name))
    }

    /// Drops everything learned.
    pub fn clear(&self) {
        let mut learned = self
            .learned
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        learned.entries.clear();
        learned.order.clear();
    }
}

impl Learned {
    /// The remembered window.
    ///
    /// Reading never reorders the eviction order: [`LearnedContextWindows::effective_window`]
    /// sits on the per-request budget path, and turning every read into a write made one global
    /// mutex a contention point. Eviction is therefore oldest-first.
    fn get(&self, key: &str) -> usize {
        self.entries.get(key).copied().unwrap_or(0)
    }

    fn insert(&mut self, key: String, value: usize) {
        self.touch(&key);
        self.entries.insert(key, value);
        while self.entries.len() > MAX_ENTRIES {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
        }
    }

    fn touch(&mut self, key: &str) {
        if let Some(position) = self.order.iter().position(|seen| seen == key) {
            self.order.remove(position);
        }
        self.order.push_back(key.to_string());
    }
}

fn key_of(model_name: &str) -> String {
    model_name.trim().to_ascii_lowercase()
}

/// Patterns that name a context window explicitly; safe to apply to any message.
fn window_patterns() -> &'static [Regex] {
    static PATTERNS: OnceLock<Vec<Regex>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        [
            r">\s*([\d,_]+)",
            r"maximum context (?:length|window|size)[^\d]{0,12}([\d,_]+)",
            r"maximum (?:number of )?tokens? (?:allowed|per (?:request|prompt|call))[^\d]{0,24}([\d,_]+)",
            r"context (?:window|length|limit)[^\d]{0,12}([\d,_]+)",
            r"([\d,_]+)\s*tokens?\s*(?:maximum|allowed|limit)",
            r"\[\s*\d+\s*,\s*([\d,_]+)\s*\]",
            r"exceeds[^\d\n]{0,40}([\d,_]+)",
        ]
        .into_iter()
        .filter_map(|pattern| Regex::new(pattern).ok())
        .collect()
    })
}

/// Patterns that only say "max/limit/allowed … tokens".
///
/// A provider error can use the same shape for an output or per-request cap (4096, 8192), so
/// these are applied only to a message that already talks about a context overflow: learning
/// an output cap as the window would shrink the budget to a fraction of the real one.
fn loose_patterns() -> &'static [Regex] {
    static PATTERNS: OnceLock<Vec<Regex>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        [r"(?:max(?:imum)?|limit|allowed)[^\d\n]{0,32}([\d,_]+)\s*tokens?"]
            .into_iter()
            .filter_map(|pattern| Regex::new(pattern).ok())
            .collect()
    })
}

/// Words that make a "max N tokens" message a context-overflow message.
const OVERFLOW_HINTS: [&str; 5] = ["context", "prompt", "input", "window", "exceed"];

/// Parses a token window out of a provider message, or returns 0.
pub fn parse_window(message: &str) -> usize {
    if message.trim().is_empty() {
        return 0;
    }
    if let Some(window) = first_window(window_patterns(), message) {
        return window;
    }
    let lower = message.to_ascii_lowercase();
    if OVERFLOW_HINTS.iter().any(|hint| lower.contains(hint)) {
        if let Some(window) = first_window(loose_patterns(), message) {
            return window;
        }
    }
    0
}

fn first_window(patterns: &[Regex], message: &str) -> Option<usize> {
    for pattern in patterns {
        for captures in pattern.captures_iter(message) {
            let value = captures
                .get(1)
                .map(|group| to_tokens(group.as_str()))
                .unwrap_or(0);
            if value >= MIN_PLAUSIBLE_TOKENS {
                return Some(value);
            }
        }
    }
    None
}

fn to_tokens(raw: &str) -> usize {
    let digits: String = raw
        .chars()
        .filter(|character| character.is_ascii_digit())
        .collect();
    digits.parse::<usize>().unwrap_or(0)
}

/// Learns a model's real window from the errors its calls return.
pub struct LearnedWindowMiddleware;

impl Middleware for LearnedWindowMiddleware {
    fn active_points(&self) -> Vec<ExtensionPoint> {
        vec![ExtensionPoint::OnModelCall]
    }

    fn on_model_call(
        &self,
        _ctx: &RuntimeContext,
        input: ModelCallInput,
        next: Next<ModelCallInput>,
    ) -> EventStream {
        let model = std::sync::Arc::clone(&input.model);
        next(input)
            .inspect(move |item| {
                if let Err(error) = item {
                    LearnedContextWindows::global()
                        .record_overflow(model.as_ref(), &error.to_string());
                }
            })
            .boxed()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use agentscope_core::message::Msg;
    use agentscope_core::model::{ChatResponse, GenerateOptions, ToolSchema};
    use futures::stream::BoxStream;

    use super::*;

    struct TestModel {
        name: String,
        window: usize,
    }

    impl Model for TestModel {
        fn stream(
            &self,
            _messages: Vec<Msg>,
            _tools: Vec<ToolSchema>,
            _options: GenerateOptions,
        ) -> BoxStream<'_, agentscope_core::error::Result<ChatResponse>> {
            Box::pin(futures::stream::empty())
        }

        fn model_name(&self) -> &str {
            &self.name
        }

        fn context_window_size(&self) -> usize {
            self.window
        }
    }

    fn model(name: &str, window: usize) -> TestModel {
        TestModel {
            name: name.to_string(),
            window,
        }
    }

    #[test]
    fn parses_the_shapes_providers_use() {
        assert_eq!(
            parse_window("prompt is too long: 210000 tokens > 200000 maximum"),
            200_000
        );
        assert_eq!(
            parse_window("This model's maximum context length is 128000 tokens."),
            128_000
        );
        assert_eq!(
            parse_window("maximum number of tokens allowed (1048576)"),
            1_048_576
        );
        assert_eq!(
            parse_window("Range of input length should be [1, 131072]"),
            131_072
        );
        assert_eq!(
            parse_window("input length 200000 exceeds max input length 131072"),
            131_072
        );
        assert_eq!(parse_window("max_tokens must be <= 4096"), 0);
        assert_eq!(parse_window("nothing here"), 0);
    }

    #[test]
    fn an_output_token_cap_is_not_learned_as_a_window() {
        // The same shape a provider uses for the window, but said about an output cap: without
        // context wording it must not become the budget.
        assert_eq!(parse_window("maximum 8192 tokens"), 0);
        assert_eq!(parse_window("allowed 4096 tokens"), 0);
        assert_eq!(parse_window("context overflow: maximum 8192 tokens"), 8192);
    }

    #[test]
    fn a_declared_window_wins_and_learning_is_ignored() {
        let store = LearnedContextWindows::new();
        let declared = model("declared", 100_000);
        store.record_overflow(&declared, "maximum context length is 8000 tokens");
        assert_eq!(store.effective_window(&declared), 100_000);
        assert_eq!(store.remembered("declared"), 0);
    }

    #[test]
    fn learning_keeps_the_smallest_window_and_lowercases_the_name() {
        let store = LearnedContextWindows::new();
        let unknown = model("Mystery-Model", 0);
        assert_eq!(store.effective_window(&unknown), 0);
        store.record_overflow(&unknown, "maximum context length is 128000 tokens");
        assert_eq!(store.effective_window(&unknown), 128_000);
        store.record_overflow(&unknown, "maximum context length is 200000 tokens");
        assert_eq!(
            store.effective_window(&unknown),
            128_000,
            "repeated overflows keep the smaller value"
        );
        store.record_overflow(&unknown, "context window: 32768");
        assert_eq!(store.effective_window(&unknown), 32_768);
        assert_eq!(store.remembered("mystery-model"), 32_768);
    }

    #[test]
    fn an_unparseable_overflow_changes_nothing() {
        let store = LearnedContextWindows::new();
        let unknown = model("unknown", 0);
        store.record_overflow(&unknown, "the pool is empty");
        assert_eq!(store.effective_window(&unknown), 0);
    }

    #[test]
    fn remembered_models_are_bounded() {
        let store = LearnedContextWindows::new();
        for index in 0..MAX_ENTRIES + 2 {
            let probe = model(&format!("model-{index}"), 0);
            store.record_overflow(&probe, "maximum context length is 64000 tokens");
        }
        assert_eq!(
            store.remembered("model-0"),
            0,
            "the oldest entry is evicted"
        );
        assert_eq!(
            store.remembered(&format!("model-{}", MAX_ENTRIES + 1)),
            64_000
        );
    }

    #[tokio::test]
    async fn the_middleware_learns_from_a_failed_call() {
        let name = "middleware-probe";
        let store = LearnedContextWindows::global();
        let unknown = model(name, 0);
        let input = ModelCallInput::new(
            Vec::new(),
            Vec::new(),
            GenerateOptions::default(),
            Arc::new(model(name, 0)),
        );
        let next: Next<ModelCallInput> = Box::new(|_| {
            futures::stream::once(async {
                Err(agentscope_core::error::Error::Model(
                    "maximum context length is 64000 tokens".to_string(),
                ))
            })
            .boxed()
        });
        let stream = LearnedWindowMiddleware.on_model_call(&RuntimeContext::new(), input, next);
        let items: Vec<_> = stream.collect().await;
        assert_eq!(items.len(), 1);
        assert!(items[0].is_err(), "the error is forwarded unchanged");
        assert_eq!(store.effective_window(&unknown), 64_000);
        store.clear();
    }
}
