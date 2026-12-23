//! A scripted, in-memory [`AcpPeer`] for offline tests.
//!
//! Tests queue the session ids and prompt steps they want and then assert on the [`Call`] log.
//! Nothing here talks to a process, a network or a model.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agentscope_durable::{DurableError, Result};
use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot, watch};

use crate::checkpoint::InteractionKind;
use crate::transport::{
    AcpPeer, AgentCapabilities, ClientInit, InteractionRequest, PeerEvent, PromptHandle,
    PromptResult,
};

/// One call the adapter or executor made on the peer, in order.
#[derive(Debug, Clone, PartialEq)]
pub enum Call {
    Initialize(ClientInit),
    NewSession {
        cwd: Option<String>,
    },
    LoadSession {
        session_id: String,
        cwd: Option<String>,
    },
    Prompt {
        session_id: String,
        blocks: Vec<Value>,
        meta: Value,
    },
    Cancel {
        session_id: String,
    },
    Respond {
        request_id: String,
        response: Value,
    },
    SetMode {
        session_id: String,
        mode_id: String,
    },
    SetConfigOption {
        session_id: String,
        config_id: String,
        value: String,
    },
    Fork {
        session_id: String,
    },
    Rewind {
        session_id: String,
        turn_id: String,
    },
    Close,
}

/// One step of a scripted prompt.
#[derive(Debug, Clone)]
pub enum PromptStep {
    /// Emit a raw `session/update` payload.
    Update(Value),
    /// Ask for permission and wait until [`AcpPeer::respond`] answers.
    Permission {
        tool_call_id: String,
        options: Vec<Value>,
    },
    /// Ask the client to fill a form and wait until [`AcpPeer::respond`] answers.
    Elicitation { schema: Value },
    /// Sleep before the next step.
    Delay(Duration),
    /// Report a client-side effect the peer handled on its own.
    ClientEffect { kind: String, data: Value },
    /// Wait until [`AcpPeer::cancel`] is called, then continue with the next steps.
    AwaitCancel,
    /// Never finish on its own: waits until the peer is closed.
    Hang,
    /// Finish the prompt with this stop reason and optional raw usage object.
    Finish {
        stop_reason: String,
        usage: Option<Value>,
    },
    /// Fail the prompt as a transport error (the outcome is unknown).
    Fail(String),
}

impl PromptStep {
    /// An `agent_message_chunk` text update.
    pub fn text(chunk: &str) -> Self {
        Self::Update(json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": chunk }
        }))
    }

    /// A plain `end_turn` ending.
    pub fn finish() -> Self {
        Self::Finish {
            stop_reason: "end_turn".to_string(),
            usage: None,
        }
    }

    /// An ending with another stop reason.
    pub fn finish_with(stop_reason: &str) -> Self {
        Self::Finish {
            stop_reason: stop_reason.to_string(),
            usage: None,
        }
    }

    /// An ending carrying a raw usage object.
    pub fn finish_with_usage(stop_reason: &str, usage: Value) -> Self {
        Self::Finish {
            stop_reason: stop_reason.to_string(),
            usage: Some(usage),
        }
    }

    /// A permission request with options.
    pub fn permission(tool_call_id: &str, options: Vec<Value>) -> Self {
        Self::Permission {
            tool_call_id: tool_call_id.to_string(),
            options,
        }
    }
}

#[derive(Debug)]
struct State {
    capabilities: AgentCapabilities,
    session_ids: VecDeque<String>,
    initialize_errors: VecDeque<String>,
    new_session_errors: VecDeque<String>,
    load_session_errors: VecDeque<String>,
    prompt_scripts: VecDeque<Vec<PromptStep>>,
    calls: Vec<Call>,
    pending: HashMap<String, oneshot::Sender<Value>>,
    responses: Vec<(String, Value)>,
    next_request: u64,
    next_session: u64,
}

impl State {
    fn new() -> Self {
        Self {
            capabilities: AgentCapabilities {
                load_session: true,
                ..AgentCapabilities::default()
            },
            session_ids: VecDeque::new(),
            initialize_errors: VecDeque::new(),
            new_session_errors: VecDeque::new(),
            load_session_errors: VecDeque::new(),
            prompt_scripts: VecDeque::new(),
            calls: Vec::new(),
            pending: HashMap::new(),
            responses: Vec::new(),
            next_request: 0,
            next_session: 0,
        }
    }
}

struct Inner {
    state: Mutex<State>,
    /// `true` once [`AcpPeer::close`] was called.
    stop: watch::Sender<bool>,
    /// `true` once [`AcpPeer::cancel`] was called for the running prompt.
    cancel: watch::Sender<bool>,
}

/// A peer whose answers come from the script a test queued.
pub struct ScriptedPeer {
    inner: Arc<Inner>,
}

impl Default for ScriptedPeer {
    fn default() -> Self {
        Self::new()
    }
}

