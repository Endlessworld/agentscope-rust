//! The broker-free Hands channel: a durable command mailbox, receipts, and events.
//!
//! The Brain never calls Hands directly. It writes a command into the mailbox, Hands drains it
//! over a long-lived stream, acknowledges what it accepted, and posts the terminal result back.
//! That makes the transport a pull, not a push: a Hands host that was offline for a while still
//! finds its commands, and a reconnect never re-runs a settled effect because the ledger, not the
//! stream, is the authority.
//!
//! The mailbox is deliberately dumb: it stores commands by id and reports what a client has not
//! acknowledged yet. Admission and lease semantics stay in [`ExecutionStore`], so this module
//! never becomes a second ledger.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use agentscope_durable::execution_store::{
    DispatchState, ExecutionStore, DEFAULT_PUBLICATION_LEASE_MILLIS,
};
use agentscope_durable::executor::{Executor, ExecutorCapabilities};
use agentscope_durable::types::{ExecutionRequest, ExecutionResult, ExecutionState};
use agentscope_durable::{DurableError, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

/// What a mailbox command asks Hands to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum CommandKind {
    Execute,
    Cancel,
}

/// One unit of work in the mailbox.
///
/// `request_id` is the dedupe key: a retried publish writes the same id and the mailbox keeps one
/// entry. `sequence` is the client's ordering, so a reader can resume after a cursor.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HandsCommand {
    pub request_id: String,
    pub sequence: u64,
    pub kind: CommandKind,
    pub execution_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<ExecutionRequest>,
}

impl HandsCommand {
    pub fn execute(
        request_id: impl Into<String>,
        sequence: u64,
        request: &ExecutionRequest,
    ) -> Self {
        Self {
            request_id: request_id.into(),
            sequence,
            kind: CommandKind::Execute,
            execution_id: request.execution_id.clone(),
            request: Some(request.clone()),
        }
    }

    pub fn cancel(
        request_id: impl Into<String>,
        sequence: u64,
        execution_id: impl Into<String>,
    ) -> Self {
        Self {
            request_id: request_id.into(),
            sequence,
            kind: CommandKind::Cancel,
            execution_id: execution_id.into(),
            request: None,
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self.request_id.is_empty() {
            return Err(DurableError::invalid("command: requestId is required"));
        }
        if self.execution_id.is_empty() {
            return Err(DurableError::invalid("command: executionId is required"));
        }
        match self.kind {
            CommandKind::Execute if self.request.is_none() => Err(DurableError::invalid(
                "command: an EXECUTE carries the request",
            )),
            CommandKind::Cancel if self.request.is_some() => Err(DurableError::invalid(
                "command: a CANCEL carries no request",
            )),
            _ => Ok(()),
        }
    }
}

/// Hands' answer to one command, posted back before the effect starts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HandsReceipt {
    pub request_id: String,
    pub accepted: bool,
}

/// The terminal outcome Hands posts back to the Brain.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HandsEvent {
    pub execution_id: String,
    pub result: ExecutionResult,
}

impl HandsEvent {
    /// Only a concluded state is publishable: a `PENDING`/`RUNNING` answer belongs to the lease,
    /// not to the event channel.
    pub fn validate(&self) -> Result<()> {
        if self.result.state.concluded() {
            Ok(())
        } else {
            Err(DurableError::invalid(
                "event: only a concluded result is published",
            ))
        }
    }
}

/// A durable mailbox of commands a Hands host drains and acknowledges.
pub trait CommandMailbox: Send + Sync {
    fn push(&self, command: &HandsCommand) -> Result<()>;
    /// Commands after `after_sequence`, oldest first.
    fn commands(&self, after_sequence: u64, limit: usize) -> Result<Vec<HandsCommand>>;
    /// Hands took responsibility for `request_id`: it is no longer delivered.
    fn acknowledge(&self, request_id: &str) -> Result<()>;
}

/// The in-process mailbox; the record-backed one is the durable shape.
#[derive(Default)]
pub struct MemoryCommandMailbox {
    commands: Mutex<BTreeMap<(u64, String), HandsCommand>>,
}

impl MemoryCommandMailbox {
    pub fn new() -> Self {
        Self::default()
    }

