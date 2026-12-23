//! The turn-level adapter: one durable turn is one ACP `session/prompt`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use agentscope_durable::harness_adapter::{AdapterCapabilities, HarnessAdapter, HarnessContext};
use agentscope_durable::{
    Commit, DurableError, ErrorCode, EventInput, Result, Signal, ThreadKey, TurnStatus,
    WaitCondition,
};
use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::time::Instant;

use crate::checkpoint::{interaction_key, Checkpoint, PendingInteraction, Phase};
use crate::config::{
    AcpAdapterConfig, AcpAgentProfile, FsPolicy, PermissionPolicy, TerminalPolicy, HARNESS_TYPE,
    STATE_VERSION,
};
use crate::events;
use crate::input::{
    accumulate_message, outcome_for_stop_reason, parse_prompt_input, prompt_output, Outcome,
};
use crate::recovery::{self, RecoveryAction};
use crate::transport::{
    auto_interaction_response, cancel_response, response_from_signal, AcpPeer, ClientInit,
    InteractionRequest, PeerEvent, PeerFactory, PromptHandle, PromptResult,
};

/// What a prompt left on disk when it was parked on a `Waiting` interaction.
struct Parked {
    prompt: PromptHandle,
    running: Running,
}

/// Everything a running prompt accumulates between commits.
struct Running {
    peer: Arc<dyn AcpPeer>,
    session_id: String,
    checkpoint: Checkpoint,
    pending: Option<PendingInteraction>,
    message: Vec<Value>,
    pending_events: Vec<EventInput>,
    /// The latest `usage_update`, held until the prompt ends so at most one `acp/usage` is
    /// committed per prompt and the terminal usage wins over the context watermark.
    pending_usage_update: Option<Value>,
    cancel_sent: bool,
    cancel_deadline: Option<Instant>,
}

enum InteractionAction {
    /// The interaction was answered; keep reading the prompt.
    Continue,
    /// The turn was committed as `Waiting`; the caller parks the live prompt.
    Park,
}

enum DriveEnd {
    Parked,
    Done(Result<PromptResult>),
}

struct Established {
    peer: Arc<dyn AcpPeer>,
    session_id: String,
    replaced_from: Option<String>,
}

/// The `HarnessAdapter` that drives one ACP agent turn by turn.
pub struct AcpHarnessAdapter {
    config: AcpAdapterConfig,
    factory: Arc<dyn PeerFactory>,
    parked: Mutex<HashMap<(ThreadKey, String), Parked>>,
}

impl AcpHarnessAdapter {
    /// Builds the adapter with the default stdio transport for `config.profile`.
    pub fn new(config: AcpAdapterConfig) -> Result<Self> {
        config.profile.validate()?;
        let factory = default_peer_factory(&config.profile, &config.fs, &config.terminal)?;
        Self::with_peer_factory(config, factory)
    }

    /// Builds the adapter over a caller-provided transport (tests, remote peers).
    pub fn with_peer_factory(
        config: AcpAdapterConfig,
        factory: Arc<dyn PeerFactory>,
    ) -> Result<Self> {
        config.profile.validate()?;
        Ok(Self {
            config,
            factory,
            parked: Mutex::new(HashMap::new()),
        })
    }

    /// The configuration this adapter runs with.
    pub fn config(&self) -> &AcpAdapterConfig {
        &self.config
    }

    /// The harness name a host registers this adapter under (`acp:<profile-id>`).
    pub fn harness_name(&self) -> String {
        self.config.profile.harness_name()
    }

    fn client_init(&self) -> ClientInit {
        let (fs_read, fs_write) = match &self.config.fs {
            FsPolicy::DenyAll => (false, false),
            FsPolicy::Root { read_only, .. } => (true, !*read_only),
        };
        ClientInit {
            name: self.config.client_name.clone(),
            version: self.config.client_version.clone(),
            fs_read,
            fs_write,
            terminal: matches!(self.config.terminal, TerminalPolicy::Host { .. }),
            elicitation_form: true,
            plan: true,
            session_notices: true,
            compaction: true,
        }
    }

    fn lock_parked(&self) -> std::sync::MutexGuard<'_, HashMap<(ThreadKey, String), Parked>> {
        self.parked
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn park(&self, ctx: &HarnessContext, parked: Parked) {
        self.lock_parked().insert(
            (ctx.lease.thread.clone(), ctx.lease.turn_id.clone()),
            parked,
        );
    }

    fn take_parked(&self, thread: &ThreadKey, turn_id: &str) -> Option<Parked> {
        self.lock_parked()
            .remove(&(thread.clone(), turn_id.to_string()))
    }

    fn take_stale_parked(&self, thread: &ThreadKey, keep_turn: &str) -> Vec<Parked> {
        let mut parked = self.lock_parked();
        let keys: Vec<(ThreadKey, String)> = parked
            .keys()
            .filter(|(key, turn)| key == thread && turn != keep_turn)
            .cloned()
            .collect();
        keys.into_iter()
            .filter_map(|key| parked.remove(&key))
            .collect()
    }

