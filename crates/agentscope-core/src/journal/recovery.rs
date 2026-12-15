//! Explicit operator reconciliation, mirroring `SessionRecovery`.
//!
//! An action whose outcome is unknown must never be re-executed automatically. The operator
//! records what was actually found; only then can the session continue.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use super::{
    journal_error, JournalEvent, JournalProjection, SessionInbox, ThreadJournal, TurnViews,
};
use crate::message::{
    ContentBlock, MsgBuilder, MsgRole, TextBlock, ToolCallState, ToolResultBlock, ToolResultState,
    ToolUseBlock,
};

/// The reconciliation writer lease.
///
/// Closing a turn is a short operation. A long lease would keep a crashed close blocking the
/// next writer for two minutes even though its heartbeat is already gone.
const LEASE: Duration = Duration::from_secs(15);

/// How many times a reconciliation waits for the execution writer to go away.
///
/// A run holds the writer lease for its whole lifetime (renewed by its heartbeat), so a
/// cancellation that races the run's own shutdown used to fail on the first attempt and
/// leave the turn open forever. Retrying turns that race into a bounded wait.
const ACQUIRE_ATTEMPTS: usize = 1_200;

/// Delay between writer-acquisition attempts.
const ACQUIRE_RETRY_DELAY: Duration = Duration::from_millis(25);

/// Message recorded when a caller cancels a pending interaction.
pub const CANCELLED_PENDING_MESSAGE: &str = "Caller cancelled this pending interaction; external \
     side effects, if any, were not verified.";

/// Message recorded for a tool call whose outcome was never observed when a host abandons a
/// turn. It is deliberately distinct from a success: the side effects were not verified.
pub const ABANDONED_TOOL_MESSAGE: &str = "This tool call was abandoned when the interrupted turn \
     was closed; external side effects, if any, were not verified.";

/// Acquires the reconciliation writer, retrying while a run still holds the lease.
async fn acquire_writer(log: &Arc<dyn ThreadJournal>) -> crate::error::Result<super::Writer> {
    for _ in 0..ACQUIRE_ATTEMPTS {
        match log.acquire(&uuid::Uuid::new_v4().to_string(), LEASE).await {
            Ok(writer) => return Ok(writer),
            Err(error) => {
                // A busy journal is the expected case here; anything else is fatal.
                if !error.to_string().contains("active writer") {
                    return Err(error);
                }
                tokio::time::sleep(ACQUIRE_RETRY_DELAY).await;
            }
        }
    }
    Err(journal_error(
        "Session writer is still busy; the interrupted turn could not be closed",
    ))
}

/// Cancels an idle pending interaction without inventing success or replaying external work.
///
/// Each pending request for `turn_id` becomes an `interrupted` tool result, the corresponding
/// tool calls are marked finished, a checkpoint is saved and the turn is cancelled.
///
/// Refuses to run while a tool outcome is unknown: use [`reconcile`] first, or
/// [`abandon_turn`] when the host explicitly accepts the unknown outcome.
pub async fn cancel_pending(
    log: Arc<dyn ThreadJournal>,
    turn_id: &str,
) -> crate::error::Result<()> {
    close_turn(log, turn_id, false).await.map(|_| ())
}

/// Closes an unfinished turn so the session can accept a new one.
///
/// Unlike [`cancel_pending`] this also settles *unknown* tool outcomes, recording them as
/// `interrupted` (never as success) and clearing the `tool/dispatch` uncertainty. It never
/// re-executes a tool. Returns `true` when a turn was actually closed.
///
/// This is what a host calls before submitting a new prompt: an interrupted turn is not
/// terminal, so leaving it open would make every later submission wait forever.
pub async fn abandon_turn(
    log: Arc<dyn ThreadJournal>,
    turn_id: &str,
) -> crate::error::Result<bool> {
    close_turn(log, turn_id, true).await
}

async fn close_turn(
    log: Arc<dyn ThreadJournal>,
    turn_id: &str,
    resolve_uncertain: bool,
) -> crate::error::Result<bool> {
    let writer = acquire_writer(&log).await?;
    let result = close_turn_locked(&log, &writer, turn_id, resolve_uncertain).await;
    let _ = log.release(&writer).await;
    result
}

