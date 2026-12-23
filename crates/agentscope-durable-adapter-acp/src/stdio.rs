//! The stdio transport: drives a third-party ACP CLI over its standard input/output.
//!
//! One [`StdioPeerFactory`] spawns one agent subprocess per [`PeerFactory::connect`]. The peer
//! speaks ACP v1 through `agent-client-protocol`'s JSON-RPC connection:
//!
//! - Requests this crate sends (`initialize`, `session/new`, `session/load`, `session/prompt`,
//!   `session/set_mode`, `session/set_config_option`, `session/fork`, `session/rewind`) go out as
//!   the typed SDK messages, and the agent's answer becomes our [`AcpPeer`] result.
//! - Everything the agent asks the client to do while a prompt runs (permission prompts, form
//!   elicitations, `fs/read_text_file`, `fs/write_text_file` and the `terminal/*` family) is
//!   served from the session's update stream inside the prompt task, honouring the [`FsPolicy`]
//!   and [`TerminalPolicy`] the peer was built with.
//!
//! An agent's `session/update` notification is forwarded verbatim as [`PeerEvent::Update`] (the
//! `update` object itself, as on the wire). A permission or elicitation request becomes
//! [`PeerEvent::Interaction`] and holds the session stream until [`AcpPeer::respond`] answers it;
//! a closed connection answers it with the cancellation outcome instead.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio as ProcessStdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::util::MatchDispatch;
use agent_client_protocol::v1::schema::{
    CancelNotification, ClientCapabilities, ClientSessionCapabilities, CompactionCapabilities,
    ContentBlock, CreateElicitationRequest, CreateElicitationResponse, CreateTerminalRequest,
    CreateTerminalResponse, CursorId, ElicitationAction, ElicitationCapabilities,
    ElicitationFormCapabilities, FileSystemCapabilities, ForkSessionRequest, Implementation,
    InitializeRequest, KillTerminalRequest, KillTerminalResponse, NoticeCapabilities,
    PlanCapabilities, PromptRequest, PromptResponse, ReadTextFileRequest, ReadTextFileResponse,
    ReleaseTerminalRequest, ReleaseTerminalResponse, RequestPermissionOutcome,
    RequestPermissionRequest, RequestPermissionResponse, RewindSessionRequest,
    SessionConfigOptionValue, SessionId, SessionNotification, SetSessionConfigOptionRequest,
    SetSessionModeRequest, TerminalExitStatus, TerminalOutputRequest, TerminalOutputResponse,
    WaitForTerminalExitRequest, WaitForTerminalExitResponse, WriteTextFileRequest,
    WriteTextFileResponse,
};
use agent_client_protocol::v1::{ActiveSession, ConnectionTo, Dispatch, SessionMessage};
use agent_client_protocol::{
    AcpAgent, AcpAgentConfig, Agent, Client, Error as RpcError, Responder, UntypedMessage,
};
use agentscope_durable::{DurableError, Result};
use async_trait::async_trait;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::{mpsc, oneshot, watch, Mutex as AsyncMutex};

use crate::config::{AcpAgentProfile, FsPolicy, TerminalPolicy};
use crate::transport::{
    AcpPeer, AgentCapabilities, ClientInit, InteractionKind, InteractionRequest, PeerEvent,
    PeerFactory, PromptHandle, PromptResult,
};

/// How long [`AcpPeer::close`] waits for the connection task to shut the child down gracefully
/// before aborting it (which terminates the subprocess immediately).
const CLOSE_GRACE: Duration = Duration::from_secs(5);

/// Spawns one agent process per connection.
pub struct StdioPeerFactory {
    profile: AcpAgentProfile,
    fs: FsPolicy,
    terminal: TerminalPolicy,
}

impl StdioPeerFactory {
    pub fn new(
        profile: &AcpAgentProfile,
        fs: &FsPolicy,
        terminal: &TerminalPolicy,
    ) -> Result<Self> {
        profile.validate()?;
        if profile.command.is_empty() {
            return Err(DurableError::invalid(format!(
                "ACP agent profile `{}` has an empty command",
                profile.id
            )));
        }
        Ok(Self {
            profile: profile.clone(),
            fs: fs.clone(),
            terminal: terminal.clone(),
        })
    }
}

#[async_trait]
impl PeerFactory for StdioPeerFactory {
    async fn connect(&self) -> Result<Arc<dyn AcpPeer>> {
        let (program, args) = self.profile.command.split_first().ok_or_else(|| {
            DurableError::invalid(format!(
                "ACP agent profile `{}` has an empty command",
                self.profile.id
            ))
        })?;
        // NOTE: on Windows the SDK terminates only the direct child process.
        // `AcpAgentConfig` has no working-directory option, so the child inherits this process's
        // cwd; `profile.cwd` only names the session cwd.
        let agent = AcpAgent::new(
            AcpAgentConfig::new(program)
                .args(args.iter().cloned())
                .envs(self.profile.env.clone()),
        );
        // The connection runs as its own task: the SDK's `connect_with` resolves only when the
        // main function returns, and we need the connection handle before that. The main function
        // hands us the handle and then parks until `close` releases it.
        let (cx_tx, cx_rx) = oneshot::channel::<ConnectionTo<Agent>>();
        let (error_tx, error_rx) = oneshot::channel::<String>();
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let connection_task = tokio::spawn(async move {
            let outcome = Client
                .v1()
                .name("agentscope-durable-acp")
                .connect_with(agent, async move |cx: ConnectionTo<Agent>| {
                    let _ = cx_tx.send(cx);
                    let _ = shutdown_rx.await;
                    Ok(())
                })
                .await;
            if let Err(error) = outcome {
                tracing::debug!(%error, "the ACP stdio connection ended with an error");
                let _ = error_tx.send(error.to_string());
            }
        });
        let cx = match cx_rx.await {
            Ok(cx) => cx,
            Err(_) => {
                let detail = error_rx.await.unwrap_or_else(|_| {
                    "the connection ended before it was established".to_string()
                });
                connection_task.abort();
                return Err(DurableError::unavailable(format!(
                    "cannot start ACP agent `{program}`: {detail}"
                )));
            }
        };
        let shared = Arc::new(Shared {
            profile_id: self.profile.id.clone(),
            profile_cwd: self.profile.cwd.clone(),
            cx,
            fs: self.fs.clone(),
            terminal: self.terminal.clone(),
            pending: StdMutex::new(HashMap::new()),
            next_interaction: AtomicU64::new(0),
            terminals: StdMutex::new(HashMap::new()),
            next_terminal: AtomicU64::new(0),
            session: AsyncMutex::new(None),
            last_session: StdMutex::new(None),
            closed: AtomicBool::new(false),
        });
        Ok(Arc::new(StdioPeer {
            shared,
            shutdown: StdMutex::new(Some(shutdown_tx)),
            connection_task: StdMutex::new(Some(connection_task)),
        }))
    }
}