    /// Closes prompts parked for other turns of this thread (their turn already settled).
    async fn close_stale(&self, ctx: &HarnessContext) {
        for stale in self.take_stale_parked(&ctx.lease.thread, &ctx.lease.turn_id) {
            let _ = stale.running.peer.close().await;
        }
    }

    /// Closes prompts parked for turns that are no longer runnable (settled, gone, or owned by
    /// another profile). Runs at the start of every `execute` so abandoned `Waiting` turns never
    /// leak their connection.
    async fn reap_settled(&self, ctx: &HarnessContext) {
        let keys: Vec<(ThreadKey, String)> = {
            let parked = self.lock_parked();
            parked.keys().cloned().collect()
        };
        for key in keys {
            let settled = match ctx.backend.turn(&key.0, &key.1).await {
                Ok(turn) => turn.status.terminal(),
                Err(_) => true,
            };
            if settled {
                let taken = {
                    let mut parked = self.lock_parked();
                    parked.remove(&key)
                };
                if let Some(entry) = taken {
                    let _ = entry.running.peer.close().await;
                }
            }
        }
    }

    async fn run(&self, ctx: &HarnessContext) -> Result<()> {
        self.reap_settled(ctx).await;
        reject_steer(&ctx.frame.signals)?;
        if let Some(parked) = self.take_parked(&ctx.lease.thread, &ctx.lease.turn_id) {
            let owner_matches = parked
                .running
                .checkpoint
                .agent
                .as_deref()
                .is_none_or(|agent| agent.is_empty() || agent == self.config.profile.id);
            if owner_matches {
                return self.resume_parked(ctx, parked).await;
            }
            // A parked prompt from another profile is never resumed: its connection is closed
            // and the turn goes through the regular drift refusal below.
            let _ = parked.running.peer.close().await;
        }
        self.start_turn(ctx).await
    }

    async fn start_turn(&self, ctx: &HarnessContext) -> Result<()> {
        self.close_stale(ctx).await;
        let turn_id = ctx.lease.turn_id.clone();
        let mut checkpoint = Checkpoint::from_value(ctx.checkpoint(), &self.config.profile.id)?;

        // A checkpoint written by another profile is refused: silently binding a session to a
        // different agent would corrupt the conversation under the wrong identity.
        if let Some(agent) = checkpoint.agent() {
            if !agent.is_empty() && agent != self.config.profile.id {
                let message = format!(
                    "ACP checkpoint belongs to agent '{agent}' but this adapter is '{}'",
                    self.config.profile.id
                );
                // Forget the foreign session so the next turn starts clean under this profile
                // instead of being refused forever.
                checkpoint.agent = Some(self.config.profile.id.clone());
                checkpoint.session_id = None;
                checkpoint.prompt_key = None;
                checkpoint.pending = None;
                checkpoint.phase = Phase::New;
                let event = events::input(
                    &mut checkpoint,
                    &turn_id,
                    "agent.mismatch",
                    events::RECOVERY_REFUSED,
                    json!({ "reason": message }),
                );
                return self
                    .finish(
                        ctx,
                        &mut checkpoint,
                        TurnStatus::Failed,
                        Value::Null,
                        Some(message),
                        vec![event],
                    )
                    .await;
            }
        }

        let input = parse_prompt_input(ctx.input())?;
        // A checkpoint still naming an older turn's prompt or interaction is a leftover of a turn
        // that already settled without running this adapter again (a parked `Waiting` turn
        // cancelled by another host): it can neither be answered nor judged for this turn, so
        // only the session binding is kept.
        if checkpoint.belongs_to_other_turn(&turn_id) {
            checkpoint.settle_ready();
        }
        let action = recovery::decide(&checkpoint, self.config.prompt_replay, input.idempotent);
        if let RecoveryAction::Refuse { error } = action {
            let was_interacting = checkpoint.phase == Phase::Interacting;
            let pending_key = checkpoint
                .pending
                .as_ref()
                .map(|pending| pending.key.clone());
            let prompt_key = checkpoint.prompt_key.clone();
            checkpoint.settle_ready();
            let mut refusal = Vec::new();
            if was_interacting {
                refusal.push(events::input(
                    &mut checkpoint,
                    &turn_id,
                    "interaction.lost",
                    events::INTERACTION_LOST,
                    json!({ "key": pending_key, "reason": error }),
                ));
            }
            refusal.push(events::input(
                &mut checkpoint,
                &turn_id,
                "recovery.refused",
                events::RECOVERY_REFUSED,
                json!({ "error": error, "promptKey": prompt_key }),
            ));
            return self
                .finish(
                    ctx,
                    &mut checkpoint,
                    TurnStatus::Failed,
                    Value::Null,
                    Some(error),
                    refusal,
                )
                .await;
        }

        let Established {
            peer,
            session_id,
            replaced_from,
        } = self.establish(ctx, &mut checkpoint, action).await?;

        // Record the dispatch before sending it: a host crash from here on means the outcome is
        // unknown, and the default policy refuses instead of sending the prompt twice.
        let replay_of = if checkpoint.phase == Phase::Prompting {
            checkpoint.prompt_key.clone()
        } else {
            None
        };
        let prompt_key = make_prompt_key(&turn_id, ctx.frame.turn.revision, replay_of.as_deref());
        checkpoint.phase = Phase::Prompting;
        checkpoint.agent = Some(self.config.profile.id.clone());
        checkpoint.session_id = Some(session_id.clone());
        checkpoint.prompt_key = Some(prompt_key.clone());
        checkpoint.pending = None;

        let mut dispatch = Vec::new();
        if let Some(old) = &replaced_from {
            dispatch.push(events::input(
                &mut checkpoint,
                &turn_id,
                "session.replaced",
                events::SESSION_REPLACED,
                json!({
                    "oldSessionId": old,
                    "newSessionId": session_id,
                    "reason": if self.config.resume_from_checkpoint {
                        "agent does not support session/load"
                    } else {
                        "resume_from_checkpoint is disabled"
                    },
                }),
            ));
        }
        dispatch.push(events::input(
            &mut checkpoint,
            &turn_id,
            "prompt.dispatch",
            events::PROMPT_DISPATCH,
            json!({
                "sessionId": session_id,
                "promptKey": prompt_key,
                "mode": self.config.mode,
            }),
        ));
        if let Err(error) = self.commit_running(ctx, &checkpoint, dispatch).await {
            let _ = peer.close().await;
            return Err(error);
        }

        let meta = json!({
            "durable": {
                "thread": ctx.lease.thread,
                "turnId": turn_id,
                "promptKey": prompt_key,
            }
        });
        let handle = match peer.prompt(&session_id, input.blocks, meta).await {
            Ok(handle) => handle,
            Err(error) => {
                // The peer only answers `Err` when the request was definitely not sent: forget
                // the dispatch so the retry sends it instead of refusing an unknown outcome.
                let _ = peer.close().await;
                let mut reset = checkpoint.clone();
                reset.settle_ready();
                self.commit_running(ctx, &reset, Vec::new()).await?;
                return Err(error);
            }
        };

        let running = Running {
            peer,
            session_id,
            checkpoint,
            pending: None,
            message: Vec::new(),
            pending_events: Vec::new(),
            pending_usage_update: None,
            cancel_sent: false,
            cancel_deadline: None,
        };
        self.drive(ctx, running, handle).await
    }