async fn close_turn_locked(
    log: &Arc<dyn ThreadJournal>,
    writer: &super::Writer,
    turn_id: &str,
    resolve_uncertain: bool,
) -> crate::error::Result<bool> {
    // Only the latest turn can be closed: an older turn has already been superseded, and
    // writing terminal facts for it would corrupt the projection's ordering assumptions.
    // Turns, projection and pending interactions come from one replay: closing a turn used to
    // walk the whole prefix three times, on exactly the path a crashed session takes.
    let (turns, projection, pending) = super::views::recovery_views(&**log).await?;
    let Some(latest) = turns.latest() else {
        // Nothing was ever admitted: there is no turn to close.
        return Ok(false);
    };
    if latest.turn_id != turn_id {
        return Ok(false);
    }
    if latest.ended() {
        // `completed` / `failed` / `cancelled`: the turn settled on its own.
        if latest.status == "cancelled" {
            reject_steering(log, turn_id).await?;
        }
        return Ok(false);
    }

    if !projection.uncertain_tool_calls.is_empty() && !resolve_uncertain {
        return Err(journal_error(
            "Reconcile uncertain tool outcomes before cancelling this interrupted turn",
        ));
    }
    let Some(mut state) = projection.restore()? else {
        return Ok(false);
    };

    let mut cancelled_ids = BTreeSet::new();
    let mut facts = Vec::new();
    let mut seq = projection.as_of_seq;
    let run = writer.owner.clone();
    let mut push = |event_type: &str,
                    payload: serde_json::Value,
                    facts: &mut Vec<JournalEvent>|
     -> crate::error::Result<()> {
        seq += 1;
        facts.push(JournalEvent::new(
            uuid::Uuid::new_v4().to_string(),
            seq,
            chrono::Utc::now().timestamp_millis(),
            event_type,
            Some(run.clone()),
            Some(turn_id.to_string()),
            true,
            payload.to_string(),
        )?);
        Ok(())
    };

    for (request_id, request) in &pending {
        if request.turn_id.as_deref() != Some(turn_id) {
            continue;
        }
        let data = request.data()?;
        let call: ToolUseBlock = match data.get("call") {
            Some(value) => serde_json::from_value(value.clone())?,
            None => continue,
        };
        cancelled_ids.insert(call.id.clone());
        let block = ToolResultBlock::new(
            &call.id,
            &call.name,
            vec![ContentBlock::Text(TextBlock::new(
                CANCELLED_PENDING_MESSAGE,
            ))],
        )
        .with_state(ToolResultState::Interrupted);
        let message = MsgBuilder::new()
            .role(MsgRole::Tool)
            .content(vec![ContentBlock::ToolResult(block)])
            .build();
        state.context_mut().push(message.clone());
        push(
            "interaction/resolved",
            serde_json::json!({
                "requestId": request_id,
                "kind": data.get("kind"),
                "status": "cancelled",
            }),
            &mut facts,
        )?;
        push(
            "tool/result",
            serde_json::json!({ "message": message, "synthetic": true }),
            &mut facts,
        )?;
    }

    // Tool calls that were dispatched but never produced a result: the host abandoned the
    // turn without knowing the outcome. Record them as `interrupted` (never success) and
    // clear their dispatch uncertainty, so the next turn can start.
    let mut abandoned_ids: BTreeSet<String> = BTreeSet::new();
    for id in &projection.uncertain_tool_calls {
        abandoned_ids.insert(id.clone());
        if cancelled_ids.contains(id) {
            // Already answered by the pending-interaction path above.
            continue;
        }
        let name = state
            .context
            .iter()
            .flat_map(|message| message.tool_use_blocks())
            .find(|call| &call.id == id)
            .map(|call| call.name.clone())
            .unwrap_or_default();
        cancelled_ids.insert(id.clone());
        let block = ToolResultBlock::new(
            id,
            &name,
            vec![ContentBlock::Text(TextBlock::new(ABANDONED_TOOL_MESSAGE))],
        )
        .with_state(ToolResultState::Interrupted);
        let message = MsgBuilder::new()
            .role(MsgRole::Tool)
            .content(vec![ContentBlock::ToolResult(block)])
            .build();
        state.context_mut().push(message.clone());
        push(
            "tool/result",
            serde_json::json!({ "message": message, "synthetic": true, "abandoned": true }),
            &mut facts,
        )?;
    }

    for message in state.context_mut().iter_mut() {
        let updated: Vec<ContentBlock> = message
            .content
            .iter()
            .map(|block| match block {
                ContentBlock::ToolUse(call) if cancelled_ids.contains(&call.id) => {
                    let mut call = call.clone();
                    call.state = ToolCallState::Finished;
                    ContentBlock::ToolUse(call)
                }
                other => other.clone(),
            })
            .collect();
        message.content = updated.into();
    }

    push(
        "state/checkpoint",
        serde_json::json!({
            "stateJson": state.to_json()?,
            "projectorVersion": 1,
            "reason": "pending_cancelled",
        }),
        &mut facts,
    )?;
    if !projection.active_runs.is_empty() || !abandoned_ids.is_empty() {
        push(
            "recovery/applied",
            serde_json::json!({
                "interruptedRuns": projection.active_runs,
                "resolvedToolCallIds": abandoned_ids,
                "reason": "caller_cancelled",
            }),
            &mut facts,
        )?;
    }
    push(
        "turn/cancelled",
        serde_json::json!({ "status": "cancelled" }),
        &mut facts,
    )?;

    log.commit(
        writer,
        &uuid::Uuid::new_v4().to_string(),
        projection.as_of_seq,
        &facts,
    )
    .await?;
    reject_steering(&log, turn_id).await?;
    Ok(true)
}

