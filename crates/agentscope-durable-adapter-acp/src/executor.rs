//! The effect-level adapter: one durable tool call is one ACP `session/prompt`.

use std::sync::Arc;
use std::time::Duration;

use agentscope_durable::executor::{Executor, ExecutorCapabilities};
use agentscope_durable::preview::{emit_preview, Preview, PreviewSink};
use agentscope_durable::{
    DurableError, ErrorCode, ExecutionRequest, ExecutionResult, ExecutionState, Result,
};
use async_trait::async_trait;
use serde_json::{json, Value};

use crate::adapter::default_peer_factory;
use crate::config::{
    AcpAgentProfile, FsPolicy, PermissionPolicy, TerminalPolicy, DEFAULT_INITIALIZE_TIMEOUT,
    DEFAULT_TOOL_NAME,
};
use crate::input::{
    accumulate_message, outcome_for_stop_reason, parse_prompt_input, prompt_output, Outcome,
};
use crate::transport::{
    auto_interaction_response, cancel_response, AcpPeer, ClientInit, PeerEvent, PeerFactory,
};

struct CallArgs {
    blocks: Vec<Value>,
    session_id: Option<String>,
    config_option: Option<(String, String)>,
    idempotent: bool,
}

/// The `Executor` that turns one tool call into one ACP prompt.
///
/// It promises nothing about recovery (`lookup_by_execution_id`, `idempotent_start`,
/// `cancellation` are all false): ACP has no lookup verb and no idempotency key, so a crash
/// leaves the outcome unknown and the durable ledger records it as such.
pub struct AcpAgentExecutor {
    profile: AcpAgentProfile,
    /// `None` means the default transport, built from the current `fs`/`terminal` policies at
    /// call time so `with_fs`/`with_terminal` always reach the peer.
    factory: Option<Arc<dyn PeerFactory>>,
    tool_name: String,
    permission: PermissionPolicy,
    fs: FsPolicy,
    terminal: TerminalPolicy,
    initialize_timeout: Duration,
}

impl AcpAgentExecutor {
    /// Builds the executor with the default stdio transport.
    pub fn new(profile: AcpAgentProfile) -> Result<Self> {
        profile.validate()?;
        let fs = FsPolicy::DenyAll;
        let terminal = TerminalPolicy::Unsupported;
        // Fail early when the build has no stdio transport at all.
        default_peer_factory(&profile, &fs, &terminal)?;
        Ok(Self {
            profile,
            factory: None,
            tool_name: DEFAULT_TOOL_NAME.to_string(),
            // L2 has no `Waiting` channel, so `Ask` behaves as `AutoDeny`.
            permission: PermissionPolicy::AutoDeny,
            fs,
            terminal,
            initialize_timeout: DEFAULT_INITIALIZE_TIMEOUT,
        })
    }

    /// Builds the executor over a caller-provided transport (tests, remote peers).
    pub fn with_peer_factory(
        profile: AcpAgentProfile,
        factory: Arc<dyn PeerFactory>,
    ) -> Result<Self> {
        profile.validate()?;
        Ok(Self {
            profile,
            factory: Some(factory),
            tool_name: DEFAULT_TOOL_NAME.to_string(),
            // L2 has no `Waiting` channel, so `Ask` behaves as `AutoDeny`.
            permission: PermissionPolicy::AutoDeny,
            fs: FsPolicy::DenyAll,
            terminal: TerminalPolicy::Unsupported,
            initialize_timeout: DEFAULT_INITIALIZE_TIMEOUT,
        })
    }

    fn resolve_factory(&self) -> Result<Arc<dyn PeerFactory>> {
        match &self.factory {
            Some(factory) => Ok(Arc::clone(factory)),
            None => default_peer_factory(&self.profile, &self.fs, &self.terminal),
        }
    }

    /// The tool name this executor answers to (default `"acp"`).
    pub fn with_tool_name(mut self, name: impl Into<String>) -> Self {
        self.tool_name = name.into();
        self
    }

    /// How interactions are answered; `Ask` is treated as `AutoDeny`.
    pub fn with_permission(mut self, policy: PermissionPolicy) -> Self {
        self.permission = policy;
        self
    }

    /// Filesystem capabilities advertised to the agent.
    pub fn with_fs(mut self, policy: FsPolicy) -> Self {
        self.fs = policy;
        self
    }

    /// Terminal capabilities advertised to the agent.
    pub fn with_terminal(mut self, policy: TerminalPolicy) -> Self {
        self.terminal = policy;
        self
    }

    /// How long `initialize` / `session/new` / `session/load` may take.
    pub fn with_initialize_timeout(mut self, timeout: Duration) -> Self {
        self.initialize_timeout = timeout;
        self
    }