/// State a running prompt shares with its peer: the connection, the policies, the pending
/// interactions and the agents' terminals.
struct Shared {
    profile_id: String,
    profile_cwd: Option<PathBuf>,
    cx: ConnectionTo<Agent>,
    fs: FsPolicy,
    terminal: TerminalPolicy,
    /// Interactions reported to the caller and not answered yet, by request id, with the kind of
    /// answer each one expects.
    pending: StdMutex<HashMap<String, (InteractionKind, oneshot::Sender<Value>)>>,
    next_interaction: AtomicU64,
    /// Terminals this client hosts for the agent, by terminal id.
    terminals: StdMutex<HashMap<String, Arc<TerminalEntry>>>,
    next_terminal: AtomicU64,
    /// The open session. Held by a running prompt while it drains the session's update stream,
    /// and put back when the prompt ends.
    session: AsyncMutex<Option<ActiveSession<'static, Agent>>>,
    /// The last session id opened on this connection; `Some` with an empty session slot means a
    /// prompt is in flight.
    last_session: StdMutex<Option<String>>,
    closed: AtomicBool,
}

impl Shared {
    fn lock_pending(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<String, (InteractionKind, oneshot::Sender<Value>)>> {
        self.pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_terminals(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<TerminalEntry>>> {
        self.terminals
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_last_session(&self) -> std::sync::MutexGuard<'_, Option<String>> {
        self.last_session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn next_interaction_id(&self, kind: &str) -> String {
        let sequence = self.next_interaction.fetch_add(1, Ordering::Relaxed);
        format!("acp-{kind}-{sequence}")
    }

    /// The session cwd: the one the caller named, else the profile's, else `.`; ACP requires an
    /// absolute path.
    fn resolve_cwd(&self, cwd: Option<&str>) -> PathBuf {
        let requested = cwd
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| self.profile_cwd.clone())
            .unwrap_or_else(|| PathBuf::from("."));
        if requested.is_absolute() {
            requested
        } else {
            // `std::path::absolute` resolves against the current directory without requiring the
            // path to exist, so the cwd handed to ACP is absolute even for a fresh directory.
            std::path::absolute(&requested).unwrap_or(requested)
        }
    }
}

/// One live stdio ACP agent process.
pub struct StdioPeer {
    shared: Arc<Shared>,
    shutdown: StdMutex<Option<oneshot::Sender<()>>>,
    connection_task: StdMutex<Option<tokio::task::JoinHandle<()>>>,
}

#[async_trait]
impl AcpPeer for StdioPeer {
    async fn initialize(&self, client: ClientInit) -> Result<AgentCapabilities> {
        let mut capabilities = ClientCapabilities::new()
            .fs(FileSystemCapabilities::new()
                .read_text_file(client.fs_read)
                .write_text_file(client.fs_write))
            .terminal(client.terminal);
        if client.plan {
            capabilities = capabilities.plan(PlanCapabilities::new());
        }
        if client.elicitation_form {
            capabilities = capabilities.elicitation(
                ElicitationCapabilities::new().form(ElicitationFormCapabilities::new()),
            );
        }
        if client.session_notices || client.compaction {
            let mut session = ClientSessionCapabilities::new();
            if client.session_notices {
                session = session.notices(NoticeCapabilities::new());
            }
            if client.compaction {
                session = session.compaction(CompactionCapabilities::new());
            }
            capabilities = capabilities.session(session);
        }
        let request = InitializeRequest::new(ProtocolVersion::V1)
            .client_capabilities(capabilities)
            .client_info(Implementation::new(client.name, client.version));
        let response = self
            .shared
            .cx
            .send_request(request)
            .block_task()
            .await
            .map_err(|error| map_rpc_error("initialize", &error))?;
        let agent = &response.agent_capabilities;
        Ok(AgentCapabilities {
            load_session: agent.load_session,
            prompt_capabilities: encode(
                "initialize promptCapabilities",
                &agent.prompt_capabilities,
            )?,
            session_capabilities: encode(
                "initialize sessionCapabilities",
                &agent.session_capabilities,
            )?,
            auth_methods: response
                .auth_methods
                .iter()
                .map(|method| encode("initialize authMethods", method))
                .collect::<Result<Vec<_>>>()?,
            raw: encode("initialize agentCapabilities", agent)?,
        })
    }

    async fn new_session(&self, cwd: Option<&str>) -> Result<String> {
        let cwd = self.shared.resolve_cwd(cwd);
        let setup = self
            .shared
            .cx
            .build_session(&cwd)
            .block_task()
            .start_session()
            .await
            .map_err(|error| map_rpc_error("session/new", &error))?;
        let session_id = setup.response.session_id.0.to_string();
        *self.shared.session.lock().await = Some(setup.session);
        *self.shared.lock_last_session() = Some(session_id.clone());
        Ok(session_id)
    }

    async fn load_session(&self, session_id: &str, cwd: Option<&str>) -> Result<()> {
        let cwd = self.shared.resolve_cwd(cwd);
        // The SDK registers the session's routing before it publishes `session/load`, so the
        // agent's replay notifications stay queued on `setup.session` and are reported as
        // `Update` events when the next prompt drains the session stream.
        let setup = self
            .shared
            .cx
            .load_session(session_id.to_string(), &cwd)
            .block_task()
            .start_session()
            .await
            .map_err(|error| map_rpc_error("session/load", &error))?;
        *self.shared.session.lock().await = Some(setup.session);
        *self.shared.lock_last_session() = Some(session_id.to_string());
        Ok(())
    }

    async fn prompt(
        &self,
        session_id: &str,
        blocks: Vec<Value>,
        meta: Value,
    ) -> Result<PromptHandle> {
        if self.shared.closed.load(Ordering::SeqCst) {
            return Err(DurableError::unavailable(format!(
                "the ACP agent `{}` connection is closed",
                self.shared.profile_id
            )));
        }
        let blocks: Vec<ContentBlock> =
            serde_json::from_value(Value::Array(blocks)).map_err(|error| {
                DurableError::invalid(format!("ACP prompt content blocks are malformed: {error}"))
            })?;
        let mut request = PromptRequest::new(SessionId::new(session_id), blocks);
        if let Value::Object(meta) = meta {
            if !meta.is_empty() {
                request = request.meta(meta);
            }
        }
        // Send `session/prompt` untyped so a `stopReason` this crate does not know still reaches
        // the caller as its wire string instead of failing the whole response to decode.
        let request = UntypedMessage::new("session/prompt", &request).map_err(|error| {
            DurableError::invalid(format!("cannot encode ACP session/prompt: {error}"))
        })?;
        // Take the session out of the slot: this prompt owns its update stream until it ends.
        let taken = { self.shared.session.lock().await.take() };
        let session = match taken {
            Some(session) => session,
            None => {
                if self.shared.lock_last_session().is_some() {
                    return Err(DurableError::invalid(
                        "another ACP prompt is already in flight on this connection",
                    ));
                }
                return Err(DurableError::invalid(format!(
                    "no ACP session is open on the agent `{}`; call session/new or session/load first",
                    self.shared.profile_id
                )));
            }
        };
        if session.session_id().0.as_ref() != session_id {
            let open = session.session_id().0.to_string();
            *self.shared.session.lock().await = Some(session);
            return Err(DurableError::invalid(format!(
                "ACP session `{session_id}` is not the open session `{open}` of the agent `{}`",
                self.shared.profile_id
            )));
        }
        let (events_tx, events) = mpsc::unbounded_channel();
        let (result_tx, result) = oneshot::channel();
        let shared = Arc::clone(&self.shared);
        tokio::spawn(async move {
            run_prompt(shared, session, request, events_tx, result_tx).await;
        });
        Ok(PromptHandle { events, result })
    }

    async fn cancel(&self, session_id: &str) -> Result<()> {
        if self.shared.closed.load(Ordering::SeqCst) {
            return Err(DurableError::unavailable(format!(
                "the ACP agent `{}` connection is closed",
                self.shared.profile_id
            )));
        }
        self.shared
            .cx
            .send_notification(CancelNotification::new(session_id.to_string()))
            .map_err(|error| map_rpc_error("session/cancel", &error))
    }

    async fn respond(&self, request_id: &str, response: Value) -> Result<()> {
        let sender = {
            let mut pending = self.shared.lock_pending();
            let Some((kind, _)) = pending.get(request_id) else {
                return Err(DurableError::not_found(format!(
                    "unknown ACP interaction request id `{request_id}`"
                )));
            };
            // Validate before taking the pending entry so a malformed answer can be retried.
            validate_interaction_answer(kind, &response)?;
            pending.remove(request_id).map(|(_, sender)| sender)
        };
        let sender = sender.ok_or_else(|| {
            DurableError::not_found(format!("unknown ACP interaction request id `{request_id}`"))
        })?;
        sender.send(response).map_err(|_| {
            DurableError::not_found(format!(
                "ACP interaction `{request_id}` is no longer waiting for an answer"
            ))
        })
    }

    async fn set_mode(&self, session_id: &str, mode_id: &str) -> Result<()> {
        let request = SetSessionModeRequest::new(session_id.to_string(), mode_id.to_string());
        self.shared
            .cx
            .send_request(request)
            .block_task()
            .await
            .map_err(|error| map_rpc_error("session/set_mode", &error))?;
        Ok(())
    }

    async fn set_config_option(
        &self,
        session_id: &str,
        config_id: &str,
        value: &str,
    ) -> Result<()> {
        // `session/set_config_option` takes either a boolean or a value id; a string caller can
        // only mean the two boolean spellings, everything else is a value id.
        let value = match value {
            "true" => SessionConfigOptionValue::boolean(true),
            "false" => SessionConfigOptionValue::boolean(false),
            other => SessionConfigOptionValue::from(other),
        };
        let request = SetSessionConfigOptionRequest::new(
            session_id.to_string(),
            config_id.to_string(),
            value,
        );
        self.shared
            .cx
            .send_request(request)
            .block_task()
            .await
            .map_err(|error| map_rpc_error("session/set_config_option", &error))?;
        Ok(())
    }

    async fn fork_session(&self, session_id: &str, cwd: Option<&str>) -> Result<String> {
        let cwd = self.shared.resolve_cwd(cwd);
        let request = ForkSessionRequest::new(session_id.to_string(), cwd);
        let response = self
            .shared
            .cx
            .send_request(request)
            .block_task()
            .await
            .map_err(|error| map_rpc_error("session/fork", &error))?;
        Ok(response.session_id.0.to_string())
    }

    async fn rewind_session(&self, session_id: &str, turn_id: &str) -> Result<()> {
        // ACP calls the rewind position a cursor id; the trait's `turn_id` is that opaque token.
        let request =
            RewindSessionRequest::new(session_id.to_string(), CursorId::new(turn_id.to_string()));
        self.shared
            .cx
            .send_request(request)
            .block_task()
            .await
            .map_err(|error| map_rpc_error("session/rewind", &error))?;
        Ok(())
    }

    async fn close(&self) -> Result<()> {
        if self.shared.closed.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        // Answer any interaction that is still waiting so its handler stops holding the session
        // stream; the cancellation outcome is all that is still possible here.
        self.shared.lock_pending().clear();
        // Let the connection's main function return: the SDK closes the child's stdin, waits
        // briefly for it to exit and then terminates it.
        if let Some(shutdown) = self
            .shutdown
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            let _ = shutdown.send(());
        }
        let task = self
            .connection_task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(mut task) = task {
            if tokio::time::timeout(CLOSE_GRACE, &mut task).await.is_err() {
                task.abort();
            }
        }
        // Dropping the session unregisters its handler on the closed connection.
        let _ = self.shared.session.lock().await.take();
        // Stop every terminal this peer was hosting.
        let terminals: Vec<Arc<TerminalEntry>> = self
            .shared
            .lock_terminals()
            .drain()
            .map(|(_, entry)| entry)
            .collect();
        for entry in terminals {
            entry.kill();
        }
        Ok(())
    }
}

impl Drop for StdioPeer {
    /// Dropping the peer without `close` still releases the connection task's main function, which
    /// closes the child's stdin and terminates it.
    fn drop(&mut self) {
        self.shared.closed.store(true, Ordering::SeqCst);
        if let Some(shutdown) = self
            .shutdown
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            let _ = shutdown.send(());
        }
    }
}

/// Drives one `session/prompt`: sends the request and drains the session's update stream until
/// the agent answers, serving the requests the agent sends to this client on the way.
async fn run_prompt(
    shared: Arc<Shared>,
    mut session: ActiveSession<'static, Agent>,
    request: UntypedMessage,
    events_tx: mpsc::UnboundedSender<PeerEvent>,
    result_tx: oneshot::Sender<Result<PromptResult>>,
) {
    let mut prompt = Box::pin(shared.cx.send_request(request).block_task());
    let outcome: Result<PromptResult> = loop {
        tokio::select! {
            response = &mut prompt => {
                break response
                    .map(|value| prompt_result_from_value(&value))
                    .map_err(|error| map_rpc_error("session/prompt", &error));
            }
            update = session.read_update() => {
                match update {
                    Ok(SessionMessage::Message(dispatch)) => {
                        handle_session_dispatch(&shared, dispatch, &events_tx).await;
                    }
                    Ok(SessionMessage::PromptResponse(response)) => {
                        break response
                            .map(prompt_result_from)
                            .map_err(|error| map_rpc_error("session/prompt", &error));
                    }
                    Ok(_) => {}
                    Err(error) => break Err(map_rpc_error("session/prompt", &error)),
                }
            }
        }
    };
    // Whatever was reported as an interaction cannot be answered any more.
    shared.lock_pending().clear();
    // Put the session back so the next prompt can reuse it, unless the peer is closed.
    if !shared.closed.load(Ordering::SeqCst) {
        *shared.session.lock().await = Some(session);
    }
    let _ = result_tx.send(outcome);
}

/// Serves one message the agent sent on the session stream: forwards updates to the caller and
/// answers the client-side requests (permissions, elicitations, filesystem, terminals).
async fn handle_session_dispatch(
    shared: &Shared,
    dispatch: Dispatch,
    events_tx: &mpsc::UnboundedSender<PeerEvent>,
) {
    let dispatch = dispatch.into_raw();
    let method = dispatch.method().to_string();
    let response_method = method.clone();
    let outcome = MatchDispatch::new(dispatch)
        .if_notification(|notification: SessionNotification| async move {
            match serde_json::to_value(&notification.update) {
                Ok(update) => {
                    let _ = events_tx.send(PeerEvent::Update(update));
                }
                Err(error) => tracing::warn!(%error, "cannot encode an ACP session update"),
            }
            Ok::<(), RpcError>(())
        })
        .await
        .if_request(
            |request: RequestPermissionRequest,
             responder: Responder<RequestPermissionResponse>| async move {
                let request_id = shared.next_interaction_id("permission");
                let payload = match serde_json::to_value(&request) {
                    Ok(payload) => payload,
                    Err(error) => {
                        return responder.respond_with_error(RpcError::into_internal_error(error));
                    }
                };
                let options = match request
                    .options
                    .iter()
                    .map(serde_json::to_value)
                    .collect::<std::result::Result<Vec<Value>, _>>()
                {
                    Ok(options) => options,
                    Err(error) => {
                        return responder.respond_with_error(RpcError::into_internal_error(error));
                    }
                };
                let tool_call_id = Some(request.tool_call.tool_call_id.0.to_string());
                let (answer_tx, answer_rx) = oneshot::channel::<Value>();
                let _ = shared
                    .lock_pending()
                    .insert(request_id.clone(), (InteractionKind::Permission, answer_tx));
                let _ = events_tx.send(PeerEvent::Interaction(InteractionRequest {
                    request_id: request_id.clone(),
                    kind: InteractionKind::Permission,
                    payload,
                    tool_call_id,
                    options,
                }));
                let response = match answer_rx.await {
                    Ok(value) => match serde_json::from_value::<RequestPermissionResponse>(value) {
                        Ok(response) => response,
                        Err(error) => {
                            // `respond` validates answers, so this cannot happen for a live entry.
                            tracing::warn!(%error, "ACP permission answer was not valid");
                            RequestPermissionResponse::new(RequestPermissionOutcome::Cancelled)
                        }
                    },
                    Err(_) => {
                        RequestPermissionResponse::new(RequestPermissionOutcome::Cancelled)
                    }
                };
                let _ = shared.lock_pending().remove(&request_id);
                responder.respond(response)
            },
        )
        .await
        .if_request(
            |request: CreateElicitationRequest,
             responder: Responder<CreateElicitationResponse>| async move {
                let request_id = shared.next_interaction_id("elicitation");
                let payload = match serde_json::to_value(&request) {
                    Ok(payload) => payload,
                    Err(error) => {
                        return responder.respond_with_error(RpcError::into_internal_error(error));
                    }
                };
                let (answer_tx, answer_rx) = oneshot::channel::<Value>();
                let _ = shared
                    .lock_pending()
                    .insert(request_id.clone(), (InteractionKind::Elicitation, answer_tx));
                let _ = events_tx.send(PeerEvent::Interaction(InteractionRequest {
                    request_id: request_id.clone(),
                    kind: InteractionKind::Elicitation,
                    payload,
                    tool_call_id: None,
                    options: Vec::new(),
                }));
                let response = match answer_rx.await {
                    Ok(value) => match serde_json::from_value::<CreateElicitationResponse>(value) {
                        Ok(response) => response,
                        Err(error) => {
                            // `respond` validates answers, so this cannot happen for a live entry.
                            tracing::warn!(%error, "ACP elicitation answer was not valid");
                            cancel_elicitation()
                        }
                    },
                    Err(_) => cancel_elicitation(),
                };
                let _ = shared.lock_pending().remove(&request_id);
                responder.respond(response)
            },
        )
        .await
        .if_request(
            |request: ReadTextFileRequest, responder: Responder<ReadTextFileResponse>| async move {
                match serve_read_text_file(&shared.fs, &request) {
                    Ok(response) => responder.respond(response),
                    Err(message) => {
                        responder.respond_with_error(RpcError::invalid_params().data(message))
                    }
                }
            },
        )
        .await
        .if_request(
            |request: WriteTextFileRequest,
             responder: Responder<WriteTextFileResponse>| async move {
                match serve_write_text_file(&shared.fs, &request) {
                    Ok(response) => responder.respond(response),
                    Err(message) => {
                        responder.respond_with_error(RpcError::invalid_params().data(message))
                    }
                }
            },
        )
        .await
        .if_request(
            |request: CreateTerminalRequest,
             responder: Responder<CreateTerminalResponse>| async move {
                match open_terminal(shared, &request) {
                    Ok(response) => responder.respond(response),
                    Err(message) => {
                        responder.respond_with_error(RpcError::invalid_params().data(message))
                    }
                }
            },
        )
        .await
        .if_request(
            |request: TerminalOutputRequest,
             responder: Responder<TerminalOutputResponse>| async move {
                match serve_terminal_output(shared, &request) {
                    Ok(response) => responder.respond(response),
                    Err(message) => {
                        responder.respond_with_error(RpcError::invalid_params().data(message))
                    }
                }
            },
        )
        .await
        .if_request(
            |request: KillTerminalRequest, responder: Responder<KillTerminalResponse>| async move {
                match serve_terminal_kill(shared, &request) {
                    Ok(response) => responder.respond(response),
                    Err(message) => {
                        responder.respond_with_error(RpcError::invalid_params().data(message))
                    }
                }
            },
        )
        .await
        .if_request(
            |request: WaitForTerminalExitRequest,
             responder: Responder<WaitForTerminalExitResponse>| async move {
                match serve_terminal_wait(shared, &request).await {
                    Ok(response) => responder.respond(response),
                    Err(message) => {
                        responder.respond_with_error(RpcError::invalid_params().data(message))
                    }
                }
            },
        )
        .await
        .if_request(
            |request: ReleaseTerminalRequest,
             responder: Responder<ReleaseTerminalResponse>| async move {
                match serve_terminal_release(shared, &request) {
                    Ok(response) => responder.respond(response),
                    Err(message) => {
                        responder.respond_with_error(RpcError::invalid_params().data(message))
                    }
                }
            },
        )
        .await
        .otherwise(|dispatch: agent_client_protocol::Dispatch| async move {
            match dispatch {
                agent_client_protocol::Dispatch::Request(request, responder) => {
                    tracing::warn!(method = request.method(), "unhandled ACP client request");
                    responder.respond_with_error(RpcError::method_not_found())
                }
                agent_client_protocol::Dispatch::Notification(notification) => {
                    tracing::warn!(
                        method = notification.method(),
                        "unhandled ACP session notification"
                    );
                    Ok(())
                }
                agent_client_protocol::Dispatch::Response(_, _) => {
                    tracing::warn!(%response_method, "unexpected ACP session response");
                    Ok(())
                }
            }
        })
        .await;
    if let Err(error) = outcome {
        tracing::warn!(%error, %method, "cannot handle an ACP session message");
    }
}

fn cancel_elicitation() -> CreateElicitationResponse {
    CreateElicitationResponse::new(ElicitationAction::Cancel)
}

/// Checks that an interaction answer decodes as the response the agent expects.
fn validate_interaction_answer(kind: &InteractionKind, response: &Value) -> Result<()> {
    let decoded = match kind {
        InteractionKind::Permission => {
            serde_json::from_value::<RequestPermissionResponse>(response.clone()).map(|_| ())
        }
        InteractionKind::Elicitation => {
            serde_json::from_value::<CreateElicitationResponse>(response.clone()).map(|_| ())
        }
    };
    decoded.map_err(|error| {
        DurableError::invalid(format!("ACP interaction answer is not valid: {error}"))
    })
}

fn prompt_result_from(response: PromptResponse) -> PromptResult {
    let stop_reason = serde_json::to_value(&response.stop_reason)
        .ok()
        .and_then(|value| match value {
            Value::String(reason) => Some(reason),
            _ => None,
        })
        .unwrap_or_else(|| "end_turn".to_string());
    let usage = response
        .usage
        .as_ref()
        .and_then(|usage| serde_json::to_value(usage).ok());
    PromptResult { stop_reason, usage }
}

/// Reads a raw `session/prompt` result: a `stopReason` this crate does not know stays as its
/// wire string instead of failing the whole response to decode.
fn prompt_result_from_value(value: &Value) -> PromptResult {
    let stop_reason = value
        .get("stopReason")
        .and_then(Value::as_str)
        .unwrap_or("end_turn")
        .to_string();
    let usage = value.get("usage").filter(|usage| !usage.is_null()).cloned();
    PromptResult { stop_reason, usage }
}

/// Maps an SDK error to a durable error: a closed transport is `unavailable`, an answer the
/// agent rejected is `invalid` and names the method, JSON-RPC code and message.
fn map_rpc_error(method: &str, error: &RpcError) -> DurableError {
    if agent_client_protocol::is_incoming_transport_closed(error)
        || agent_client_protocol::is_connection_terminated(error)
    {
        return DurableError::unavailable(format!(
            "ACP {method} transport closed: {}",
            error.message
        ));
    }
    DurableError::invalid(format!(
        "{method} rejected ({}): {}",
        error.code.value(),
        error.message
    ))
}

fn encode<T: serde::Serialize>(what: &str, value: &T) -> Result<Value> {
    serde_json::to_value(value)
        .map_err(|error| DurableError::unavailable(format!("cannot encode ACP {what}: {error}")))
}

// ---------------------------------------------------------------------------------------------
// Client-side filesystem
// ---------------------------------------------------------------------------------------------

/// `fs/read_text_file`: reads inside the [`FsPolicy`] root, optionally from a 1-based line with a
/// line limit. The answer joins the selected lines with `\n` and has no trailing newline.
fn serve_read_text_file(
    fs: &FsPolicy,
    request: &ReadTextFileRequest,
) -> std::result::Result<ReadTextFileResponse, String> {
    let path = confine_path(fs, &request.path)?;
    let content = std::fs::read_to_string(&path)
        .map_err(|error| format!("cannot read `{}`: {error}", path.display()))?;
    let lines: Vec<&str> = content.lines().collect();
    let start = (request.line.unwrap_or(1).saturating_sub(1) as usize).min(lines.len());
    let end = match request.limit {
        Some(limit) => start.saturating_add(limit as usize).min(lines.len()),
        None => lines.len(),
    };
    Ok(ReadTextFileResponse::new(lines[start..end].join("\n")))
}

/// `fs/write_text_file`: writes inside the [`FsPolicy`] root, when the root is writable.
fn serve_write_text_file(
    fs: &FsPolicy,
    request: &WriteTextFileRequest,
) -> std::result::Result<WriteTextFileResponse, String> {
    match fs {
        FsPolicy::DenyAll => {
            return Err("this ACP client was not given filesystem access".to_string());
        }
        FsPolicy::Root {
            read_only: true, ..
        } => {
            return Err("the ACP workspace root is read-only".to_string());
        }
        FsPolicy::Root { .. } => {}
    }
    let path = confine_path(fs, &request.path)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create `{}`: {error}", parent.display()))?;
    }
    std::fs::write(&path, &request.content)
        .map_err(|error| format!("cannot write `{}`: {error}", path.display()))?;
    Ok(WriteTextFileResponse::new())
}