/// Rejects unapplied steering bound to a cancelled turn, so it is never silently lost.
async fn reject_steering(log: &Arc<dyn ThreadJournal>, turn_id: &str) -> crate::error::Result<()> {
    let applied = TurnViews::read(&**log).await?.applied;
    let inbox = SessionInbox::new(Arc::clone(log))?;
    let snapshot = inbox.snapshot().await?;
    for command in &snapshot.commands {
        if command.kind == "steer"
            && command.turn_id.as_deref() == Some(turn_id)
            && !applied.contains(&command.id)
            && !snapshot.rejected.contains_key(&command.id)
        {
            inbox.reject(command, "turn_cancelled").await?;
        }
    }
    Ok(())
}

/// Records every uncertain tool outcome as `interrupted`, so a session that holds a dispatch
/// without a result can be opened again.
///
/// Unlike [`cancel_pending`] and [`abandon_turn`] this does not need an unfinished turn: the
/// uncertainty may have been left by a turn that already ended (a cancelled or stopped acting
/// phase, a run that failed after dispatch) or by a process that is gone. The recorder refuses
/// any later open while one `tool/dispatch` stays unanswered, and the outcome can never arrive
/// later, so recording it as `interrupted` (never as success, never re-executed) is what lets
/// the session continue.
///
/// `message` is the text recorded as the synthetic tool result, `reason` the audit reason
/// stored on `recovery/applied`. Returns the ids that were settled; empty when nothing was
/// uncertain (in which case the journal is not written at all).
pub async fn settle_uncertain_tool_outcomes(
    log: Arc<dyn ThreadJournal>,
    message: &str,
    reason: &str,
) -> crate::error::Result<BTreeSet<String>> {
    let projection = JournalProjection::read(&*log).await?;
    if projection.uncertain_tool_calls.is_empty() {
        return Ok(BTreeSet::new());
    }
    // The name is only informational: the dispatch that left the call uncertain may predate the
    // last checkpoint, and then the restored state no longer holds the call at all.
    let names: BTreeMap<String, String> = projection
        .restore()
        .ok()
        .flatten()
        .map(|state| {
            state
                .context
                .iter()
                .flat_map(|message| message.tool_use_blocks())
                .map(|call| (call.id.clone(), call.name.clone()))
                .collect()
        })
        .unwrap_or_default();
    let mut outcomes: BTreeMap<String, ToolResultBlock> = BTreeMap::new();
    for id in &projection.uncertain_tool_calls {
        let name = names.get(id).map(String::as_str).unwrap_or("unknown");
        outcomes.insert(
            id.clone(),
            ToolResultBlock::new(id, name, vec![ContentBlock::Text(TextBlock::new(message))])
                .with_state(ToolResultState::Interrupted),
        );
    }
    reconcile(Arc::clone(&log), outcomes, reason).await?;
    Ok(projection.uncertain_tool_calls)
}

/// Records verified outcomes for exactly the uncertain tool calls, then checkpoints.
///
/// Reconciliation never executes the tools again; continuation stays explicit.
pub async fn reconcile(
    log: Arc<dyn ThreadJournal>,
    outcomes: BTreeMap<String, ToolResultBlock>,
    reason: &str,
) -> crate::error::Result<()> {
    reconcile_impl(log, outcomes, reason, false).await
}