impl ScriptedPeer {
    /// A peer that advertises `loadSession: true` and answers with generated ids.
    pub fn new() -> Self {
        let (stop, _) = watch::channel(false);
        let (cancel, _) = watch::channel(false);
        Self {
            inner: Arc::new(Inner {
                state: Mutex::new(State::new()),
                stop,
                cancel,
            }),
        }
    }

    /// Sets what `initialize` answers with.
    pub fn with_capabilities(self, capabilities: AgentCapabilities) -> Self {
        self.lock().capabilities = capabilities;
        self
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Makes the next `initialize` answer with this error.
    pub fn fail_initialize(&self, message: impl Into<String>) {
        self.lock().initialize_errors.push_back(message.into());
    }

    /// Queues the id the next `session/new` answers with.
    pub fn push_session_id(&self, id: impl Into<String>) {
        self.lock().session_ids.push_back(id.into());
    }

    /// Makes the next `session/new` answer with this error.
    pub fn fail_new_session(&self, message: impl Into<String>) {
        self.lock().new_session_errors.push_back(message.into());
    }

    /// Makes the next `session/load` answer with this error.
    pub fn fail_load_session(&self, message: impl Into<String>) {
        self.lock().load_session_errors.push_back(message.into());
    }

    /// Queues one prompt script (an empty script ends with `end_turn`).
    pub fn push_prompt(&self, steps: Vec<PromptStep>) {
        self.lock().prompt_scripts.push_back(steps);
    }

    /// Every call, in order.
    pub fn calls(&self) -> Vec<Call> {
        self.lock().calls.clone()
    }

    /// Every interaction answer, in order.
    pub fn responses(&self) -> Vec<(String, Value)> {
        self.lock().responses.clone()
    }

    /// How many `session/prompt` requests were started.
    pub fn prompt_count(&self) -> usize {
        self.lock()
            .calls
            .iter()
            .filter(|call| matches!(call, Call::Prompt { .. }))
            .count()
    }

    /// How many `session/cancel` notifications were sent.
    pub fn cancel_count(&self) -> usize {
        self.lock()
            .calls
            .iter()
            .filter(|call| matches!(call, Call::Cancel { .. }))
            .count()
    }

    /// Whether `close` was called.
    pub fn is_closed(&self) -> bool {
        *self.inner.stop.borrow()
    }

    fn record(&self, call: Call) {
        self.lock().calls.push(call);
    }
}

async fn wait_stop(inner: &Inner) {
    let mut receiver = inner.stop.subscribe();
    let _ = receiver.wait_for(|stopped| *stopped).await;
}

async fn wait_cancel(inner: &Inner) {
    let mut receiver = inner.cancel.subscribe();
    let _ = receiver.wait_for(|cancelled| *cancelled).await;
}

#[async_trait]
impl AcpPeer for ScriptedPeer {
    async fn initialize(&self, client: ClientInit) -> Result<AgentCapabilities> {
        self.record(Call::Initialize(client));
        let mut state = self.lock();
        if let Some(error) = state.initialize_errors.pop_front() {
            return Err(DurableError::invalid(error));
        }
        Ok(state.capabilities.clone())
    }

    async fn new_session(&self, cwd: Option<&str>) -> Result<String> {
        self.record(Call::NewSession {
            cwd: cwd.map(str::to_string),
        });
        let mut state = self.lock();
        if let Some(error) = state.new_session_errors.pop_front() {
            return Err(DurableError::invalid(error));
        }
        if let Some(id) = state.session_ids.pop_front() {
            return Ok(id);
        }
        state.next_session += 1;
        Ok(format!("ses-{}", state.next_session))
    }

    async fn load_session(&self, session_id: &str, cwd: Option<&str>) -> Result<()> {
        self.record(Call::LoadSession {
            session_id: session_id.to_string(),
            cwd: cwd.map(str::to_string),
        });
        let mut state = self.lock();
        if let Some(error) = state.load_session_errors.pop_front() {
            return Err(DurableError::invalid(error));
        }
        Ok(())
    }

    async fn prompt(
        &self,
        session_id: &str,
        blocks: Vec<Value>,
        meta: Value,
    ) -> Result<PromptHandle> {
        self.record(Call::Prompt {
            session_id: session_id.to_string(),
            blocks,
            meta,
        });
        let _ = self.inner.stop.send_replace(false);
        let _ = self.inner.cancel.send_replace(false);
        let steps = self.lock().prompt_scripts.pop_front().unwrap_or_default();
        let (events_tx, events) = mpsc::unbounded_channel();
        let (result_tx, result) = oneshot::channel();
        let inner = Arc::clone(&self.inner);
        tokio::spawn(async move {
            let outcome = play(&inner, steps, events_tx).await;
            let _ = result_tx.send(outcome);
        });
        Ok(PromptHandle { events, result })
    }

    async fn cancel(&self, session_id: &str) -> Result<()> {
        self.record(Call::Cancel {
            session_id: session_id.to_string(),
        });
        let _ = self.inner.cancel.send_replace(true);
        Ok(())
    }