    async fn establish(
        &self,
        ctx: &HarnessContext,
        checkpoint: &mut Checkpoint,
        action: RecoveryAction,
    ) -> Result<Established> {
        let _ = ctx;
        let peer = self.factory.connect().await?;
        match self.establish_on(peer.as_ref(), checkpoint, action).await {
            Ok((session_id, replaced_from)) => Ok(Established {
                peer,
                session_id,
                replaced_from,
            }),
            Err(error) => {
                let _ = peer.close().await;
                Err(error)
            }
        }
    }

    async fn establish_on(
        &self,
        peer: &dyn AcpPeer,
        checkpoint: &Checkpoint,
        action: RecoveryAction,
    ) -> Result<(String, Option<String>)> {
        let config = &self.config;
        let timeout = config.initialize_timeout;
        let capabilities = tokio::time::timeout(timeout, peer.initialize(self.client_init()))
            .await
            .map_err(|_| {
                DurableError::unavailable("ACP agent did not answer initialize in time")
            })??;
        let cwd = config
            .profile
            .cwd
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned());
        let old_session = checkpoint.session_id.clone();
        let session_id = match action {
            RecoveryAction::NewSession => {
                tokio::time::timeout(timeout, peer.new_session(cwd.as_deref()))
                    .await
                    .map_err(|_| {
                        DurableError::unavailable("ACP agent did not answer session/new in time")
                    })??
            }
            RecoveryAction::LoadSession { session_id } => {
                if config.resume_from_checkpoint && capabilities.load_session {
                    tokio::time::timeout(timeout, peer.load_session(&session_id, cwd.as_deref()))
                        .await
                        .map_err(|_| {
                            DurableError::unavailable(
                                "ACP agent did not answer session/load in time",
                            )
                        })??;
                    session_id
                } else {
                    tokio::time::timeout(timeout, peer.new_session(cwd.as_deref()))
                        .await
                        .map_err(|_| {
                            DurableError::unavailable(
                                "ACP agent did not answer session/new in time",
                            )
                        })??
                }
            }
            RecoveryAction::Refuse { error } => {
                return Err(DurableError::invalid(format!(
                    "unexpected ACP refusal action: {error}"
                )));
            }
        };
        if let Some(mode) = &config.mode {
            tokio::time::timeout(timeout, peer.set_mode(&session_id, mode))
                .await
                .map_err(|_| {
                    DurableError::unavailable("ACP agent did not answer session/set_mode in time")
                })??;
        }
        let replaced_from = old_session.filter(|old| old != &session_id);
        Ok((session_id, replaced_from))
    }

    async fn resume_parked(&self, ctx: &HarnessContext, parked: Parked) -> Result<()> {
        self.close_stale(ctx).await;
        let turn_id = ctx.lease.turn_id.clone();
        let mut running = parked.running;
        if let Some(pending) = running.pending.take() {
            let mut stray: Vec<Signal> = ctx
                .frame
                .signals
                .iter()
                .filter(|signal| signal.key != pending.key)
                .cloned()
                .collect();
            let signal = ctx
                .frame
                .signals
                .iter()
                .find(|signal| signal.key == pending.key)
                .cloned();
            match signal {
                None => {
                    // Woken without the answer: keep waiting under the same condition. Signals
                    // for other keys are consumed with a note so they cannot pile up unseen.
                    let (invalid, consumed) =
                        stray_events(&mut running.checkpoint, &turn_id, &pending.key, &mut stray);
                    running.checkpoint.pending = Some(pending.clone());
                    running.pending = Some(pending.clone());
                    let mut events = std::mem::take(&mut running.pending_events);
                    events.extend(invalid);
                    if let Err(error) = self
                        .commit_waiting(ctx, &running, pending.deadline, events, consumed)
                        .await
                    {
                        let _ = running.peer.close().await;
                        return Err(error);
                    }
                    self.park(
                        ctx,
                        Parked {
                            prompt: parked.prompt,
                            running,
                        },
                    );
                    return Ok(());
                }
                Some(signal) => {
                    let mut consumed = vec![signal.id.clone()];
                    let response = match response_from_signal(pending.kind, &signal.value) {
                        Ok(response) => response,
                        Err(error) => {
                            // A malformed answer must not spend the turn: record why it was
                            // rejected, keep the question pending and wait for a corrected one.
                            let invalid = events::input(
                                &mut running.checkpoint,
                                &turn_id,
                                "interaction.invalid",
                                events::INTERACTION_INVALID,
                                json!({
                                    "key": pending.key,
                                    "signalId": signal.id,
                                    "reason": error.message(),
                                }),
                            );
                            let (stray_invalid, stray_consumed) = stray_events(
                                &mut running.checkpoint,
                                &turn_id,
                                &pending.key,
                                &mut stray,
                            );
                            consumed.extend(stray_consumed);
                            running.checkpoint.pending = Some(pending.clone());
                            running.pending = Some(pending.clone());
                            let mut rejected = std::mem::take(&mut running.pending_events);
                            rejected.push(invalid);
                            rejected.extend(stray_invalid);
                            if let Err(error) = self
                                .commit_waiting(ctx, &running, pending.deadline, rejected, consumed)
                                .await
                            {
                                let _ = running.peer.close().await;
                                return Err(error);
                            }
                            self.park(
                                ctx,
                                Parked {
                                    prompt: parked.prompt,
                                    running,
                                },
                            );
                            return Ok(());
                        }
                    };
                    if let Err(error) = running
                        .peer
                        .respond(&pending.request_id, response.clone())
                        .await
                    {
                        let _ = running.peer.close().await;
                        let mut refused = std::mem::take(&mut running.pending_events);
                        refused.push(events::input(
                            &mut running.checkpoint,
                            &turn_id,
                            "interaction.lost",
                            events::INTERACTION_LOST,
                            json!({ "key": pending.key, "reason": error.message() }),
                        ));
                        let message =
                            format!("ACP interaction could not be answered: {}", error.message());
                        return self
                            .finish(
                                ctx,
                                &mut running.checkpoint,
                                TurnStatus::Failed,
                                Value::Null,
                                Some(message),
                                refused,
                            )
                            .await;
                    }
                    running.checkpoint.pending = None;
                    running.checkpoint.phase = Phase::Prompting;
                    let resolved = events::input(
                        &mut running.checkpoint,
                        &turn_id,
                        "permission.resolved",
                        events::PERMISSION_RESOLVED,
                        json!({
                            "policy": "ask",
                            "kind": pending.kind.as_str(),
                            "requestId": pending.request_id,
                            "toolCallId": pending.tool_call_id,
                            "response": response,
                        }),
                    );
                    let mut resolved_events = std::mem::take(&mut running.pending_events);
                    let (stray_invalid, stray_consumed) =
                        stray_events(&mut running.checkpoint, &turn_id, &pending.key, &mut stray);
                    consumed.extend(stray_consumed);
                    resolved_events.push(resolved);
                    resolved_events.extend(stray_invalid);
                    let turn = ctx
                        .backend
                        .turn(&ctx.lease.thread, &ctx.lease.turn_id)
                        .await?;
                    let mut commit = Commit::new(
                        format!("acp:resume:{turn_id}:{}", turn.revision),
                        turn.revision,
                        TurnStatus::Running,
                    );
                    commit.checkpoint = running.checkpoint.to_value();
                    commit.events = resolved_events;
                    commit.consumed_signals = consumed;
                    if let Err(error) = ctx.backend.commit(&ctx.lease, commit).await {
                        let _ = running.peer.close().await;
                        return Err(error);
                    }
                }
            }
        }
        self.drive(ctx, running, parked.prompt).await
    }

    async fn drive(
        &self,
        ctx: &HarnessContext,
        mut running: Running,
        mut handle: PromptHandle,
    ) -> Result<()> {
        let heartbeat = self.config.effective_heartbeat_interval();
        let mut next_heartbeat = Instant::now() + heartbeat;
        let mut events_open = true;

        let end = loop {
            let wake = match running.cancel_deadline {
                Some(deadline) => deadline.min(next_heartbeat),
                None => next_heartbeat,
            };
            tokio::select! {
                event = handle.events.recv(), if events_open => match event {
                    Some(PeerEvent::Update(update)) => {
                        if let Err(error) = self.on_update(ctx, &mut running, &update).await {
                            if error.code() == ErrorCode::Fenced {
                                let _ = running.peer.close().await;
                                return Err(error);
                            }
                            break DriveEnd::Done(Err(error));
                        }
                    }
                    Some(PeerEvent::Interaction(request)) => {
                        match self.on_interaction(ctx, &mut running, request).await {
                            Ok(InteractionAction::Continue) => {}
                            Ok(InteractionAction::Park) => break DriveEnd::Parked,
                            Err(error) => {
                                if error.code() == ErrorCode::Fenced {
                                    let _ = running.peer.close().await;
                                    return Err(error);
                                }
                                break DriveEnd::Done(Err(error));
                            }
                        }
                    }
                    Some(PeerEvent::ClientEffect { kind, data }) => {
                        ctx.publish(&json!({
                            "type": "acp/client_effect",
                            "kind": kind,
                            "data": data,
                        }));
                    }
                    // Closed event stream: stop polling it so the loop keeps waiting for the
                    // result and timers instead of spinning on `None`.
                    None => {
                        events_open = false;
                    }
                },
                result = &mut handle.result => {
                    let result = result
                        .map_err(|_| {
                            DurableError::unavailable("ACP peer closed before the prompt ended")
                        })
                        .and_then(|inner| inner);
                    break DriveEnd::Done(result);
                }
                _ = tokio::time::sleep_until(wake) => {
                    let now = Instant::now();
                    if let Some(deadline) = running.cancel_deadline {
                        if now >= deadline {
                            // The agent ignored `session/cancel`: drop the connection and let the
                            // runtime settle the abandoned cancel on its next tick.
                            let _ = running.peer.close().await;
                            return Ok(());
                        }
                    }
                    if now >= next_heartbeat {
                        next_heartbeat = now + heartbeat;
                        if let Err(error) = self.heartbeat(ctx, &mut running).await {
                            if error.code() == ErrorCode::Fenced {
                                return Err(error);
                            }
                            break DriveEnd::Done(Err(error));
                        }
                    }
                }
            }
        };

        match end {
            DriveEnd::Parked => {
                self.park(
                    ctx,
                    Parked {
                        prompt: handle,
                        running,
                    },
                );
                Ok(())
            }
            DriveEnd::Done(result) => {
                // Drain what was already queued before the ending so no boundary is lost.
                while let Ok(event) = handle.events.try_recv() {
                    match event {
                        PeerEvent::Update(update) => {
                            if let Err(error) = self.on_update(ctx, &mut running, &update).await {
                                let _ = running.peer.close().await;
                                return Err(error);
                            }
                        }
                        PeerEvent::Interaction(request) => {
                            // The prompt is over; no answer can be used, so deny it.
                            let _ = running
                                .peer
                                .respond(&request.request_id, cancel_response(request.kind))
                                .await;
                        }
                        PeerEvent::ClientEffect { kind, data } => {
                            ctx.publish(&json!({
                                "type": "acp/client_effect",
                                "kind": kind,
                                "data": data,
                            }));
                        }
                    }
                }
                match result {
                    Ok(prompt_result) => self.finish_prompt(ctx, &mut running, prompt_result).await,
                    Err(error) => {
                        // The outcome is unknown: no retry may resend the prompt. A local
                        // validation error (invalid wait condition, malformed input) is not an
                        // unknown outcome and keeps its own message.
                        let _ = running.peer.close().await;
                        let invalid = error.code() == ErrorCode::Invalid;
                        let message = if invalid {
                            error.message().to_string()
                        } else {
                            format!("ACP prompt outcome unknown: {}", error.message())
                        };
                        let mut refused = std::mem::take(&mut running.pending_events);
                        if !invalid {
                            refused.push(events::input(
                                &mut running.checkpoint,
                                &ctx.lease.turn_id,
                                "recovery.refused",
                                events::RECOVERY_REFUSED,
                                json!({ "error": message }),
                            ));
                        }
                        self.finish(
                            ctx,
                            &mut running.checkpoint,
                            TurnStatus::Failed,
                            Value::Null,
                            Some(message),
                            refused,
                        )
                        .await
                    }
                }
            }
        }
    }

    async fn heartbeat(&self, ctx: &HarnessContext, running: &mut Running) -> Result<()> {
        match ctx.backend.renew(&ctx.lease, self.config.lease_ttl).await {
            Ok(()) => {}
            Err(error) if error.code() == ErrorCode::Fenced => {
                let _ = running.peer.close().await;
                return Err(error);
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    turn = %ctx.lease.turn_id,
                    "renewing the ACP turn lease failed; retrying on the next heartbeat"
                );
            }
        }
        match ctx.backend.control_state(&ctx.lease).await {
            Ok(control) => {
                if control.cancellation_requested && !running.cancel_sent {
                    match running.peer.cancel(&running.session_id).await {
                        Ok(()) => {
                            running.cancel_sent = true;
                            running.cancel_deadline =
                                Some(Instant::now() + self.config.cancel_grace);
                        }
                        Err(error) => {
                            tracing::warn!(
                                %error,
                                turn = %ctx.lease.turn_id,
                                "sending ACP cancel failed; retrying on the next heartbeat"
                            );
                        }
                    }
                }
            }
            Err(error) if error.code() == ErrorCode::Fenced => {
                let _ = running.peer.close().await;
                return Err(error);
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    turn = %ctx.lease.turn_id,
                    "reading the ACP turn control state failed"
                );
            }
        }
        Ok(())
    }

    async fn on_update(
        &self,
        ctx: &HarnessContext,
        running: &mut Running,
        update: &Value,
    ) -> Result<()> {
        ctx.publish(&json!({ "type": "acp/update", "data": update }));
        accumulate_message(&mut running.message, update);
        if let Some(event_type) = events::boundary_type(update) {
            if event_type == events::USAGE {
                // Committed once at the end of the prompt (see `finish_prompt`).
                running.pending_usage_update = Some(update.clone());
                return Ok(());
            }
            let tag = event_type
                .trim_start_matches(events::EVENT_PREFIX)
                .to_string();
            let event = events::input(
                &mut running.checkpoint,
                &ctx.lease.turn_id,
                &tag,
                event_type,
                update.clone(),
            );
            running.pending_events.push(event);
            self.flush_events(ctx, running).await?;
        }
        Ok(())
    }

    async fn on_interaction(
        &self,
        ctx: &HarnessContext,
        running: &mut Running,
        request: InteractionRequest,
    ) -> Result<InteractionAction> {
        let turn_id = ctx.lease.turn_id.clone();
        if let Some(response) =
            auto_interaction_response(self.config.permission, request.kind, &request.options)
        {
            if let Err(error) = running
                .peer
                .respond(&request.request_id, response.clone())
                .await
            {
                return Err(DurableError::unavailable(format!(
                    "ACP agent could not be answered: {}",
                    error.message()
                )));
            }
            let event = events::input(
                &mut running.checkpoint,
                &turn_id,
                "permission.resolved",
                events::PERMISSION_RESOLVED,
                json!({
                    "policy": policy_label(self.config.permission),
                    "kind": request.kind.as_str(),
                    "requestId": request.request_id,
                    "toolCallId": request.tool_call_id,
                    "response": response,
                }),
            );
            running.pending_events.push(event);
            self.flush_events(ctx, running).await?;
            return Ok(InteractionAction::Continue);
        }

        // Only one interaction can be parked at a time: `drive` leaves the loop as soon as one
        // is parked, so a second ask can never see a pending interaction here.
        let id = request
            .tool_call_id
            .clone()
            .unwrap_or_else(|| request.request_id.clone());
        let key = interaction_key(&turn_id, request.kind, &id);
        let deadline = now_millis().saturating_add(
            self.config
                .interact_timeout
                .as_millis()
                .min(i64::MAX as u128) as i64,
        );
        let wait = WaitCondition::new(key.clone(), deadline)?;
        let options = if request.options.is_empty() {
            Some(request.payload.clone())
        } else {
            Some(Value::Array(request.options.clone()))
        };
        let pending = PendingInteraction {
            request_id: request.request_id.clone(),
            key: key.clone(),
            kind: request.kind,
            tool_call_id: request.tool_call_id.clone(),
            options: options.clone(),
            deadline,
        };
        running.checkpoint.phase = Phase::Interacting;
        running.checkpoint.pending = Some(pending.clone());
        running.pending = Some(pending);
        let event = events::input(
            &mut running.checkpoint,
            &turn_id,
            "interaction.requested",
            events::INTERACTION_REQUESTED,
            json!({
                "key": key,
                "kind": request.kind.as_str(),
                "requestId": request.request_id,
                "toolCallId": request.tool_call_id,
                "options": options,
                "deadline": deadline,
            }),
        );
        running.pending_events.push(event);
        let events = std::mem::take(&mut running.pending_events);
        let turn = ctx
            .backend
            .turn(&ctx.lease.thread, &ctx.lease.turn_id)
            .await?;
        let mut commit = Commit::new(
            format!("acp:wait:{turn_id}:{}", turn.revision),
            turn.revision,
            TurnStatus::Waiting,
        );
        commit.checkpoint = running.checkpoint.to_value();
        commit.events = events;
        commit.waiting = Some(wait);
        if let Err(error) = ctx.backend.commit(&ctx.lease, commit).await {
            let _ = running.peer.close().await;
            return Err(error);
        }
        Ok(InteractionAction::Park)
    }

    async fn commit_waiting(
        &self,
        ctx: &HarnessContext,
        running: &Running,
        deadline: i64,
        events: Vec<EventInput>,
        consumed_signals: Vec<String>,
    ) -> Result<()> {
        let pending = running.pending.as_ref().ok_or_else(|| {
            DurableError::invalid("ACP turn has no pending interaction to wait on")
        })?;
        let turn = ctx
            .backend
            .turn(&ctx.lease.thread, &ctx.lease.turn_id)
            .await?;
        let mut commit = Commit::new(
            format!("acp:wait:{}:{}", ctx.lease.turn_id, turn.revision),
            turn.revision,
            TurnStatus::Waiting,
        );
        commit.checkpoint = running.checkpoint.to_value();
        commit.events = events;
        commit.consumed_signals = consumed_signals;
        commit.waiting = Some(WaitCondition::new(pending.key.clone(), deadline)?);
        ctx.backend.commit(&ctx.lease, commit).await?;
        Ok(())
    }

    async fn flush_events(&self, ctx: &HarnessContext, running: &mut Running) -> Result<()> {
        if running.pending_events.is_empty() {
            return Ok(());
        }
        let events = std::mem::take(&mut running.pending_events);
        if let Err(error) = self.commit_running(ctx, &running.checkpoint, events).await {
            let _ = running.peer.close().await;
            return Err(error);
        }
        Ok(())
    }

    async fn commit_running(
        &self,
        ctx: &HarnessContext,
        checkpoint: &Checkpoint,
        events: Vec<EventInput>,
    ) -> Result<()> {
        let turn = ctx
            .backend
            .turn(&ctx.lease.thread, &ctx.lease.turn_id)
            .await?;
        let mut commit = Commit::new(
            format!(
                "acp:running:{}:{}:{}",
                ctx.lease.turn_id, turn.revision, checkpoint.seq
            ),
            turn.revision,
            TurnStatus::Running,
        );
        commit.checkpoint = checkpoint.to_value();
        commit.events = events;
        ctx.backend.commit(&ctx.lease, commit).await?;
        Ok(())
    }

    async fn finish_prompt(
        &self,
        ctx: &HarnessContext,
        running: &mut Running,
        result: PromptResult,
    ) -> Result<()> {
        let turn_id = ctx.lease.turn_id.clone();
        let stop_reason = result.stop_reason;
        let usage = result.usage;

        // A cancel the host asked for wins: the turn settles as cancelled even when the agent
        // reported another stop reason before it saw the notification.
        let outcome = if running.cancel_sent {
            Outcome::Cancelled
        } else {
            outcome_for_stop_reason(&stop_reason)
        };

        let mut terminal_events = std::mem::take(&mut running.pending_events);
        if let Some(usage) = usage.as_ref() {
            terminal_events.push(events::input(
                &mut running.checkpoint,
                &turn_id,
                "usage",
                events::USAGE,
                json!({ "stopReason": stop_reason, "usage": usage }),
            ));
        } else if let Some(update) = running.pending_usage_update.take() {
            terminal_events.push(events::input(
                &mut running.checkpoint,
                &turn_id,
                "usage",
                events::USAGE,
                update,
            ));
        }
        terminal_events.push(events::input(
            &mut running.checkpoint,
            &turn_id,
            "prompt.completed",
            events::PROMPT_COMPLETED,
            json!({
                "sessionId": running.session_id,
                "stopReason": stop_reason,
                "usage": usage,
                "cancelledByHost": running.cancel_sent,
            }),
        ));
        if !running.message.is_empty() {
            terminal_events.push(events::input(
                &mut running.checkpoint,
                &turn_id,
                "message",
                events::MESSAGE,
                json!({ "role": "agent", "content": running.message }),
            ));
        }

        let (status, output, error) = match outcome {
            Outcome::Succeeded => (
                TurnStatus::Succeeded,
                prompt_output(
                    &running.session_id,
                    &stop_reason,
                    &running.message,
                    usage.as_ref(),
                ),
                None,
            ),
            Outcome::Failed => (
                TurnStatus::Failed,
                Value::Null,
                Some("ACP agent refused the prompt (refusal)".to_string()),
            ),
            Outcome::Cancelled => (
                TurnStatus::Cancelled,
                json!({
                    "sessionId": running.session_id,
                    "stopReason": stop_reason,
                    "message": running.message,
                }),
                None,
            ),
        };
        let _ = running.peer.close().await;
        self.finish(
            ctx,
            &mut running.checkpoint,
            status,
            output,
            error,
            terminal_events,
        )
        .await
    }

    async fn finish(
        &self,
        ctx: &HarnessContext,
        checkpoint: &mut Checkpoint,
        status: TurnStatus,
        output: Value,
        error: Option<String>,
        events: Vec<EventInput>,
    ) -> Result<()> {
        checkpoint.settle_ready();
        let turn = ctx
            .backend
            .turn(&ctx.lease.thread, &ctx.lease.turn_id)
            .await?;
        if turn.status.terminal() {
            return if turn.status == status {
                Ok(())
            } else {
                Err(DurableError::conflict("Turn is already settled"))
            };
        }
        let mut commit = Commit::new(
            format!(
                "acp:end:{}:{}:{:?}",
                ctx.lease.turn_id, turn.revision, status
            ),
            turn.revision,
            status,
        );
        commit.checkpoint = checkpoint.to_value();
        commit.events = events;
        commit.output = output;
        commit.error = error;
        ctx.backend.commit(&ctx.lease, commit).await?;
        Ok(())
    }
}