/// Resolves a requested path inside the [`FsPolicy`] root; anything outside it — including a
/// symlink that leaves the root — is refused.
///
/// The root and the requested path are compared in their canonical form: the deepest existing
/// ancestor is canonicalized and any missing trailing components are appended lexically, so a
/// file that does not exist yet resolves the same way it will once created.
fn confine_path(fs: &FsPolicy, requested: &Path) -> std::result::Result<PathBuf, String> {
    let root = match fs {
        FsPolicy::DenyAll => {
            return Err("this ACP client was not given filesystem access".to_string());
        }
        FsPolicy::Root { path, .. } => path,
    };
    let escaped = || format!("path `{}` escapes the workspace root", requested.display());
    let root = lexical_normalize(root)
        .map(|normalized| std::path::absolute(&normalized).unwrap_or(normalized))
        .ok_or_else(|| {
            format!(
                "the ACP workspace root `{}` is not a valid path",
                root.display()
            )
        })?;
    let root = canonicalize_existing_prefix(&root);
    let joined = if requested.is_absolute() {
        requested.to_path_buf()
    } else {
        root.join(requested)
    };
    let candidate = lexical_normalize(&joined).ok_or_else(escaped)?;
    let resolved = canonicalize_existing_prefix(&candidate);
    if !resolved.starts_with(&root) {
        return Err(escaped());
    }
    Ok(resolved)
}