    fn commands(&self) -> Result<std::sync::MutexGuard<'_, BTreeMap<(u64, String), HandsCommand>>> {
        self.commands
            .lock()
            .map_err(|_| DurableError::unavailable("command mailbox lock is poisoned"))
    }
}

impl CommandMailbox for MemoryCommandMailbox {
    fn push(&self, command: &HandsCommand) -> Result<()> {
        command.validate()?;
        let mut commands = self.commands()?;
        // A replay of the same request id replaces the entry instead of queueing twice.
        commands.retain(|(_, request_id), _| request_id != &command.request_id);
        commands.insert(
            (command.sequence, command.request_id.clone()),
            command.clone(),
        );
        Ok(())
    }

    fn commands(&self, after_sequence: u64, limit: usize) -> Result<Vec<HandsCommand>> {
        Ok(self
            .commands()?
            .iter()
            .filter(|((sequence, _), _)| *sequence > after_sequence)
            .take(limit)
            .map(|(_, command)| command.clone())
            .collect())
    }

    fn acknowledge(&self, request_id: &str) -> Result<()> {
        self.commands()?.retain(|(_, id), _| id != request_id);
        Ok(())
    }
}

/// A mailbox kept in the host's [`RecordStore`](agentscope_durable::store::RecordStore).
///
/// One scope holds the commands and one readiness queue holds their order, so a Brain restart
/// does not lose what it already admitted.
pub struct RecordStoreCommandMailbox {
    store: Arc<dyn agentscope_durable::store::RecordStore>,
}

impl RecordStoreCommandMailbox {
    pub const SCOPE: &'static str = "hands:mailbox";
    pub const QUEUE: &'static str = "hands:commands";

    pub fn new(store: Arc<dyn agentscope_durable::store::RecordStore>) -> Self {
        Self { store }
    }

    fn part(request_id: &str) -> String {
        format!("cmd:{request_id}")
    }
}

impl CommandMailbox for RecordStoreCommandMailbox {
    fn push(&self, command: &HandsCommand) -> Result<()> {
        command.validate()?;
        let value = serde_json::to_value(command)?;
        let payload = value.clone();
        let part = Self::part(&command.request_id);
        self.store.transaction(Self::SCOPE, &mut |txn| {
            txn.put(&part, Some(value.clone()))?;
            txn.schedule(
                Self::QUEUE,
                &command.request_id,
                command.sequence.min(i64::MAX as u64) as i64,
                Some(payload.clone()),
            )
        })
    }

    fn commands(&self, after_sequence: u64, limit: usize) -> Result<Vec<HandsCommand>> {
        let after = after_sequence.min(i64::MAX as u64) as i64;
        let due = self
            .store
            .ready(Self::QUEUE, i64::MAX, limit.saturating_mul(4).max(limit))?;
        let mut commands = Vec::new();
        for item in due {
            let Some(payload) = item.payload else {
                continue;
            };
            let command: HandsCommand = serde_json::from_value(payload)
                .map_err(|error| DurableError::invalid(format!("mailbox command: {error}")))?;
            if (command.sequence.min(i64::MAX as u64) as i64) <= after {
                continue;
            }
            commands.push(command);
            if commands.len() == limit {
                break;
            }
        }
        commands.sort_by_key(|command| command.sequence);
        Ok(commands)
    }

    fn acknowledge(&self, request_id: &str) -> Result<()> {
        let part = Self::part(request_id);
        self.store.transaction(Self::SCOPE, &mut |txn| {
            txn.put(&part, None)?;
            txn.schedule(Self::QUEUE, request_id, -1, None)
        })
    }
}

/// The mailbox plus the ledger both sides share.
///
/// A server mounts one hub per deployment: the Brain writes commands into `mailbox` and Hands
/// posts results into `ledger`, so neither side needs a direct call to the other.
#[derive(Clone)]
pub struct HandsHub {
    pub mailbox: Arc<dyn CommandMailbox>,
    pub ledger: Arc<dyn ExecutionStore>,
}

impl HandsHub {
    pub fn new(mailbox: Arc<dyn CommandMailbox>, ledger: Arc<dyn ExecutionStore>) -> Self {
        Self { mailbox, ledger }
    }

    pub fn memory(ledger: Arc<dyn ExecutionStore>) -> Self {
        Self::new(Arc::new(MemoryCommandMailbox::new()), ledger)
    }
}

