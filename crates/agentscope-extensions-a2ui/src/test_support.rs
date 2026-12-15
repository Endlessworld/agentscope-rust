//! Shared test-only helpers: scripted / stalling fake models and tool-call argument builders.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Duration;

use futures::stream::BoxStream;
use serde_json::{Map, Value};

use agentscope_core::message::{ContentBlock, JsonMap, Msg, TextBlock, ToolUseBlock};
use agentscope_core::model::{ChatResponse, GenerateOptions, Model, ToolSchema};
use agentscope_core::tool::ToolExecutionContext;
use agentscope_core::Result;

/// A model that replays a fixed script of content blocks, one script entry per model call, and
/// records every request it receives. Exhausted scripts fall back to a plain `"done"` reply.
pub(crate) struct ScriptedModel {
    name: &'static str,
    steps: Mutex<VecDeque<Vec<ContentBlock>>>,
    seen: Mutex<Vec<Vec<Msg>>>,
    seen_tools: Mutex<Vec<Vec<String>>>,
}

impl ScriptedModel {
    pub(crate) fn new(steps: Vec<Vec<ContentBlock>>) -> Self {
        Self::named("scripted-model", steps)
    }

    pub(crate) fn named(name: &'static str, steps: Vec<Vec<ContentBlock>>) -> Self {
        Self {
            name,
            steps: Mutex::new(steps.into()),
            seen: Mutex::new(Vec::new()),
            seen_tools: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn text(text: &str) -> Vec<ContentBlock> {
        vec![ContentBlock::Text(TextBlock::new(text))]
    }

    pub(crate) fn tool_call(id: &str, name: &str, input: Value) -> Vec<ContentBlock> {
        let input: Map<String, Value> = input.as_object().cloned().unwrap_or_default();
        vec![ContentBlock::ToolUse(ToolUseBlock::new(id, name, input))]
    }

    /// Every request's message list, in call order.
    pub(crate) fn seen(&self) -> Vec<Vec<Msg>> {
        self.seen
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Every request's tool names, in call order.
    pub(crate) fn seen_tools(&self) -> Vec<Vec<String>> {
        self.seen_tools
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl Model for ScriptedModel {
    fn stream(
        &self,
        messages: Vec<Msg>,
        tools: Vec<ToolSchema>,
        _options: GenerateOptions,
    ) -> BoxStream<'_, Result<ChatResponse>> {
        self.seen
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(messages);
        self.seen_tools
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(tools.into_iter().map(|tool| tool.name).collect());
        let content = self
            .steps
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pop_front()
            .unwrap_or_else(|| Self::text("done"));
        Box::pin(futures::stream::once(async move {
            Ok(ChatResponse::builder().content(content).build())
        }))
    }

    fn model_name(&self) -> &str {
        self.name
    }
}

/// A model whose only reply stalls for `delay` before answering — used to exercise the render
/// timeout.
pub(crate) struct StallingModel {
    pub(crate) delay: Duration,
}

impl Model for StallingModel {
    fn stream(
        &self,
        _messages: Vec<Msg>,
        _tools: Vec<ToolSchema>,
        _options: GenerateOptions,
    ) -> BoxStream<'_, Result<ChatResponse>> {
        let delay = self.delay;
        Box::pin(futures::stream::once(async move {
            tokio::time::sleep(delay).await;
            Ok(ChatResponse::builder()
                .content(vec![ContentBlock::Text(TextBlock::new("done"))])
                .build())
        }))
    }

    fn model_name(&self) -> &str {
        "stalling-model"
    }
}

/// Converts a JSON object into the `JsonMap` tool arguments expect.
pub(crate) fn args(value: Value) -> JsonMap {
    value.as_object().cloned().unwrap_or_default()
}

/// The tool execution context of a call scoped to `session_id` / `user_id`, matching what
/// [`agentscope_core::agent::ReactAgent`] hands to a tool (`sessionId` / `userId` in the runtime
/// JSON map).
pub(crate) fn tool_context(session_id: &str, user_id: Option<&str>) -> ToolExecutionContext {
    let mut runtime = JsonMap::new();
    runtime.insert(
        "sessionId".to_string(),
        Value::String(session_id.to_string()),
    );
    if let Some(user) = user_id {
        runtime.insert("userId".to_string(), Value::String(user.to_string()));
    }
    ToolExecutionContext {
        runtime,
        ..ToolExecutionContext::default()
    }
}