/// Canonicalizes the deepest existing ancestor of `path` and re-appends the missing trailing
/// components lexically, giving a not-yet-existing path the same form `std::fs::canonicalize`
/// returns once it exists (on Windows the `\\?\` verbatim form).
fn canonicalize_existing_prefix(path: &Path) -> PathBuf {
    let mut existing = path.to_path_buf();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(canonical) = std::fs::canonicalize(&existing) {
            let mut resolved = canonical;
            for part in tail.iter().rev() {
                resolved.push(part);
            }
            return resolved;
        }
        match existing.file_name() {
            Some(name) => {
                tail.push(name.to_os_string());
                if !existing.pop() {
                    return path.to_path_buf();
                }
            }
            None => return path.to_path_buf(),
        }
    }
}

/// Lexically resolves `.` and `..`; `None` when the path climbs past its root.
fn lexical_normalize(path: &Path) -> Option<PathBuf> {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    return None;
                }
            }
            Component::Normal(part) => normalized.push(part),
        }
    }
    Some(normalized)
}

// ---------------------------------------------------------------------------------------------
// Client-side terminals
// ---------------------------------------------------------------------------------------------

/// One terminal this client hosts for the agent. The wait task owns the child process; `killer`
/// asks it to kill the child, and `exit` turns `Some` once the child is gone.
struct TerminalEntry {
    output: Arc<StdMutex<TerminalOutput>>,
    exit: watch::Receiver<Option<TerminalExitStatus>>,
    killer: StdMutex<Option<oneshot::Sender<()>>>,
}

