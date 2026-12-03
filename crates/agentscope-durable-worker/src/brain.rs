//! Who decides what happens next, and nothing else.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use agentscope_durable::types::{ExecutionRequest, ThreadKey, ToolCall};
use agentscope_durable::{DurableError, Result};
use async_trait::async_trait;
use serde_json::Value;

use crate::intent::Intent;

/// Everything a decision may read: durable facts as of the tick that just ran.
///
/// Deliberately a snapshot of values rather than a handle to the runtime. A brain that could
/// reach the runtime could execute, and then "the brain only decides" would be a convention
/// instead of a boundary.
///
/// Deliberately narrow, too: a decision needs the thread it is about and the turn it is made
/// against, and nothing else. The turn is named by id instead of being handed over whole, so a
/// brain cannot grow a dependency on facts a decision does not decide — a turn's ending, its
/// output, its recovery budget. Those are what the step writes and the host reads.
#[derive(Debug, Clone, Copy)]
pub struct BrainView<'a> {
    /// The thread the step is about.
    pub thread: &'a ThreadKey,
    /// The turn the tick just advanced, by id; `None` when the thread has no active turn.
    pub turn_id: Option<&'a str>,
}

impl BrainView<'_> {
    /// Builds the durable request for `call` inside the turn this view is about.
    ///
    /// Every brain goes through here, so the execution identity of a call has one derivation
    /// ([`ToolCall::execution_id`]) and two brains can never disagree about what "the same
    /// effect" is.
    pub fn request(&self, call: ToolCall) -> Result<ExecutionRequest> {
        let turn_id = self.turn_id.ok_or_else(|| {
            DurableError::unavailable("the thread has no active turn to plan against")
        })?;
        ExecutionRequest::new(
            call.execution_id(turn_id),
            self.thread.clone(),
            turn_id.to_string(),
            call,
        )
    }
}

/// Decides the next unit of work. Produces intent only: no tool, no model call of its own.
#[async_trait]
pub trait Brain: Send + Sync {
    /// Exactly one decision per step.
    async fn think(&self, view: &BrainView<'_>) -> Result<Intent>;
}

/// A scripted decision for tests and for a host that has no model wired yet.
///
/// `Act` carries a [`ToolCall`] instead of a ready-made [`ExecutionRequest`] because the durable
/// identity needs the turn id, which only exists once a turn does.
#[derive(Debug, Clone, PartialEq)]
pub enum StubReply {
    Act(ToolCall),
    Wait(String),
    Done(Value),
}

impl StubReply {
    pub fn act(
        call_id: impl Into<String>,
        name: impl Into<String>,
        arguments: Value,
    ) -> Result<Self> {
        Ok(Self::Act(ToolCall::new(call_id, "stub", name, arguments)?))
    }

    pub fn wait(key: impl Into<String>) -> Self {
        Self::Wait(key.into())
    }

    pub fn done(output: Value) -> Self {
        Self::Done(output)
    }
}

/// A brain that answers from a fixed script and counts how often it was asked.
///
/// The counter is the point of the stub: "one tick per step" and "one decision per step" are
/// assertions about how often this is called, not about how the runtime feels.
pub struct StubBrain {
    script: Mutex<VecDeque<StubReply>>,
    thinks: AtomicUsize,
    fallback: StubReply,
}

impl StubBrain {
    pub fn new(script: impl IntoIterator<Item = StubReply>) -> Self {
        Self {
            script: Mutex::new(script.into_iter().collect()),
            thinks: AtomicUsize::new(0),
            fallback: StubReply::Done(Value::Null),
        }
    }

    /// The answer once the script is exhausted; `Done(null)` by default.
    pub fn with_fallback(mut self, fallback: StubReply) -> Self {
        self.fallback = fallback;
        self
    }

    /// How many times [`Brain::think`] was called.
    pub fn thinks(&self) -> usize {
        self.thinks.load(Ordering::SeqCst)
    }

    pub fn remaining(&self) -> usize {
        self.script.lock().expect("script").len()
    }
}

#[async_trait]
impl Brain for StubBrain {
    async fn think(&self, view: &BrainView<'_>) -> Result<Intent> {
        self.thinks.fetch_add(1, Ordering::SeqCst);
        let reply = self
            .script
            .lock()
            .expect("script")
            .pop_front()
            .unwrap_or_else(|| self.fallback.clone());
        match reply {
            StubReply::Act(call) => Ok(Intent::Act(view.request(call)?)),
            StubReply::Wait(key) => Ok(Intent::wait(key)),
            StubReply::Done(output) => Ok(Intent::done(output)),
        }
    }
}

#[cfg(test)]
mod tests {
    use agentscope_durable::types::SessionKey;
    use serde_json::json;

    use super::*;

    fn thread() -> ThreadKey {
        ThreadKey::new(SessionKey::new("ns", "s1").expect("session key"), "main").expect("thread")
    }

    fn call() -> ToolCall {
        ToolCall::new("c1", "stub", "write_file", json!({ "path": "a.md" })).expect("tool call")
    }

    #[test]
    fn a_view_derives_the_effect_identity_from_the_turn_and_the_call() {
        let thread = thread();
        let view = BrainView {
            thread: &thread,
            turn_id: Some("turn_1"),
        };
        let request = view.request(call()).expect("request");
        assert_eq!(request.execution_id, "turn_1:c1");
        assert_eq!(request.thread, thread);
        assert_eq!(request.turn_id, "turn_1");
    }

    #[test]
    fn a_view_without_a_turn_cannot_name_an_effect() {
        let thread = thread();
        let view = BrainView {
            thread: &thread,
            turn_id: None,
        };
        let error = view
            .request(call())
            .expect_err("a decision needs a live turn");
        assert!(error.message().contains("no active turn"));
    }
}