    async fn respond(&self, request_id: &str, response: Value) -> Result<()> {
        self.record(Call::Respond {
            request_id: request_id.to_string(),
            response: response.clone(),
        });
        let mut state = self.lock();
        let Some(sender) = state.pending.remove(request_id) else {
            return Err(DurableError::not_found(format!(
                "no pending ACP interaction `{request_id}`"
            )));
        };
        state
            .responses
            .push((request_id.to_string(), response.clone()));
        let _ = sender.send(response);
        Ok(())
    }

    async fn set_mode(&self, session_id: &str, mode_id: &str) -> Result<()> {
        self.record(Call::SetMode {
            session_id: session_id.to_string(),
            mode_id: mode_id.to_string(),
        });
        Ok(())
    }

    async fn set_config_option(
        &self,
        session_id: &str,
        config_id: &str,
        value: &str,
    ) -> Result<()> {
        self.record(Call::SetConfigOption {
            session_id: session_id.to_string(),
            config_id: config_id.to_string(),
            value: value.to_string(),
        });
        Ok(())
    }

    async fn fork_session(&self, session_id: &str, _cwd: Option<&str>) -> Result<String> {
        self.record(Call::Fork {
            session_id: session_id.to_string(),
        });
        Ok(format!("{session_id}-fork"))
    }

    async fn rewind_session(&self, session_id: &str, turn_id: &str) -> Result<()> {
        self.record(Call::Rewind {
            session_id: session_id.to_string(),
            turn_id: turn_id.to_string(),
        });
        Ok(())
    }

    async fn close(&self) -> Result<()> {
        self.record(Call::Close);
        let _ = self.inner.stop.send_replace(true);
        self.lock().pending.clear();
        Ok(())
    }
}

async fn play(
    inner: &Inner,
    steps: Vec<PromptStep>,
    events: mpsc::UnboundedSender<PeerEvent>,
) -> Result<PromptResult> {
    for step in steps {
        if *inner.stop.borrow() {
            return Err(DurableError::unavailable("ACP peer closed"));
        }
        match step {
            PromptStep::Update(update) => {
                let _ = events.send(PeerEvent::Update(update));
            }
            PromptStep::ClientEffect { kind, data } => {
                let _ = events.send(PeerEvent::ClientEffect { kind, data });
            }
            PromptStep::Delay(duration) => {
                tokio::select! {
                    _ = tokio::time::sleep(duration) => {}
                    _ = wait_stop(inner) => {
                        return Err(DurableError::unavailable("ACP peer closed"));
                    }
                }
            }
            PromptStep::Permission {
                tool_call_id,
                options,
            } => {
                let (request_id, receiver) = register(inner);
                let payload = json!({
                    "toolCall": { "toolCallId": tool_call_id },
                    "options": options,
                });
                let request = InteractionRequest {
                    request_id: request_id.clone(),
                    kind: InteractionKind::Permission,
                    payload,
                    tool_call_id: Some(tool_call_id.clone()),
                    options,
                };
                let _ = events.send(PeerEvent::Interaction(request));
                let answer = answer(inner, &request_id, receiver).await?;
                let _ = answer;
            }
            PromptStep::Elicitation { schema } => {
                let (request_id, receiver) = register(inner);
                let payload = json!({
                    "message": "input requested",
                    "requestedSchema": schema,
                });
                let request = InteractionRequest {
                    request_id: request_id.clone(),
                    kind: InteractionKind::Elicitation,
                    payload,
                    tool_call_id: None,
                    options: Vec::new(),
                };
                let _ = events.send(PeerEvent::Interaction(request));
                let _ = answer(inner, &request_id, receiver).await?;
            }
            PromptStep::AwaitCancel => {
                tokio::select! {
                    _ = wait_cancel(inner) => {}
                    _ = wait_stop(inner) => {
                        return Err(DurableError::unavailable("ACP peer closed"));
                    }
                }
            }
            PromptStep::Hang => {
                wait_stop(inner).await;
                return Err(DurableError::unavailable("ACP peer closed"));
            }
            PromptStep::Finish { stop_reason, usage } => {
                return Ok(PromptResult { stop_reason, usage });
            }
            PromptStep::Fail(message) => {
                return Err(DurableError::unavailable(message));
            }
        }
    }
    Ok(PromptResult {
        stop_reason: "end_turn".to_string(),
        usage: None,
    })
}

fn register(inner: &Inner) -> (String, oneshot::Receiver<Value>) {
    let mut state = inner
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state.next_request += 1;
    let request_id = format!("req-{}", state.next_request);
    let (sender, receiver) = oneshot::channel();
    state.pending.insert(request_id.clone(), sender);
    (request_id, receiver)
}

async fn answer(
    inner: &Inner,
    request_id: &str,
    receiver: oneshot::Receiver<Value>,
) -> Result<Value> {
    tokio::select! {
        answer = receiver => answer.map_err(|_| {
            DurableError::unavailable("ACP peer closed before the interaction was answered")
        }),
        _ = wait_stop(inner) => {
            let mut state = inner
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.pending.remove(request_id);
            Err(DurableError::unavailable("ACP peer closed"))
        }
    }
}