impl TerminalEntry {
    fn kill(&self) {
        if let Some(killer) = self
            .killer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            let _ = killer.send(());
        }
    }
}

/// The tail of a terminal's combined stdout/stderr, capped at `limit` bytes.
struct TerminalOutput {
    bytes: Vec<u8>,
    truncated: bool,
    limit: usize,
}

impl TerminalOutput {
    fn push(&mut self, chunk: &[u8]) {
        self.bytes.extend_from_slice(chunk);
        // Like terminal scrollback, keep the most recent bytes.
        if self.bytes.len() > self.limit {
            let overflow = self.bytes.len() - self.limit;
            self.bytes.drain(..overflow);
            self.truncated = true;
        }
    }
}

fn open_terminal(
    shared: &Shared,
    request: &CreateTerminalRequest,
) -> std::result::Result<CreateTerminalResponse, String> {
    let limit = match &shared.terminal {
        TerminalPolicy::Unsupported => {
            return Err("this ACP client was not configured to host terminals".to_string());
        }
        TerminalPolicy::Host { max_output_bytes } => {
            let cap = (*max_output_bytes as u64).max(1);
            let requested = request.output_byte_limit.unwrap_or(cap);
            requested.min(cap).max(1) as usize
        }
    };
    let terminal_id = format!(
        "term-{}",
        shared.next_terminal.fetch_add(1, Ordering::Relaxed)
    );
    let entry = spawn_terminal(request, limit)?;
    let _ = shared.lock_terminals().insert(terminal_id.clone(), entry);
    Ok(CreateTerminalResponse::new(terminal_id))
}