    fn client_init(&self) -> ClientInit {
        let (fs_read, fs_write) = match &self.fs {
            FsPolicy::DenyAll => (false, false),
            FsPolicy::Root { read_only, .. } => (true, !*read_only),
        };
        ClientInit {
            name: env!("CARGO_PKG_NAME").to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            fs_read,
            fs_write,
            terminal: matches!(self.terminal, TerminalPolicy::Host { .. }),
            elicitation_form: true,
            plan: true,
            session_notices: true,
            compaction: true,
        }
    }

    fn parse(&self, request: &ExecutionRequest) -> Result<CallArgs> {
        if request.call.name != self.tool_name {
            return Err(DurableError::invalid(format!(
                "unknown ACP tool `{}` (this executor answers to `{}`)",
                request.call.name, self.tool_name
            )));
        }
        let input = parse_prompt_input(&request.call.arguments)?;
        let session_id = match request.call.arguments.get("sessionId") {
            None | Some(Value::Null) => None,
            Some(Value::String(id)) if !id.trim().is_empty() => Some(id.clone()),
            Some(_) => {
                return Err(DurableError::invalid(
                    "ACP tool `sessionId` must be a non-empty string",
                ));
            }
        };
        let config_option = match request.call.arguments.get("configOption") {
            None | Some(Value::Null) => None,
            Some(Value::Object(map)) => {
                let id = map
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty());
                let value = map.get("value").and_then(Value::as_str);
                match (id, value) {
                    (Some(id), Some(value)) => Some((id.to_string(), value.to_string())),
                    _ => {
                        return Err(DurableError::invalid(
                            "ACP tool `configOption` must be `{ \"id\": \"...\", \"value\": \"...\" }`",
                        ));
                    }
                }
            }
            Some(_) => {
                return Err(DurableError::invalid(
                    "ACP tool `configOption` must be an object",
                ))
            }
        };
        Ok(CallArgs {
            blocks: input.blocks,
            session_id,
            config_option,
            idempotent: input.idempotent,
        })
    }

    async fn drive(
        &self,
        request: &ExecutionRequest,
        preview: Option<&PreviewSink>,
    ) -> Result<ExecutionResult> {
        let args = self.parse(request)?;
        let meta = json!({
            "durable": {
                "executionId": request.execution_id,
                "turnId": request.turn_id,
                "callId": request.call.call_id,
                "idempotent": args.idempotent,
            }
        });
        let peer = self.resolve_factory()?.connect().await?;
        let outcome = self.run_prompt(peer.as_ref(), &args, &meta, preview).await;
        let _ = peer.close().await;
        outcome
    }

    async fn run_prompt(
        &self,
        peer: &dyn AcpPeer,
        args: &CallArgs,
        meta: &Value,
        preview: Option<&PreviewSink>,
    ) -> Result<ExecutionResult> {
        let timeout = self.initialize_timeout;
        let capabilities = match tokio::time::timeout(timeout, peer.initialize(self.client_init()))
            .await
            .map_err(|_| DurableError::unavailable("ACP agent did not answer initialize in time"))?
        {
            Ok(capabilities) => capabilities,
            Err(error) if error.code() == ErrorCode::Invalid => {
                return Ok(failed_result(error.message().to_string()));
            }
            Err(error) => return Err(error),
        };
        let cwd = self
            .profile
            .cwd
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned());
        let session_id = match &args.session_id {
            Some(session_id) => {
                if !capabilities.load_session {
                    return Ok(failed_result(
                        "ACP agent does not support session/load".to_string(),
                    ));
                }
                match tokio::time::timeout(timeout, peer.load_session(session_id, cwd.as_deref()))
                    .await
                {
                    Ok(Ok(())) => session_id.clone(),
                    Ok(Err(error)) if error.code() == ErrorCode::Invalid => {
                        return Ok(failed_result(format!(
                            "ACP session/load failed: {}",
                            error.message()
                        )));
                    }
                    Ok(Err(error)) => return Err(error),
                    Err(_) => {
                        return Err(DurableError::unavailable(
                            "ACP agent did not answer session/load in time",
                        ));
                    }
                }
            }
            None => match tokio::time::timeout(timeout, peer.new_session(cwd.as_deref())).await {
                Ok(Ok(session_id)) => session_id,
                Ok(Err(error)) if error.code() == ErrorCode::Invalid => {
                    return Ok(failed_result(format!(
                        "ACP session/new failed: {}",
                        error.message()
                    )));
                }
                Ok(Err(error)) => return Err(error),
                Err(_) => {
                    return Err(DurableError::unavailable(
                        "ACP agent did not answer session/new in time",
                    ));
                }
            },
        };
        if let Some((config_id, value)) = &args.config_option {
            match tokio::time::timeout(
                timeout,
                peer.set_config_option(&session_id, config_id, value),
            )
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(error)) if error.code() == ErrorCode::Invalid => {
                    return Ok(failed_result(format!(
                        "ACP session option `{config_id}` was rejected: {}",
                        error.message()
                    )));
                }
                Ok(Err(error)) => return Err(error),
                Err(_) => {
                    return Err(DurableError::unavailable(
                        "ACP agent did not answer session/set_config_option in time",
                    ));
                }
            }
        }
        let mut handle = peer
            .prompt(&session_id, args.blocks.clone(), meta.clone())
            .await?;
        let mut message: Vec<Value> = Vec::new();
        let mut events_open = true;
        let prompt_result = loop {
            tokio::select! {
                event = handle.events.recv(), if events_open => match event {
                    Some(PeerEvent::Update(update)) => {
                        accumulate_message(&mut message, &update);
                        emit_preview(
                            preview,
                            Preview::Progress(json!({ "acp": "update", "update": update })),
                        );
                    }
                    Some(PeerEvent::Interaction(request)) => {
                        let response = auto_interaction_response(
                            self.permission,
                            request.kind,
                            &request.options,
                        )
                        .unwrap_or_else(|| cancel_response(request.kind));
                        if let Err(error) = peer.respond(&request.request_id, response).await {
                            break Err(DurableError::unavailable(format!(
                                "ACP agent could not be answered: {}",
                                error.message()
                            )));
                        }
                    }
                    Some(PeerEvent::ClientEffect { kind, data }) => {
                        emit_preview(
                            preview,
                            Preview::Progress(
                                json!({ "acp": "client_effect", "kind": kind, "data": data }),
                            ),
                        );
                    }
                    // Closed event stream: wait for the result only instead of spinning on `None`.
                    None => {
                        events_open = false;
                    }
                },
                result = &mut handle.result => {
                    break result
                        .map_err(|_| {
                            DurableError::unavailable("ACP peer closed before the prompt ended")
                        })
                        .and_then(|inner| inner);
                }
            }
        };
        // Drain what the agent queued before ending: a fast agent's last chunks and client
        // effects can become ready in the same tick as its response.
        while let Ok(event) = handle.events.try_recv() {
            match event {
                PeerEvent::Update(update) => {
                    accumulate_message(&mut message, &update);
                    emit_preview(
                        preview,
                        Preview::Progress(json!({ "acp": "update", "update": update })),
                    );
                }
                PeerEvent::Interaction(request) => {
                    let response =
                        auto_interaction_response(self.permission, request.kind, &request.options)
                            .unwrap_or_else(|| cancel_response(request.kind));
                    if let Err(error) = peer.respond(&request.request_id, response).await {
                        tracing::warn!(
                            %error,
                            "answering an ACP interaction after the prompt ended failed"
                        );
                    }
                }
                PeerEvent::ClientEffect { kind, data } => {
                    emit_preview(
                        preview,
                        Preview::Progress(
                            json!({ "acp": "client_effect", "kind": kind, "data": data }),
                        ),
                    );
                }
            }
        }
        let prompt_result = prompt_result?;
        let stop_reason = prompt_result.stop_reason;
        let usage = prompt_result.usage;
        let outcome = outcome_for_stop_reason(&stop_reason);
        let state = match outcome {
            Outcome::Succeeded => ExecutionState::Succeeded,
            Outcome::Cancelled => ExecutionState::Cancelled,
            Outcome::Failed => ExecutionState::Failed,
        };
        let mut result = ExecutionResult {
            state,
            handle: Some(session_id.clone()),
            result: Value::Null,
            error: None,
        };
        match outcome {
            Outcome::Succeeded => {
                result.result = prompt_output(&session_id, &stop_reason, &message, usage.as_ref());
            }
            Outcome::Failed => {
                result.error = Some("ACP agent refused the prompt (refusal)".to_string());
            }
            Outcome::Cancelled => {
                result.result = json!({
                    "sessionId": session_id,
                    "stopReason": stop_reason,
                    "message": message,
                });
            }
        }
        Ok(result)
    }
}

fn failed_result(message: String) -> ExecutionResult {
    ExecutionResult {
        state: ExecutionState::Failed,
        handle: None,
        result: Value::Null,
        error: Some(message),
    }
}

#[async_trait]
impl Executor for AcpAgentExecutor {
    fn capabilities(&self) -> ExecutorCapabilities {
        ExecutorCapabilities::default()
    }

    fn validate_start(&self, request: &ExecutionRequest) -> Result<()> {
        self.parse(request).map(|_| ())
    }

    async fn start(&self, request: &ExecutionRequest) -> Result<ExecutionResult> {
        self.drive(request, None).await
    }

    async fn start_with_preview(
        &self,
        request: &ExecutionRequest,
        preview: PreviewSink,
    ) -> Result<ExecutionResult> {
        self.drive(request, Some(&preview)).await
    }

    async fn query(&self, _request: &ExecutionRequest) -> Result<ExecutionResult> {
        Ok(ExecutionResult::unknown(
            "ACP session prompts cannot be looked up across processes",
        ))
    }

    async fn cancel(&self, _request: &ExecutionRequest) -> Result<ExecutionResult> {
        Ok(ExecutionResult::unknown(
            "ACP prompt cancellation requires the connection that sent it",
        ))
    }
}