#[async_trait]
impl HarnessAdapter for AcpHarnessAdapter {
    fn capabilities(&self) -> AdapterCapabilities {
        AdapterCapabilities {
            state_version: STATE_VERSION.to_string(),
            recovery_boundary: self.config.resume_from_checkpoint,
            event_delivery: true,
        }
    }

    fn harness_type(&self) -> &'static str {
        HARNESS_TYPE
    }

    fn external_tools(&self) -> bool {
        true
    }

    async fn execute(&self, ctx: &HarnessContext) -> Result<()> {
        self.run(ctx).await
    }
}

/// The transport an adapter or executor uses when none is injected.
pub(crate) fn default_peer_factory(
    profile: &AcpAgentProfile,
    fs: &FsPolicy,
    terminal: &TerminalPolicy,
) -> Result<Arc<dyn PeerFactory>> {
    #[cfg(feature = "stdio")]
    {
        Ok(Arc::new(crate::stdio::StdioPeerFactory::new(
            profile, fs, terminal,
        )?))
    }
    #[cfg(not(feature = "stdio"))]
    {
        let _ = (profile, fs, terminal);
        Err(DurableError::unavailable(
            "this build has no stdio ACP transport; pass a peer factory instead",
        ))
    }
}

fn make_prompt_key(turn_id: &str, revision: u64, replay_of: Option<&str>) -> String {
    match replay_of {
        Some(previous) => next_retry_key(previous),
        None => format!("{turn_id}:{revision}"),
    }
}