fn spawn_terminal(
    request: &CreateTerminalRequest,
    limit: usize,
) -> std::result::Result<Arc<TerminalEntry>, String> {
    let mut command = terminal_command(request);
    for variable in &request.env {
        command.env(&variable.name, &variable.value);
    }
    if let Some(cwd) = &request.cwd {
        command.current_dir(cwd);
    }
    command
        .stdin(ProcessStdio::null())
        .stdout(ProcessStdio::piped())
        .stderr(ProcessStdio::piped())
        .kill_on_drop(true);
    let mut child = command.spawn().map_err(|error| {
        format!(
            "cannot start terminal command `{}`: {error}",
            request.command
        )
    })?;
    let output = Arc::new(StdMutex::new(TerminalOutput {
        bytes: Vec::new(),
        truncated: false,
        limit,
    }));
    let (exit_tx, exit_rx) = watch::channel::<Option<TerminalExitStatus>>(None);
    let (killer, kill_rx) = oneshot::channel::<()>();
    if let Some(stdout) = child.stdout.take() {
        let output = Arc::clone(&output);
        tokio::spawn(async move { drain_output(stdout, output).await });
    }
    if let Some(stderr) = child.stderr.take() {
        let output = Arc::clone(&output);
        tokio::spawn(async move { drain_output(stderr, output).await });
    }
    tokio::spawn(async move {
        let mut kill_rx = kill_rx;
        let status = tokio::select! {
            status = child.wait() => status,
            _ = &mut kill_rx => {
                let _ = child.start_kill();
                child.wait().await
            }
        };
        let exit = status
            .map(exit_status_from)
            .unwrap_or_else(|_| TerminalExitStatus::new());
        let _ = exit_tx.send(Some(exit));
    });
    Ok(Arc::new(TerminalEntry {
        output,
        exit: exit_rx,
        killer: StdMutex::new(Some(killer)),
    }))
}

fn terminal_command(request: &CreateTerminalRequest) -> tokio::process::Command {
    let command = request.command.trim();
    if !request.args.is_empty() || !command.chars().any(char::is_whitespace) {
        let mut child = tokio::process::Command::new(command);
        child.args(&request.args);
        return child;
    }
    // The schema allows a shell one-liner without an argv split.
    #[cfg(windows)]
    {
        let mut child = tokio::process::Command::new("cmd");
        child.arg("/C").arg(command);
        child
    }
    #[cfg(not(windows))]
    {
        let mut child = tokio::process::Command::new("sh");
        child.arg("-c").arg(command);
        child
    }
}

async fn drain_output<R>(mut reader: R, output: Arc<StdMutex<TerminalOutput>>)
where
    R: AsyncRead + Unpin,
{
    let mut buffer = [0u8; 8192];
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(read) => output
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(&buffer[..read]),
        }
    }
}

fn exit_status_from(status: std::process::ExitStatus) -> TerminalExitStatus {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return TerminalExitStatus::new().signal(signal.to_string());
        }
    }
    match status.code() {
        // `exitCode` is a `u32` on the wire; a Windows crash reports a negative NTSTATUS as an
        // `i32`, whose bit pattern `code as u32` keeps (for example `0xC0000005`).
        Some(code) => TerminalExitStatus::new().exit_code(code as u32),
        None => TerminalExitStatus::new(),
    }
}

fn lookup_terminal(
    shared: &Shared,
    terminal_id: &str,
) -> std::result::Result<Arc<TerminalEntry>, String> {
    shared
        .lock_terminals()
        .get(terminal_id)
        .cloned()
        .ok_or_else(|| format!("unknown terminal `{terminal_id}`"))
}