/// Brain-side collection of what Hands has already acknowledged.
///
/// The mailbox itself is the durable record; this set only prevents a reconnect from re-sending
/// a command the stream already delivered in the same process lifetime.
#[derive(Default)]
pub struct Acknowledged {
    ids: Mutex<BTreeSet<String>>,
}

impl Acknowledged {
    pub fn insert(&self, request_id: &str) {
        if let Ok(mut ids) = self.ids.lock() {
            ids.insert(request_id.to_string());
        }
    }

    pub fn contains(&self, request_id: &str) -> bool {
        self.ids
            .lock()
            .map(|ids| ids.contains(request_id))
            .unwrap_or(false)
    }
}

/// Brain-side executor: publish a command into the mailbox and answer from the ledger.
///
/// `start` never runs the effect; the honest answer is `PENDING`, and the answer arrives as a
/// [`HandsEvent`] posted to the server.
pub struct SseHandsExecutor {
    mailbox: Arc<dyn CommandMailbox>,
    ledger: Arc<dyn ExecutionStore>,
    next_sequence: AtomicU64,
}

impl SseHandsExecutor {
    pub fn new(mailbox: Arc<dyn CommandMailbox>, ledger: Arc<dyn ExecutionStore>) -> Self {
        // Start the client sequence above whatever the mailbox already holds, so a restart never
        // reuses a cursor a Hands host has already passed.
        let next_sequence = mailbox
            .commands(0, 1_000)
            .map(|commands| commands.last().map_or(1, |command| command.sequence + 1))
            .unwrap_or(1);
        Self {
            mailbox,
            ledger,
            next_sequence: AtomicU64::new(next_sequence),
        }
    }

    fn sequence(&self) -> u64 {
        self.next_sequence.fetch_add(1, Ordering::SeqCst)
    }
}

fn pending(request: &ExecutionRequest) -> ExecutionResult {
    ExecutionResult {
        state: ExecutionState::Pending,
        handle: Some(request.execution_id.clone()),
        result: serde_json::Value::Null,
        error: None,
    }
}

#[async_trait]
impl Executor for SseHandsExecutor {
    fn capabilities(&self) -> ExecutorCapabilities {
        ExecutorCapabilities {
            lookup_by_execution_id: true,
            idempotent_start: true,
            cancellation: true,
        }
    }

    async fn start(&self, request: &ExecutionRequest) -> Result<ExecutionResult> {
        // Admit before publishing: an intent whose command was lost is still in the ledger, and
        // the lease is claimed by the Hands host when it drains the command.
        self.ledger.admit(std::slice::from_ref(request))?;
        let command = HandsCommand::execute(request.execution_id.clone(), self.sequence(), request);
        self.mailbox.push(&command)?;
        Ok(pending(request))
    }

    async fn query(&self, request: &ExecutionRequest) -> Result<ExecutionResult> {
        match self.ledger.get(&request.execution_id)? {
            Some(record) => match record.result {
                Some(result) => Ok(result),
                None if record.state == DispatchState::Unknown => {
                    Ok(ExecutionResult::unknown("the dispatch outcome is unknown"))
                }
                None => Ok(ExecutionResult::unknown("no result has arrived yet")),
            },
            None => Ok(ExecutionResult::unknown("the execution is not recorded")),
        }
    }

    async fn cancel(&self, request: &ExecutionRequest) -> Result<ExecutionResult> {
        let command = HandsCommand::cancel(
            format!("cancel:{}:{}", request.execution_id, self.sequence()),
            self.sequence(),
            &request.execution_id,
        );
        self.mailbox.push(&command)?;
        Ok(ExecutionResult::unknown(
            "cancellation was requested; the outcome is unknown",
        ))
    }
}