/// Persists one independently verified outcome while other dispatches may still need evidence.
///
/// The outcome must belong to the uncertain tool calls; unlike [`reconcile`] it may be a
/// subset of them (Java `ThreadRecovery.reconcileOne`).
pub async fn reconcile_one(
    log: Arc<dyn ThreadJournal>,
    outcome: ToolResultBlock,
    reason: &str,
) -> crate::error::Result<()> {
    let Some(id) = outcome.id.clone().filter(|id| !id.is_empty()) else {
        return Err(journal_error(
            "Mismatched or suspended reconciliation result",
        ));
    };
    let mut outcomes = BTreeMap::new();
    outcomes.insert(id, outcome);
    reconcile_impl(log, outcomes, reason, true).await
}

async fn reconcile_impl(
    log: Arc<dyn ThreadJournal>,
    outcomes: BTreeMap<String, ToolResultBlock>,
    reason: &str,
    partial: bool,
) -> crate::error::Result<()> {
    if reason.trim().is_empty() {
        return Err(journal_error("A reconciliation reason is required"));
    }
    let writer = acquire_writer(&log).await?;
    let result = reconcile_locked(&log, &writer, outcomes, reason, partial).await;
    let _ = log.release(&writer).await;
    result
}

fn has_unknown_outcome(outcome: &ToolResultBlock) -> bool {
    outcome
        .execution_details()
        .is_some_and(|details| details.outcome == crate::message::ToolExecutionOutcome::Unknown)
}

async fn reconcile_locked(
    log: &Arc<dyn ThreadJournal>,
    writer: &super::Writer,
    outcomes: BTreeMap<String, ToolResultBlock>,
    reason: &str,
    partial: bool,
) -> crate::error::Result<()> {
    let projection = JournalProjection::read(&**log).await?;
    let expected: BTreeSet<String> = outcomes.keys().cloned().collect();
    let complete = projection.uncertain_tool_calls == expected;
    if !complete && !(partial && projection.uncertain_tool_calls.is_superset(&expected)) {
        return Err(journal_error("Supply exactly the unresolved tool outcomes"));
    }
    let Some(mut state) = projection.restore()? else {
        return Err(journal_error("No recoverable state baseline"));
    };

    for (id, outcome) in &outcomes {
        if outcome.id.as_deref() != Some(id.as_str())
            || outcome.is_suspended()
            || has_unknown_outcome(outcome)
        {
            return Err(journal_error(
                "Mismatched or suspended reconciliation result",
            ));
        }
    }

    let run = uuid::Uuid::new_v4().to_string();
    let mut seq = projection.as_of_seq;
    let mut facts = Vec::new();
    let mut push = |event_type: &str,
                    payload: serde_json::Value,
                    facts: &mut Vec<JournalEvent>|
     -> crate::error::Result<()> {
        seq += 1;
        facts.push(JournalEvent::new(
            uuid::Uuid::new_v4().to_string(),
            seq,
            chrono::Utc::now().timestamp_millis(),
            event_type,
            Some(run.clone()),
            None,
            true,
            payload.to_string(),
        )?);
        Ok(())
    };

    {
        let context = state.context_mut();
        let mut index = context.len();
        while index > 0 {
            index -= 1;
            if context[index].role() == MsgRole::Assistant {
                break;
            }
            let before = context[index].content().len();
            let retained: Vec<ContentBlock> = context[index]
                .content()
                .iter()
                .filter(|block| match block {
                    ContentBlock::ToolResult(result) => !result
                        .id
                        .as_deref()
                        .is_some_and(|id| outcomes.contains_key(id)),
                    _ => true,
                })
                .cloned()
                .collect();
            if retained.len() == before {
                continue;
            }
            if retained.is_empty() {
                context.remove(index);
            } else {
                *context[index].content_mut() = retained;
            }
        }
    }
    for (_, outcome) in &outcomes {
        let message = MsgBuilder::new()
            .role(MsgRole::Tool)
            .content(vec![ContentBlock::ToolResult(outcome.clone())])
            .build();
        state.context_mut().push(message.clone());
        push(
            "tool/result",
            serde_json::json!({ "message": message, "reconciled": true }),
            &mut facts,
        )?;
    }
    let interrupted_runs: Vec<String> = if complete && !outcomes.is_empty() {
        projection.active_runs.iter().cloned().collect()
    } else {
        Vec::new()
    };
    push(
        "recovery/applied",
        serde_json::json!({
            "resolvedToolCallIds": outcomes.keys().collect::<Vec<_>>(),
            "reason": reason,
            "outcomes": outcomes,
            "interruptedRuns": interrupted_runs,
        }),
        &mut facts,
    )?;
    push(
        "state/checkpoint",
        serde_json::json!({
            "stateJson": state.to_json()?,
            "projectorVersion": 1,
        }),
        &mut facts,
    )?;

    log.commit(
        writer,
        &uuid::Uuid::new_v4().to_string(),
        projection.as_of_seq,
        &facts,
    )
    .await?;
    Ok(())
}