fn serve_terminal_output(
    shared: &Shared,
    request: &TerminalOutputRequest,
) -> std::result::Result<TerminalOutputResponse, String> {
    let entry = lookup_terminal(shared, request.terminal_id.0.as_ref())?;
    let (text, truncated) = {
        let output = entry
            .output
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        (
            String::from_utf8_lossy(&output.bytes).into_owned(),
            output.truncated,
        )
    };
    let exit = (*entry.exit.borrow()).clone();
    Ok(TerminalOutputResponse::new(text, truncated).exit_status(exit))
}

fn serve_terminal_kill(
    shared: &Shared,
    request: &KillTerminalRequest,
) -> std::result::Result<KillTerminalResponse, String> {
    let entry = lookup_terminal(shared, request.terminal_id.0.as_ref())?;
    entry.kill();
    Ok(KillTerminalResponse::new())
}

async fn serve_terminal_wait(
    shared: &Shared,
    request: &WaitForTerminalExitRequest,
) -> std::result::Result<WaitForTerminalExitResponse, String> {
    let entry = lookup_terminal(shared, request.terminal_id.0.as_ref())?;
    let mut exit = entry.exit.clone();
    let status = exit
        .wait_for(|value| value.is_some())
        .await
        .ok()
        .and_then(|value| (*value).clone())
        .unwrap_or_else(TerminalExitStatus::new);
    Ok(WaitForTerminalExitResponse::new(status))
}