/// Hands-side: claim a command as its publication lease.
///
/// Returns `None` when the ledger already knows the execution: at-least-once delivery must not
/// produce a second effect.
pub fn claim_command(
    ledger: &dyn ExecutionStore,
    command: &HandsCommand,
) -> Result<Option<ExecutionRequest>> {
    let Some(request) = &command.request else {
        return Ok(None);
    };
    // Only an admitted-but-unsent record is claimable. A record this or another Hands host
    // already published must not run a second time.
    if ledger
        .get(&command.execution_id)?
        .is_some_and(|record| record.state != DispatchState::Pending)
    {
        return Ok(None);
    }
    ledger.admit(std::slice::from_ref(request))?;
    let Some(record) = ledger.begin(&command.execution_id, DEFAULT_PUBLICATION_LEASE_MILLIS)?
    else {
        return Ok(None);
    };
    if record.state != DispatchState::Dispatched {
        return Ok(None);
    }
    Ok(Some(request.clone()))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use agentscope_durable::execution_store::MemoryExecutionStore;
    use agentscope_durable::store::memory::InMemoryStore;
    use agentscope_durable::types::{SessionKey, ThreadKey, ToolCall};

    fn request(execution_id: &str) -> ExecutionRequest {
        ExecutionRequest::new(
            execution_id,
            ThreadKey::new(SessionKey::new("ns", "s1").expect("session"), "main").expect("thread"),
            "turn-1",
            ToolCall::new("call-1", "local", "echo", json!({"text": "hi"})).expect("call"),
        )
        .expect("request")
    }

    #[test]
    fn a_pushed_command_is_read_after_its_cursor_once() {
        for mailbox in [
            Box::new(MemoryCommandMailbox::new()) as Box<dyn CommandMailbox>,
            Box::new(RecordStoreCommandMailbox::new(Arc::new(
                InMemoryStore::new(),
            ))),
        ] {
            let first = HandsCommand::execute("req-1", 1, &request("exec-1"));
            mailbox.push(&first).expect("push");
            assert_eq!(mailbox.commands(0, 10).expect("list").len(), 1);
            assert!(mailbox.commands(1, 10).expect("list").is_empty());
            // A replay of the same request id replaces rather than duplicates.
            mailbox.push(&first).expect("push");
            assert_eq!(mailbox.commands(0, 10).expect("list").len(), 1);
            mailbox.acknowledge("req-1").expect("ack");
            assert!(mailbox.commands(0, 10).expect("list").is_empty());
        }
    }

    #[test]
    fn a_cancel_carries_no_request_and_an_execute_must() {
        let cancel = HandsCommand::cancel("req-2", 2, "exec-1");
        cancel.validate().expect("cancel");
        let mut broken = cancel.clone();
        broken.request = Some(request("exec-1"));
        assert!(broken.validate().is_err());
        let missing = HandsCommand {
            request: None,
            ..HandsCommand::execute("req-3", 3, &request("exec-1"))
        };
        assert!(missing.validate().is_err());
    }

    #[tokio::test]
    async fn a_start_publishes_a_command_and_answers_pending() {
        let mailbox: Arc<dyn CommandMailbox> = Arc::new(MemoryCommandMailbox::new());
        let ledger = Arc::new(MemoryExecutionStore::new());
        let executor = SseHandsExecutor::new(Arc::clone(&mailbox), ledger.clone());

        let result = executor.start(&request("exec-1")).await.expect("start");
        assert_eq!(result.state, ExecutionState::Pending);
        let commands = mailbox.commands(0, 10).expect("commands");
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].kind, CommandKind::Execute);
        assert_eq!(
            ledger.get("exec-1").expect("get").expect("record").state,
            DispatchState::Pending
        );
    }

    #[test]
    fn a_claimed_command_is_only_handed_out_once() {
        let mailbox = MemoryCommandMailbox::new();
        let command = HandsCommand::execute("req-1", 1, &request("exec-1"));
        mailbox.push(&command).expect("push");
        let ledger = MemoryExecutionStore::new();
        let claimed = claim_command(&ledger, &command).expect("claim");
        assert!(claimed.is_some());
        assert!(claim_command(&ledger, &command).expect("claim").is_none());
    }

    #[test]
    fn an_event_must_carry_a_concluded_result() {
        let running = HandsEvent {
            execution_id: "exec-1".into(),
            result: ExecutionResult {
                state: ExecutionState::Running,
                handle: None,
                result: json!(null),
                error: None,
            },
        };
        assert!(running.validate().is_err());
        let done = HandsEvent {
            execution_id: "exec-1".into(),
            result: ExecutionResult::succeeded(json!(null)),
        };
        done.validate().expect("terminal");
    }
}