/// Whether the tail of `state` is a settled `returnDirect` tool batch for `turn_id`.
///
/// Mirrors Java `ThreadRecovery.returnsDirectly`: every trailing tool result must have
/// completed as `Success`, the preceding assistant message must carry exactly those tool
/// calls, and every dispatch recorded for `turn_id` up to `as_of_seq` must have frozen
/// `returnDirect = true` for the call. A later dispatch for the same call without the flag
/// clears it (the journal order decides).
pub async fn returns_directly(
    log: &dyn ThreadJournal,
    as_of_seq: u64,
    turn_id: &str,
    state: &crate::state::AgentState,
) -> crate::error::Result<bool> {
    let messages = state.context();
    let mut index = messages.len();
    let mut successful: BTreeSet<String> = BTreeSet::new();
    while index > 0 && messages[index - 1].role() == MsgRole::Tool {
        index -= 1;
        for result in messages[index].tool_result_blocks() {
            if result.completed_state() != ToolResultState::Success {
                return Ok(false);
            }
            if let Some(id) = &result.id {
                successful.insert(id.clone());
            }
        }
    }
    if index == 0 {
        return Ok(false);
    }
    let calls: Vec<&ToolUseBlock> = messages[index - 1].tool_use_blocks().collect();
    if calls.is_empty() || calls.len() != successful.len() {
        return Ok(false);
    }
    let mut direct: BTreeSet<String> = BTreeSet::new();
    for event in log.scan(0, as_of_seq).await? {
        if event.event_type == "tool/dispatch" && event.turn_id.as_deref() == Some(turn_id) {
            let data = event.data()?;
            if let Some(id) = data.get("toolCallId").and_then(|value| value.as_str()) {
                if data.get("returnDirect").and_then(|value| value.as_bool()) == Some(true) {
                    direct.insert(id.to_string());
                } else {
                    direct.remove(id);
                }
            }
        }
    }
    Ok(calls
        .iter()
        .all(|call| successful.contains(&call.id) && direct.contains(&call.id)))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::journal::{
        pending_interactions, AtomicJournalStorage, AtomicThreadJournal, InvocationRecorder,
        MemoryJournalStorage, TurnViews,
    };
    use crate::message::{Msg, ToolResultBlock};

    fn journal() -> Arc<dyn ThreadJournal> {
        let storage: Arc<dyn AtomicJournalStorage> = Arc::new(MemoryJournalStorage::new());
        Arc::new(AtomicThreadJournal::new(storage, "s1"))
    }

    fn state() -> crate::state::AgentState {
        crate::state::AgentState::builder()
            .session_id("s1")
            .add_message(Msg::user("place order"))
            .build()
    }

    /// Seeds a suspended turn with one pending external-execution request.
    ///
    /// No `tool/dispatch` is recorded: the call was suspended, not started, so its outcome is
    /// known (suspended) rather than uncertain.
    async fn suspended(log: &Arc<dyn ThreadJournal>) -> InvocationRecorder {
        let recorder = InvocationRecorder::open(Arc::clone(log), Some("t1"))
            .await
            .unwrap();
        recorder.start(&[], &state()).await.unwrap();
        recorder
            .checkpoint_now(&state(), "before_model")
            .await
            .unwrap();
        let mut data = crate::event::EventData::default();
        data.fields.insert(
            "toolCalls".into(),
            serde_json::json!([ToolUseBlock::new(
                "call-1",
                "create_order",
                Default::default()
            )]),
        );
        recorder
            .observe(&crate::event::AgentEvent::RequireExternalExecution(data))
            .unwrap();
        // `observe` only buffers; commit the request so `pending_interactions` can see it.
        recorder.flush().await.unwrap();
        recorder
    }

    /// Seeds a turn whose tool call was dispatched but never produced a result.
    async fn dispatched(log: &Arc<dyn ThreadJournal>) -> InvocationRecorder {
        let recorder = suspended(log).await;
        recorder
            .record(
                "tool/dispatch",
                &serde_json::json!({ "toolCallId": "call-1" }),
            )
            .await
            .unwrap();
        recorder
    }

    #[tokio::test]
    async fn cancelling_a_pending_interaction_interrupts_the_call() {
        let log = journal();
        let recorder = suspended(&log).await;
        recorder.close().await;

        cancel_pending(Arc::clone(&log), "t1").await.unwrap();

        assert!(pending_interactions(&*log).await.unwrap().is_empty());
        let turns = TurnViews::read(&*log).await.unwrap();
        assert_eq!(turns.latest().unwrap().status, "cancelled");

        let projection = JournalProjection::read(&*log).await.unwrap();
        assert!(projection.active_runs.is_empty());
        let restored = projection.restore().unwrap().unwrap();
        let interrupted: Vec<_> = restored
            .context
            .iter()
            .flat_map(|m| m.tool_result_blocks())
            .filter(|r| r.state == ToolResultState::Interrupted)
            .collect();
        assert_eq!(interrupted.len(), 1);
        assert_eq!(interrupted[0].id.as_deref(), Some("call-1"));
    }

    #[tokio::test]
    async fn cancel_is_idempotent_and_rejects_unresolved_tool_outcomes() {
        let log = journal();
        let recorder = suspended(&log).await;
        recorder.close().await;
        cancel_pending(Arc::clone(&log), "t1").await.unwrap();
        // A second cancellation is a no-op.
        cancel_pending(Arc::clone(&log), "t1").await.unwrap();

        // A turn with an unresolved dispatch cannot be cancelled.
        let fresh = journal();
        let recorder = dispatched(&fresh).await;
        recorder.close().await;
        let err = cancel_pending(Arc::clone(&fresh), "t1").await.unwrap_err();
        assert!(err.to_string().contains("Reconcile"), "{err}");
    }

    #[tokio::test]
    async fn abandoning_settles_unknown_tool_outcomes_without_replaying_them() {
        // Regression: a run interrupted mid-tool left `tool/dispatch` unresolved, so
        // `cancel_pending` refused and the turn could never be closed. The next prompt then
        // waited forever. `abandon_turn` records the unknown outcome as `interrupted` (never
        // as success) and clears the uncertainty.
        let log = journal();
        let recorder = dispatched(&log).await;
        recorder.close().await;

        let closed = abandon_turn(Arc::clone(&log), "t1").await.unwrap();
        assert!(closed, "an open turn must report that it was closed");

        let projection = JournalProjection::read(&*log).await.unwrap();
        assert!(
            projection.uncertain_tool_calls.is_empty(),
            "{:?}",
            projection.uncertain_tool_calls
        );
        let turns = TurnViews::read(&*log).await.unwrap();
        assert_eq!(turns.latest().unwrap().status, "cancelled");
        assert!(turns.latest().unwrap().ended());

        let restored = projection.restore().unwrap().unwrap();
        let abandoned: Vec<_> = restored
            .context
            .iter()
            .flat_map(|m| m.tool_result_blocks())
            .filter(|r| r.state == ToolResultState::Interrupted)
            .collect();
        assert_eq!(abandoned.len(), 1);
        assert_eq!(abandoned[0].id.as_deref(), Some("call-1"));
    }

    #[tokio::test]
    async fn abandoning_a_settled_turn_is_a_no_op() {
        let log = journal();
        let recorder = InvocationRecorder::open(Arc::clone(&log), Some("t1"))
            .await
            .unwrap();
        recorder.start(&[], &state()).await.unwrap();
        recorder.finish(&state(), "completed").await.unwrap();

        let closed = abandon_turn(Arc::clone(&log), "t1").await.unwrap();
        assert!(!closed, "a completed turn must not be cancelled");
        let turns = TurnViews::read(&*log).await.unwrap();
        assert_eq!(turns.latest().unwrap().status, "completed");
    }

    #[tokio::test]
    async fn abandoning_waits_for_a_busy_writer_instead_of_failing() {
        // The run holds the writer lease while it unwinds; a single failed acquire used to
        // leave the turn open forever.
        let log = journal();
        let recorder = dispatched(&log).await;
        recorder.close().await;

        let held = Arc::clone(&log);
        let holder = tokio::spawn(async move {
            let writer = held
                .acquire("run-busy", Duration::from_secs(60))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(300)).await;
            held.release(&writer).await.unwrap();
        });

        tokio::time::sleep(Duration::from_millis(50)).await;
        let closed = abandon_turn(Arc::clone(&log), "t1").await.unwrap();
        assert!(closed, "the retry must succeed once the writer is released");
        holder.await.unwrap();
    }

    #[tokio::test]
    async fn cancelling_rejects_unapplied_steering_for_the_turn() {
        let log = journal();
        let recorder = suspended(&log).await;
        recorder.close().await;
        let inbox = SessionInbox::new(Arc::clone(&log)).unwrap();
        inbox
            .accept(
                &super::super::Command::new(
                    "s1",
                    "steer",
                    Some("t1".into()),
                    vec![Msg::user("guidance")],
                    vec![],
                )
                .unwrap(),
            )
            .await
            .unwrap();

        cancel_pending(Arc::clone(&log), "t1").await.unwrap();
        let snapshot = inbox.snapshot().await.unwrap();
        assert!(snapshot.rejected.contains_key("s1"));
        assert_eq!(snapshot.rejected["s1"], "turn_cancelled");
    }

    #[tokio::test]
    async fn reconciliation_requires_exactly_the_uncertain_calls() {
        let log = journal();
        let recorder = dispatched(&log).await;
        recorder.close().await;

        let mut wrong = BTreeMap::new();
        wrong.insert(
            "other".to_string(),
            ToolResultBlock::new("other", "create_order", vec![]),
        );
        let err = reconcile(Arc::clone(&log), wrong, "checked")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("exactly the unresolved"), "{err}");
    }

    #[tokio::test]
    async fn reconciliation_records_the_verified_outcome_and_clears_uncertainty() {
        let log = journal();
        // Reconciliation applies to a call that was dispatched but whose outcome is unknown.
        let recorder = dispatched(&log).await;
        recorder.close().await;

        let mut outcomes = BTreeMap::new();
        outcomes.insert(
            "call-1".to_string(),
            ToolResultBlock::new(
                "call-1",
                "create_order",
                vec![ContentBlock::Text(TextBlock::new(
                    "Order ORD-42 confirmed created",
                ))],
            )
            .with_state(ToolResultState::Success),
        );
        reconcile(Arc::clone(&log), outcomes, "Verified order-system records")
            .await
            .unwrap();

        let projection = JournalProjection::read(&*log).await.unwrap();
        assert!(projection.uncertain_tool_calls.is_empty());
        let restored = projection.restore().unwrap().unwrap();
        assert!(restored
            .context
            .iter()
            .flat_map(|m| m.tool_result_blocks())
            .any(|r| r.id.as_deref() == Some("call-1")));
    }

    #[tokio::test]
    async fn reconciliation_rejects_suspended_or_mismatched_results() {
        let log = journal();
        let recorder = dispatched(&log).await;
        recorder.close().await;

        let mut suspended = BTreeMap::new();
        suspended.insert(
            "call-1".to_string(),
            ToolResultBlock::new("call-1", "create_order", vec![])
                .with_state(ToolResultState::Suspended),
        );
        assert!(reconcile(Arc::clone(&log), suspended, "checked")
            .await
            .is_err());

        let mut mismatched = BTreeMap::new();
        mismatched.insert(
            "call-1".to_string(),
            ToolResultBlock::new("different", "create_order", vec![]),
        );
        assert!(reconcile(Arc::clone(&log), mismatched, "checked")
            .await
            .is_err());

        let mut blank = BTreeMap::new();
        blank.insert(
            "call-1".to_string(),
            ToolResultBlock::new("call-1", "create_order", vec![]),
        );
        let err = reconcile(Arc::clone(&log), blank, "  ").await.unwrap_err();
        assert!(err.to_string().contains("reason is required"), "{err}");
    }

    fn return_direct_state(
        calls: &[&str],
        results: Vec<ToolResultBlock>,
    ) -> crate::state::AgentState {
        let mut state = crate::state::AgentState::builder()
            .session_id("s1")
            .add_message(Msg::user("go"))
            .build();
        let uses: Vec<ContentBlock> = calls
            .iter()
            .map(|id| ContentBlock::ToolUse(ToolUseBlock::new(*id, "tool", Default::default())))
            .collect();
        state.context_mut().push(
            MsgBuilder::new()
                .role(MsgRole::Assistant)
                .content(uses)
                .build(),
        );
        state.context_mut().push(
            MsgBuilder::new()
                .role(MsgRole::Tool)
                .content(results.into_iter().map(ContentBlock::ToolResult).collect())
                .build(),
        );
        state
    }

    async fn record_dispatch(recorder: &InvocationRecorder, call_id: &str, direct: bool) {
        recorder
            .record(
                "tool/dispatch",
                &serde_json::json!({
                    "toolCallId": call_id,
                    "toolName": "tool",
                    "returnDirect": direct,
                }),
            )
            .await
            .unwrap();
    }

    fn success(id: &str) -> ToolResultBlock {
        ToolResultBlock::new(id, "tool", vec![ContentBlock::Text(TextBlock::new("done"))])
            .with_state(ToolResultState::Success)
    }

    #[tokio::test]
    async fn returns_directly_accepts_a_fully_direct_successful_batch() {
        let log = journal();
        let recorder = InvocationRecorder::open(Arc::clone(&log), Some("t1"))
            .await
            .unwrap();
        recorder.start(&[], &state()).await.unwrap();
        record_dispatch(&recorder, "call-1", true).await;
        record_dispatch(&recorder, "call-2", true).await;
        recorder.close().await;

        let state = return_direct_state(
            &["call-1", "call-2"],
            vec![success("call-1"), success("call-2")],
        );
        let as_of = log.head().await.unwrap().seq;
        assert!(returns_directly(&*log, as_of, "t1", &state).await.unwrap());
    }

    #[tokio::test]
    async fn returns_directly_rejects_mixed_dispatch_policies() {
        let log = journal();
        let recorder = InvocationRecorder::open(Arc::clone(&log), Some("t1"))
            .await
            .unwrap();
        recorder.start(&[], &state()).await.unwrap();
        record_dispatch(&recorder, "call-1", true).await;
        record_dispatch(&recorder, "call-2", false).await;
        recorder.close().await;

        let state = return_direct_state(
            &["call-1", "call-2"],
            vec![success("call-1"), success("call-2")],
        );
        let as_of = log.head().await.unwrap().seq;
        assert!(!returns_directly(&*log, as_of, "t1", &state).await.unwrap());
    }

    #[tokio::test]
    async fn returns_directly_rejects_an_error_result() {
        let log = journal();
        let recorder = InvocationRecorder::open(Arc::clone(&log), Some("t1"))
            .await
            .unwrap();
        recorder.start(&[], &state()).await.unwrap();
        record_dispatch(&recorder, "call-1", true).await;
        record_dispatch(&recorder, "call-2", true).await;
        recorder.close().await;

        let error = ToolResultBlock::new(
            "call-2",
            "tool",
            vec![ContentBlock::Text(TextBlock::new("[ERROR] boom"))],
        );
        let state = return_direct_state(&["call-1", "call-2"], vec![success("call-1"), error]);
        let as_of = log.head().await.unwrap().seq;
        assert!(!returns_directly(&*log, as_of, "t1", &state).await.unwrap());
    }

    #[tokio::test]
    async fn reconcile_one_accepts_a_subset_of_the_uncertain_calls() {
        let log = journal();
        let recorder = dispatched(&log).await;
        record_dispatch_unwrapped(&recorder, "call-2").await;
        recorder.close().await;

        reconcile_one(Arc::clone(&log), success("call-1"), "verified call-1")
            .await
            .unwrap();
        let projection = JournalProjection::read(&*log).await.unwrap();
        assert_eq!(
            projection.uncertain_tool_calls,
            BTreeSet::from(["call-2".to_string()])
        );
        assert!(projection
            .restore()
            .unwrap()
            .unwrap()
            .context
            .iter()
            .flat_map(|message| message.tool_result_blocks())
            .any(|result| result.id.as_deref() == Some("call-1")));

        reconcile_one(Arc::clone(&log), success("call-2"), "verified call-2")
            .await
            .unwrap();
        let projection = JournalProjection::read(&*log).await.unwrap();
        assert!(projection.uncertain_tool_calls.is_empty());
    }

    async fn record_dispatch_unwrapped(recorder: &InvocationRecorder, call_id: &str) {
        recorder
            .record(
                "tool/dispatch",
                &serde_json::json!({ "toolCallId": call_id }),
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn reconcile_one_rejects_unknown_or_non_uncertain_outcomes() {
        let log = journal();
        let recorder = dispatched(&log).await;
        recorder.close().await;

        let unknown = ToolResultBlock::new("call-1", "create_order", vec![])
            .with_state(ToolResultState::Success)
            .with_execution_details(crate::message::ToolExecutionDetails::new(
                "shell",
                crate::message::ToolExecutionOutcome::Unknown,
            ));
        assert!(reconcile_one(Arc::clone(&log), unknown, "checked")
            .await
            .is_err());

        let other = ToolResultBlock::new("other", "create_order", vec![])
            .with_state(ToolResultState::Success);
        assert!(reconcile_one(Arc::clone(&log), other, "checked")
            .await
            .is_err());

        let suspended = ToolResultBlock::new("call-1", "create_order", vec![])
            .with_state(ToolResultState::Suspended);
        assert!(reconcile_one(Arc::clone(&log), suspended, "checked")
            .await
            .is_err());
    }
}