fn serve_terminal_release(
    shared: &Shared,
    request: &ReleaseTerminalRequest,
) -> std::result::Result<ReleaseTerminalResponse, String> {
    let terminal_id = request.terminal_id.0.as_ref();
    let entry = shared
        .lock_terminals()
        .remove(terminal_id)
        .ok_or_else(|| format!("unknown terminal `{terminal_id}`"))?;
    entry.kill();
    Ok(ReleaseTerminalResponse::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    /// A unique temporary directory that is removed when the test ends (errors ignored).
    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "agentscope-durable-acp-stdio-{label}-{}-{}",
                std::process::id(),
                NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[cfg(unix)]
    fn link_directory(target: &Path, link: &Path) -> std::io::Result<()> {
        std::os::unix::fs::symlink(target, link)
    }

    #[cfg(windows)]
    fn link_directory(target: &Path, link: &Path) -> std::io::Result<()> {
        std::os::windows::fs::symlink_dir(target, link)
    }

    fn read_request(
        path: impl Into<PathBuf>,
        line: Option<u32>,
        limit: Option<u32>,
    ) -> ReadTextFileRequest {
        let mut request = ReadTextFileRequest::new(SessionId::new("s1"), path);
        request.line = line;
        request.limit = limit;
        request
    }

    #[test]
    fn lexical_normalize_resolves_dots_and_rejects_escapes() {
        assert_eq!(
            lexical_normalize(Path::new("a/./b/../c")),
            Some(PathBuf::from("a/c"))
        );
        assert_eq!(lexical_normalize(Path::new("a/..")), Some(PathBuf::new()));
        assert_eq!(lexical_normalize(Path::new("a/../../b")), None);
        let root = TempDir::new("lexical");
        assert_eq!(
            lexical_normalize(&root.path.join("x/../y")),
            Some(root.path.join("y"))
        );
    }

    #[test]
    fn confine_path_serves_new_files_inside_the_root() {
        let root = TempDir::new("inside");
        let fs = FsPolicy::Root {
            path: root.path.clone(),
            read_only: false,
        };

        let write =
            WriteTextFileRequest::new(SessionId::new("s1"), PathBuf::from("sub/new.txt"), "hello");
        serve_write_text_file(&fs, &write).expect("write a new nested file");
        assert_eq!(
            std::fs::read_to_string(root.path.join("sub").join("new.txt")).expect("read back"),
            "hello"
        );

        let response = serve_read_text_file(&fs, &read_request("sub/new.txt", None, None))
            .expect("read the written file");
        assert_eq!(response.content, "hello");

        let relative = confine_path(&fs, Path::new("sub/new.txt")).expect("resolve relative");
        assert!(relative.is_absolute());
        assert!(relative.starts_with(std::fs::canonicalize(&root.path).expect("canonical root")));

        let absolute_new = root.path.join("abs.txt");
        let write = WriteTextFileRequest::new(SessionId::new("s1"), absolute_new, "absolute");
        serve_write_text_file(&fs, &write).expect("write an absolute new file");
        assert_eq!(
            std::fs::read_to_string(root.path.join("abs.txt")).expect("read absolute"),
            "absolute"
        );
    }

    #[test]
    fn serve_read_text_file_honours_line_and_limit() {
        let root = TempDir::new("lines");
        let fs = FsPolicy::Root {
            path: root.path.clone(),
            read_only: false,
        };
        let write =
            WriteTextFileRequest::new("s1", PathBuf::from("lines.txt"), "one\ntwo\nthree\nfour\n");
        serve_write_text_file(&fs, &write).expect("write lines");

        let read = |line: Option<u32>, limit: Option<u32>| {
            serve_read_text_file(&fs, &read_request("lines.txt", line, limit))
                .expect("read lines")
                .content
        };
        assert_eq!(read(None, None), "one\ntwo\nthree\nfour");
        assert_eq!(read(Some(2), None), "two\nthree\nfour");
        assert_eq!(read(Some(2), Some(2)), "two\nthree");
        assert_eq!(read(Some(10), None), "");
        assert_eq!(read(None, Some(0)), "");
    }

    #[test]
    fn fs_policies_refuse_denied_and_read_only_writes() {
        let error = serve_read_text_file(&FsPolicy::DenyAll, &read_request("x.txt", None, None))
            .expect_err("DenyAll reads");
        assert!(error.contains("filesystem access"));
        let write = WriteTextFileRequest::new(SessionId::new("s1"), PathBuf::from("x.txt"), "nope");
        let error = serve_write_text_file(&FsPolicy::DenyAll, &write).expect_err("DenyAll writes");
        assert!(error.contains("filesystem access"));

        let root = TempDir::new("read-only");
        std::fs::write(root.path.join("existing.txt"), "kept").expect("seed file");
        let fs = FsPolicy::Root {
            path: root.path.clone(),
            read_only: true,
        };
        let error = serve_write_text_file(&fs, &write).expect_err("read-only writes");
        assert!(error.contains("read-only"));
        assert!(!root.path.join("x.txt").exists());
        let response = serve_read_text_file(&fs, &read_request("existing.txt", None, None))
            .expect("read-only reads");
        assert_eq!(response.content, "kept");
    }

    #[test]
    fn confine_path_rejects_escapes() {
        let root = TempDir::new("escape-root");
        let outside = TempDir::new("escape-outside");
        let fs = FsPolicy::Root {
            path: root.path.clone(),
            read_only: false,
        };

        let error = confine_path(&fs, Path::new("../outside.txt")).expect_err("relative escape");
        assert!(error.contains("escapes the workspace root"));
        let write = WriteTextFileRequest::new(
            SessionId::new("s1"),
            PathBuf::from("../outside.txt"),
            "nope",
        );
        assert!(serve_write_text_file(&fs, &write).is_err());

        let absolute = outside.path.join("outside.txt");
        let error = confine_path(&fs, &absolute).expect_err("absolute escape");
        assert!(error.contains("escapes the workspace root"));
        let write = WriteTextFileRequest::new(SessionId::new("s1"), absolute.clone(), "nope");
        assert!(serve_write_text_file(&fs, &write).is_err());
        assert!(!absolute.exists());

        // An absolute path that names a missing file inside the root still resolves.
        confine_path(&fs, &root.path.join("inside.txt")).expect("absolute path inside the root");
    }

    #[test]
    fn confine_path_refuses_a_symlink_that_leaves_the_root() {
        let root = TempDir::new("link-root");
        let outside = TempDir::new("link-outside");
        let fs = FsPolicy::Root {
            path: root.path.clone(),
            read_only: false,
        };
        let link = root.path.join("sub");
        if link_directory(&outside.path, &link).is_err() {
            // Creating a symlink needs extra privileges on Windows; skip when unavailable.
            return;
        }

        let error = confine_path(&fs, Path::new("sub/new.txt")).expect_err("symlinked escape");
        assert!(error.contains("escapes the workspace root"));
        let write =
            WriteTextFileRequest::new(SessionId::new("s1"), PathBuf::from("sub/new.txt"), "nope");
        assert!(serve_write_text_file(&fs, &write).is_err());
        assert!(!outside.path.join("new.txt").exists());

        // A symlink that stays inside the root is still served.
        let target = root.path.join("real");
        std::fs::create_dir_all(&target).expect("create target dir");
        std::fs::write(target.join("ok.txt"), "fine").expect("seed target file");
        let alias = root.path.join("alias");
        link_directory(&target, &alias).expect("create inner symlink");
        let response = serve_read_text_file(&fs, &read_request("alias/ok.txt", None, None))
            .expect("read through inner symlink");
        assert_eq!(response.content, "fine");
    }

    #[test]
    fn terminal_command_splits_argv_and_uses_a_shell_for_one_liners() {
        let direct = terminal_command(
            &CreateTerminalRequest::new(SessionId::new("s1"), "echo").args(vec!["hi".into()]),
        );
        let command = direct.as_std();
        assert_eq!(command.get_program().to_str(), Some("echo"));
        let args: Vec<String> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args, vec!["hi".to_string()]);

        let one_liner =
            terminal_command(&CreateTerminalRequest::new(SessionId::new("s1"), "echo hi"));
        let command = one_liner.as_std();
        let args: Vec<String> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        #[cfg(windows)]
        {
            assert_eq!(command.get_program().to_str(), Some("cmd"));
            assert_eq!(args, vec!["/C".to_string(), "echo hi".to_string()]);
        }
        #[cfg(not(windows))]
        {
            assert_eq!(command.get_program().to_str(), Some("sh"));
            assert_eq!(args, vec!["-c".to_string(), "echo hi".to_string()]);
        }
    }

    #[test]
    fn terminal_output_keeps_only_the_tail() {
        let mut output = TerminalOutput {
            bytes: Vec::new(),
            truncated: false,
            limit: 5,
        };
        output.push(b"abc");
        assert_eq!(output.bytes, b"abc".to_vec());
        assert!(!output.truncated);
        output.push(b"defg");
        assert_eq!(output.bytes, b"cdefg".to_vec());
        assert!(output.truncated);
    }

    #[tokio::test]
    async fn drain_output_keeps_only_the_tail_of_a_stream() {
        use tokio::io::AsyncWriteExt;
        let (mut writer, reader) = tokio::io::duplex(64);
        writer
            .write_all(b"hello world")
            .await
            .expect("write stream");
        drop(writer);
        let output = Arc::new(StdMutex::new(TerminalOutput {
            bytes: Vec::new(),
            truncated: false,
            limit: 5,
        }));
        drain_output(reader, Arc::clone(&output)).await;
        let output = output.lock().expect("lock output");
        assert_eq!(output.bytes, b"world".to_vec());
        assert!(output.truncated);
    }

    #[test]
    fn exit_status_from_reports_the_exit_code() {
        let status = if cfg!(windows) {
            std::process::Command::new("cmd")
                .args(["/C", "exit 3"])
                .status()
                .expect("run exit command")
        } else {
            std::process::Command::new("sh")
                .args(["-c", "exit 3"])
                .status()
                .expect("run exit command")
        };
        let exit = exit_status_from(status);
        assert_eq!(exit.exit_code, Some(3));
        assert_eq!(exit.signal, None);
    }

    #[test]
    fn map_rpc_error_carries_the_method_code_and_message() {
        let error = RpcError::new(
            agent_client_protocol::ErrorCode::new(-32002),
            "no such session",
        );
        let mapped = map_rpc_error("session/prompt", &error);
        assert_eq!(mapped.code(), agentscope_durable::ErrorCode::Invalid);
        assert!(mapped.message().contains("session/prompt rejected"));
        assert!(mapped.message().contains("-32002"));
        assert!(mapped.message().contains("no such session"));
    }

    #[test]
    fn interaction_answers_are_validated() {
        let ok = serde_json::json!({"outcome": {"outcome": "cancelled"}});
        assert!(validate_interaction_answer(&InteractionKind::Permission, &ok).is_ok());
        let bad = serde_json::json!({"nope": true});
        let error = validate_interaction_answer(&InteractionKind::Permission, &bad)
            .expect_err("malformed permission answer");
        assert_eq!(error.code(), agentscope_durable::ErrorCode::Invalid);
        assert!(error.message().contains("not valid"));

        let okay = serde_json::json!({"action": "cancel"});
        assert!(validate_interaction_answer(&InteractionKind::Elicitation, &okay).is_ok());
        let wrong = serde_json::json!({"nope": true});
        assert!(validate_interaction_answer(&InteractionKind::Elicitation, &wrong).is_err());
    }

    #[test]
    fn prompt_results_keep_their_stop_reason_and_usage() {
        let typed = prompt_result_from(PromptResponse::new(
            agent_client_protocol::v1::schema::StopReason::EndTurn,
        ));
        assert_eq!(typed.stop_reason, "end_turn");
        assert!(typed.usage.is_none());

        let raw = prompt_result_from_value(&serde_json::json!({
            "stopReason": "something_new",
            "usage": { "totalTokens": 7 }
        }));
        assert_eq!(raw.stop_reason, "something_new");
        assert_eq!(raw.usage, Some(serde_json::json!({ "totalTokens": 7 })));

        let absent = prompt_result_from_value(&serde_json::json!({}));
        assert_eq!(absent.stop_reason, "end_turn");
        assert_eq!(absent.usage, None);
    }
}