fn next_retry_key(previous: &str) -> String {
    match previous.rsplit_once("#retry") {
        Some((base, count)) => {
            let next = count.parse::<u64>().unwrap_or(1).saturating_add(1);
            format!("{base}#retry{next}")
        }
        None => format!("{previous}#retry1"),
    }
}

/// ACP has no verb for steering a prompt in flight; a steer or inject signal is refused without
/// being consumed so the host can resubmit it as the next turn.
fn reject_steer(signals: &[Signal]) -> Result<()> {
    if signals
        .iter()
        .any(|signal| matches!(signal.key.as_str(), "input:steer" | "input:inject"))
    {
        return Err(DurableError::invalid(
            "ACP prompts cannot be steered while in flight; submit a new turn instead",
        ));
    }
    Ok(())
}

/// Consumes signals that do not answer the pending interaction, noting why, so a mis-keyed
/// answer gets feedback instead of lingering on the turn.
fn stray_events(
    checkpoint: &mut Checkpoint,
    turn_id: &str,
    pending_key: &str,
    stray: &mut Vec<Signal>,
) -> (Vec<EventInput>, Vec<String>) {
    let mut events = Vec::new();
    let mut consumed = Vec::new();
    for signal in stray.drain(..) {
        consumed.push(signal.id.clone());
        events.push(events::input(
            checkpoint,
            turn_id,
            "interaction.invalid",
            events::INTERACTION_INVALID,
            json!({
                "key": pending_key,
                "signalId": signal.id,
                "reason": format!(
                    "signal key `{}` does not match the pending interaction",
                    signal.key
                ),
            }),
        ));
    }
    (events, consumed)
}

fn policy_label(policy: PermissionPolicy) -> &'static str {
    match policy {
        PermissionPolicy::Ask => "ask",
        PermissionPolicy::AutoAllow => "auto_allow",
        PermissionPolicy::AutoDeny => "auto_deny",
    }
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}
