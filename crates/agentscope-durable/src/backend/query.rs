//! Read-side queries: turns, events, readiness, checkpoints, snapshots.

use serde_json::json;

use super::*;
use crate::backend::compact;

pub(super) fn turn(store: &dyn RecordStore, thread: &ThreadKey, turn_id: &str) -> Result<TurnView> {
    with_session_read(store, &thread.session, |txn| {
        let turn = require_turn(txn, turn_id)?;
        if turn.thread_id != thread.thread_id {
            return Err(DurableError::not_found(
                "Turn does not belong to this thread",
            ));
        }
        Ok(turn.view(thread))
    })
}

/// Writer-side view of a thread: journal position, fence state and the active turn.
pub(super) fn thread_state(store: &dyn RecordStore, thread: &ThreadKey) -> Result<ThreadStateView> {
    with_session_read(store, &thread.session, |txn| {
        let data = require_thread(txn, thread)?;
        let current = current_turn(txn, &data)?;
        Ok(ThreadStateView {
            definition: data.definition.clone(),
            status: data.status,
            journal_position: data.journal_position,
            journal_branch: data.journal_branch.clone(),
            epoch: data.epoch,
            owner: current.as_ref().and_then(|turn| turn.owner.clone()),
            lease_until: current.as_ref().map(|turn| turn.expires_at).unwrap_or(0),
            current_turn_id: current.as_ref().map(|turn| turn.turn_id.clone()),
            checkpoint_metadata: data.checkpoint_metadata.clone(),
            resource_position: data.resource_position,
        })
    })
}

/// One application-owned state of a thread, or `None` when it was never written.
///
/// Revision zero is the definition's initial value, so an unwritten state is not an error.
pub(super) fn application_state(
    store: &dyn RecordStore,
    thread: &ThreadKey,
    name: &str,
) -> Result<Option<ThreadStateStored>> {
    json::text(name, "state name")?;
    with_session_read(store, &thread.session, |txn| {
        let data = require_thread(txn, thread)?;
        Ok(data.state.get(name).cloned())
    })
}

/// Lease-free journal read: readers must not need the writer's ownership to catch up.
pub(super) fn read_journal(
    store: &dyn RecordStore,
    thread: &ThreadKey,
    after: u64,
    limit: usize,
) -> Result<Vec<Value>> {
    let limit = clamp_limit(limit)?;
    with_session_read(store, &thread.session, |txn| {
        let data = require_thread(txn, thread)?;
        if after > data.journal_position {
            return Ok(Vec::new());
        }
        let prefix = journal_prefix(&thread.thread_id, &data.journal_branch);
        // Journal parts end in their zero-padded position, so the lexical order *is* the sequence
        // order and the cursor can be a key: asking for "everything after the entry I already
        // read" then costs the page, not the history in front of it. Without the cursor every
        // page of a long journal re-walked the whole prefix — quadratic reads on the one path a
        // tick takes before it can decide anything.
        let cursor = journal_part(&thread.thread_id, &data.journal_branch, after);
        let parts = txn.keys(&prefix, Some(&cursor), limit)?;
        let entries: Vec<Value> = txn.get_all(&parts)?.into_iter().flatten().collect();
        crate::traffic::count_journal_read(entries.len());
        Ok(entries)
    })
}

pub(super) fn turns(
    store: &dyn RecordStore,
    thread: &ThreadKey,
    cursor: Option<&str>,
    limit: usize,
) -> Result<TurnPage> {
    let limit = clamp_limit(limit)?;
    with_session_read(store, &thread.session, |txn| {
        require_thread(txn, thread)?;
        let ids = queue_ids(txn, &thread.thread_id)?;
        let start = match cursor {
            Some(cursor) => {
                let index: usize = cursor
                    .parse()
                    .map_err(|_| DurableError::invalid("Invalid pagination cursor"))?;
                index + 1
            }
            None => 0,
        };
        let mut items = Vec::new();
        for (index, id) in ids.iter().enumerate().skip(start) {
            if items.len() == limit {
                return Ok(TurnPage {
                    items,
                    cursor: Some((index - 1).to_string()),
                });
            }
            let turn = require_turn(txn, id)?;
            items.push(turn.view(thread));
        }
        Ok(TurnPage {
            items,
            cursor: None,
        })
    })
}

/// The thread's message transcript, rebuilt from the committed journal.
///
/// The journal is the only durable record of the conversation: `message/user`,
/// `message/assistant`, `message/system` and `tool/result` carry the messages the loop actually
/// applied, in commit order. The projection is a pure read — it writes nothing and needs no new
/// fact — and a thread whose journal holds no message (a scope written before these facts existed,
/// or one that never ran) answers an empty page instead of an invented one.
///
/// The cursor is the journal sequence of the last returned message, so the next page starts after
/// it: paging a long conversation costs the pages walked, not the history in front of them.
pub(super) fn history(
    store: &dyn RecordStore,
    thread: &ThreadKey,
    cursor: Option<&str>,
    limit: usize,
) -> Result<HistoryPage> {
    /// A journal page is capped by the backend at 1,000 entries.
    const PAGE: usize = 1000;
    let limit = clamp_limit(limit)?;
    let mut after = match cursor {
        None | Some("") => 0,
        Some(cursor) => cursor
            .parse()
            .map_err(|_| DurableError::invalid("Invalid pagination cursor"))?,
    };
    let mut items = Vec::new();
    loop {
        let page = read_journal(store, thread, after, PAGE)?;
        if page.is_empty() {
            return Ok(HistoryPage {
                items,
                cursor: None,
            });
        }
        let full_page = page.len() == PAGE;
        for entry in page {
            let Some(sequence) = entry.get("seq").and_then(Value::as_u64) else {
                continue;
            };
            if sequence <= after {
                continue;
            }
            after = sequence;
            let Some(item) = message_item(&entry, sequence) else {
                continue;
            };
            items.push(item);
            if items.len() == limit {
                return Ok(HistoryPage {
                    items,
                    cursor: Some(sequence.to_string()),
                });
            }
        }
        // A short page is the end of the journal; a full one may have more behind it.
        if !full_page {
            return Ok(HistoryPage {
                items,
                cursor: None,
            });
        }
    }
}

/// One transcript item, or `None` for a fact that is not a message.
///
/// The payload's message is projected to what a transcript needs — who spoke and what they said —
/// instead of being handed back verbatim: the journal already holds the full [`Msg`], and a
/// reader asking for history does not need the metadata or the per-message usage again.
fn message_item(entry: &Value, sequence: u64) -> Option<Value> {
    let role = match entry.get("type").and_then(Value::as_str)? {
        "message/user" => "user",
        "message/assistant" => "assistant",
        "message/system" => "system",
        "tool/result" => "tool",
        _ => return None,
    };
    let payload = entry.get("payloadJson").and_then(Value::as_str)?;
    let payload: Value = serde_json::from_str(payload).ok()?;
    let message = payload.get("message")?;
    let turn_id = entry.get("turnId").and_then(Value::as_str);
    Some(json!({
        "seq": sequence.to_string(),
        "role": role,
        "messageId": message.get("id").cloned().unwrap_or(Value::Null),
        "content": message.get("content").cloned().unwrap_or(Value::Null),
        "timestamp": message.get("timestamp").cloned().unwrap_or(Value::Null),
        "turnId": turn_id,
    }))
}

pub(super) fn ready(
    store: &dyn RecordStore,
    selectors: &[HarnessSelector],
    limit: usize,
) -> Result<Vec<ThreadSpec>> {
    let limit = clamp_limit(limit)?;
    if selectors.is_empty() {
        return Err(DurableError::invalid("At least one selector is required"));
    }
    let now = crate::now_millis();
    let mut candidates: Vec<(i64, String, Option<serde_json::Value>)> = Vec::new();
    for selector in selectors {
        selector.validate()?;
        let queue = match (&selector.definition_version, &selector.state_version) {
            (Some(_), Some(_)) => format!("thread-version:{}", digest_of(selector)?),
            _ => format!("thread:{}", selector.harness),
        };
        for item in store.ready(&queue, now, limit)? {
            candidates.push((item.ready_at, item.work_id, item.payload));
        }
    }
    candidates.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
    // The identity, not the work id, decides whether two entries are the same work: one thread is
    // listed under its harness queue and under its versioned twin, and a record written before the
    // work id carried the session kept the bare thread id. Deduplicating on the id alone would
    // hand the same thread to two ticks.
    let mut seen = std::collections::BTreeSet::new();
    let mut selected = Vec::new();
    for (_, _, payload) in candidates {
        let Some(payload) = payload else { continue };
        let definition: ThreadSpec = serde_json::from_value(payload)?;
        let identity = (
            definition.key.session.storage_key(),
            definition.key.thread_id.clone(),
        );
        if !seen.insert(identity) {
            continue;
        }
        selected.push(definition);
        if selected.len() == limit {
            break;
        }
    }
    Ok(selected)
}

pub(super) fn checkpoints(
    store: &dyn RecordStore,
    thread: &ThreadKey,
    after: u64,
    limit: usize,
) -> Result<Vec<u64>> {
    let limit = clamp_limit(limit)?;
    with_session_read(store, &thread.session, |txn| {
        require_thread(txn, thread)?;
        let prefix = checkpoint_history_prefix(&thread.thread_id);
        let mut positions = Vec::new();
        // The cursor is a position, and positions are the tail of the key in order: the walk
        // starts at the one the caller already read and stops as soon as the page is full,
        // instead of reading a fixed ten thousand keys and truncating them.
        let from = checkpoint_history_part(&thread.thread_id, after);
        scan_keys(txn, &prefix, Some(&from), |_txn, part| {
            let Some(position) = part
                .rsplit(':')
                .next()
                .and_then(|value| value.parse::<u64>().ok())
            else {
                return Ok(true);
            };
            if position > after {
                positions.push(position);
            }
            Ok(positions.len() < limit)
        })?;
        positions.sort_unstable();
        positions.truncate(limit);
        Ok(positions)
    })
}

pub(super) fn checkpoint_history(
    store: &dyn RecordStore,
    thread: &ThreadKey,
    after: u64,
    limit: usize,
) -> Result<Vec<CheckpointCandidate>> {
    let limit = clamp_limit(limit)?;
    with_session_read(store, &thread.session, |txn| {
        let data = require_thread(txn, thread)?;
        let prefix = checkpoint_history_prefix(&thread.thread_id);
        let mut positions = Vec::new();
        let from = checkpoint_history_part(&thread.thread_id, after);
        scan_keys(txn, &prefix, Some(&from), |_txn, part| {
            let Some(position) = part
                .rsplit(':')
                .next()
                .and_then(|value| value.parse::<u64>().ok())
            else {
                return Ok(true);
            };
            if position > after {
                positions.push(position);
            }
            Ok(positions.len() < limit)
        })?;
        positions.sort_unstable();
        positions.truncate(limit);
        let mut candidates = Vec::with_capacity(positions.len());
        for position in positions {
            let record = load_json::<CheckpointRecord>(
                txn,
                &checkpoint_history_part(&thread.thread_id, position),
            )?
            .ok_or_else(|| DurableError::not_found("Checkpoint does not exist"))?;
            let settled = record.settled;
            let eligibility = if !settled {
                CheckpointEligibility::Unsettled
            } else if !record.metadata.matches(&data.definition) {
                CheckpointEligibility::IncompatibleBinding
            } else {
                CheckpointEligibility::Candidate
            };
            candidates.push(CheckpointCandidate {
                metadata: record.metadata,
                settled,
                eligibility,
                position,
                journal_position: record.journal_position,
                branch: record.branch,
            });
        }
        Ok(candidates)
    })
}

pub(super) fn checkpoint(
    store: &dyn RecordStore,
    thread: &ThreadKey,
    position: u64,
) -> Result<CheckpointView> {
    with_session_read(store, &thread.session, |txn| {
        let data = require_thread(txn, thread)?;
        let record = load_json::<CheckpointRecord>(
            txn,
            &checkpoint_history_part(&thread.thread_id, position),
        )?
        .ok_or_else(|| DurableError::not_found("Checkpoint does not exist"))?;
        let checkpoint = checkpoint_state(txn, &thread.thread_id, &record)?;
        Ok(CheckpointView {
            definition: data.definition,
            metadata: record.metadata,
            checkpoint,
            journal_position: record.journal_position,
            branch: record.branch,
            position,
            settled: record.settled,
        })
    })
}

pub(super) fn events(
    store: &dyn RecordStore,
    session: &SessionKey,
    cursor: Option<&str>,
    limit: usize,
) -> Result<EventPage> {
    let limit = clamp_limit(limit)?;
    with_session_read(store, session, |txn| {
        let state = require_state(txn)?;
        let position = match cursor {
            // No cursor means "from the retained start": a session that pruned its oldest events
            // must still be readable from the beginning of what is left, instead of answering
            // `cursor_expired` to its own first read.
            None | Some("") => state.retained_after,
            Some(cursor) => parse_cursor(&state, cursor)?,
        };
        if position < state.retained_after {
            return Err(DurableError::cursor_expired(
                "Cursor expired; load a snapshot",
            ));
        }
        let mut items = Vec::new();
        let mut last = position;
        for sequence in position + 1..=state.sequence {
            if items.len() == limit {
                break;
            }
            if let Some(event) = load_json::<PublicEvent>(txn, &event_part(sequence))? {
                items.push(event);
                last = sequence;
            }
        }
        Ok(EventPage {
            events: items,
            cursor: Some(cursor_of(&state, last)),
            high_watermark: Some(cursor_of(&state, state.sequence)),
            scanned_sequence: Some(last.to_string()),
            high_watermark_sequence: Some(state.sequence.to_string()),
        })
    })
}

/// Durable usage derived from committed model calls and reported tool usage.
///
/// The scope must name its parents: a turn requires a thread, a run requires a turn. A scope
/// without a thread aggregates every thread registered in the session, matching Java's session
/// wide usage view.
pub(super) fn usage(
    store: &dyn RecordStore,
    session: &SessionKey,
    thread_id: Option<&str>,
    turn_id: Option<&str>,
    run_id: Option<&str>,
    include_tools: bool,
) -> Result<DurableUsage> {
    if (thread_id.is_none() && turn_id.is_some()) || (turn_id.is_none() && run_id.is_some()) {
        return Err(DurableError::invalid("Usage scope is missing its parent"));
    }
    for (value, name) in [
        (thread_id, "threadId"),
        (turn_id, "turnId"),
        (run_id, "runId"),
    ] {
        if let Some(value) = value {
            json::text(value, name)?;
        }
    }
    with_session_read(store, session, |txn| {
        let mut aggregate = UsageAccumulator::new();
        if let Some(thread_id) = thread_id {
            let thread = ThreadKey::new(session.clone(), thread_id.to_string())?;
            let data = require_thread(txn, &thread)?;
            collect_thread_usage(txn, &data, turn_id, run_id, include_tools, &mut aggregate)?;
        } else {
            let mut threads = Vec::new();
            scan_keys(txn, &thread_prefix(), None, |txn, part| {
                if let Some(data) = load_json::<ThreadData>(txn, part)? {
                    threads.push(data);
                }
                Ok(true)
            })?;
            for data in &threads {
                collect_thread_usage(txn, data, None, None, include_tools, &mut aggregate)?;
            }
        }
        Ok(aggregate.snapshot())
    })
}

fn collect_thread_usage(
    txn: &mut dyn Txn,
    thread: &ThreadData,
    turn_id: Option<&str>,
    run_id: Option<&str>,
    include_tools: bool,
    aggregate: &mut UsageAccumulator,
) -> Result<()> {
    let thread_id = &thread.definition.key.thread_id;
    let key = &thread.definition.key;
    let turn_ids: Vec<String> = match turn_id {
        Some(turn_id) => {
            let turn = require_turn(txn, turn_id)?;
            if turn.thread_id != thread_id.as_str() {
                return Err(DurableError::not_found(
                    "Turn does not belong to this thread",
                ));
            }
            vec![turn_id.to_string()]
        }
        None => queue_ids(txn, thread_id)?,
    };
    for turn_id in turn_ids {
        let turn = require_turn(txn, &turn_id)?;
        collect_turn_usage(key, &turn, run_id, include_tools, aggregate)?;
    }
    Ok(())
}

fn collect_turn_usage(
    thread: &ThreadKey,
    turn: &TurnData,
    run_id: Option<&str>,
    include_tools: bool,
    aggregate: &mut UsageAccumulator,
) -> Result<()> {
    if let Some(run_id) = run_id {
        if !turn.runs.contains_key(run_id) {
            return Err(DurableError::not_found("Run does not exist"));
        }
    }
    for call_id in &turn.model_call_order {
        let Some(call) = turn.model_calls.get(call_id) else {
            continue;
        };
        let view = call.view(thread, &turn.turn_id);
        if let Some(run_id) = run_id {
            let matches = match &view.run_id {
                Some(call_run) => call_run == run_id,
                None => turn.last_run_id.as_deref() == Some(run_id),
            };
            if !matches {
                continue;
            }
        }
        aggregate.model(&view)?;
    }
    if include_tools {
        for execution_id in &turn.tool_order {
            let Some(tool) = turn.tools.get(execution_id) else {
                continue;
            };
            if let Some(run_id) = run_id {
                let matches = tool
                    .request
                    .call
                    .origin
                    .as_ref()
                    .is_some_and(|origin| origin.run_id == run_id);
                if !matches {
                    continue;
                }
            }
            let reported = tool
                .result
                .as_ref()
                .and_then(|result| result.result.get("usage"))
                .and_then(|value| {
                    let parsed = match serde_json::from_value::<TokenUsage>(value.clone()) {
                        Ok(usage) => usage,
                        Err(error) => {
                            tracing::warn!(
                                %error,
                                execution = %execution_id,
                                "ignoring malformed tool usage"
                            );
                            return None;
                        }
                    };
                    match parsed.validate() {
                        Ok(()) => Some(parsed),
                        Err(error) => {
                            tracing::warn!(
                                %error,
                                execution = %execution_id,
                                "ignoring malformed tool usage"
                            );
                            None
                        }
                    }
                });
            aggregate.tool(execution_id, &tool.request.call.name, reported.as_ref())?;
        }
    }
    Ok(())
}

/// Read-only relations observed at one committed revision of a turn.
pub(super) fn task_graph(
    store: &dyn RecordStore,
    thread: &ThreadKey,
    turn_id: &str,
) -> Result<TurnTaskGraph> {
    json::text(turn_id, "turnId")?;
    with_session_read(store, &thread.session, |txn| {
        require_thread(txn, thread)?;
        let turn = require_turn(txn, turn_id)?;
        if turn.thread_id != thread.thread_id {
            return Err(DurableError::not_found(
                "Turn does not belong to this thread",
            ));
        }
        let runs: Vec<RunView> = turn
            .run_order
            .iter()
            .filter_map(|id| turn.runs.get(id).cloned())
            .collect();
        let steps: Vec<StepView> = turn
            .step_order
            .iter()
            .filter_map(|id| turn.steps.get(id).cloned())
            .collect();
        let origin_run = turn
            .last_run_id
            .clone()
            .or_else(|| turn.run_order.last().cloned());
        let mut models = Vec::new();
        for call_id in &turn.model_call_order {
            let Some(call) = turn.model_calls.get(call_id) else {
                continue;
            };
            let view = call.view(thread, &turn.turn_id);
            let Some(run_id) = view.run_id.clone().or_else(|| origin_run.clone()) else {
                continue;
            };
            models.push(TurnTaskGraphModel {
                id: call_id.clone(),
                origin: RunStepRef::new(run_id, call.step_id.clone())?,
                status: call.status,
            });
        }
        let mut tools = Vec::new();
        for execution_id in &turn.tool_order {
            let Some(tool) = turn.tools.get(execution_id) else {
                continue;
            };
            let status = match &tool.result {
                Some(result) => match result.state {
                    ExecutionState::Pending => ToolExecutionStatus::Requested,
                    ExecutionState::Running => ToolExecutionStatus::Running,
                    ExecutionState::Succeeded => ToolExecutionStatus::Succeeded,
                    ExecutionState::Failed => ToolExecutionStatus::Failed,
                    ExecutionState::Cancelled => ToolExecutionStatus::Cancelled,
                    ExecutionState::Unknown | ExecutionState::NotFound => {
                        ToolExecutionStatus::Unknown
                    }
                },
                None if tool.attempted => ToolExecutionStatus::Dispatched,
                None => ToolExecutionStatus::Requested,
            };
            let phase = turn.phases.get(&tool.request.call.call_id);
            tools.push(TurnTaskGraphTool {
                call_id: tool.request.call.call_id.clone(),
                name: Some(tool.request.call.name.clone()),
                execution_id: Some(tool.request.execution_id.clone()),
                status,
                origin: tool.request.call.origin.clone(),
                applied: tool.applied,
                applied_at: tool.applied_at.clone(),
                phase: phase.map(|entry| entry.phase.clone()),
                waiting: phase
                    .and_then(|entry| entry.waiting.as_ref())
                    .and_then(|waiting| serde_json::to_value(waiting).ok()),
                child: tool.delegation.clone(),
                parent_call_id: tool.request.call.parent_call_id.clone(),
            });
        }
        tools.sort_by(|left, right| left.call_id.cmp(&right.call_id));
        Ok(TurnTaskGraph {
            turn: turn.view(thread),
            blockers: Vec::new(),
            runs,
            steps,
            models,
            tools,
        })
    })
}

/// Drops the oldest public events, keeping the newest `keep_newest`.
///
/// The watermark is what makes this safe to expose: a client that asks for a cursor below it is
/// told to load a snapshot instead of being handed a silent gap. The `event-id` markers stay, so
/// replaying a pruned commit is a no-op rather than re-appending the event.
pub(super) fn prune_events(
    store: &dyn RecordStore,
    session: &SessionKey,
    keep_newest: u64,
) -> Result<u64> {
    with_session(store, session, |txn| {
        let mut state = require_state(txn)?;
        let dropped = compact::prune(txn, &mut state, keep_newest)?;
        if dropped > 0 {
            // An explicit prune is a trim as well: let the next commit record the size it left, so
            // the automatic trim is not evaluated against a size the scope no longer has.
            state.compact_pending = true;
            save_state(txn, &state)?;
        }
        Ok(dropped)
    })
}

pub(super) fn snapshot(store: &dyn RecordStore, session: &SessionKey) -> Result<Snapshot> {
    with_session_read(store, session, |txn| {
        let state = require_state(txn)?;
        let mut turns = Vec::new();
        // Paged: a snapshot asks for every turn a session ever admitted, so the walk has no
        // limit — but it also must not be truncated at a fixed count.
        scan_keys(txn, &turn_order_prefix(), None, |txn, part| {
            let Some(turn_id) = load_json::<String>(txn, part)? else {
                return Ok(true);
            };
            let turn = require_turn(txn, &turn_id)?;
            let thread = require_thread(
                txn,
                &ThreadKey::new(session.clone(), turn.thread_id.clone())?,
            )?;
            turns.push(turn.view(&thread.definition.key));
            Ok(true)
        })?;
        Ok(Snapshot {
            session: state.session.key.clone(),
            turns,
            projection: json!({}),
            sequence: state.sequence.to_string(),
            cursor: cursor_of(&state, state.sequence),
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SessionBackend;
    use std::time::Duration;

    fn tokens(input: Option<i64>, output: Option<i64>) -> TokenUsage {
        TokenUsage {
            input_tokens: input,
            output_tokens: output,
            details: Default::default(),
        }
    }

    fn request(
        attempt: i32,
        provider: &str,
        usage: Option<TokenUsage>,
        complete: bool,
    ) -> ModelRequestView {
        ModelRequestView {
            request_id: format!("req-{attempt}"),
            attempt,
            provider: provider.to_string(),
            status: ModelStatus::Completed,
            started_at: 0,
            ended_at: Some(10),
            duration_millis: Some(10),
            usage,
            usage_complete: complete,
            collecting: false,
            error_type: None,
        }
    }

    fn model_call(
        id: &str,
        model: &str,
        purpose: &str,
        requests: Vec<ModelRequestView>,
        usage: Option<TokenUsage>,
        complete: bool,
    ) -> ModelCallView {
        let session = SessionKey::new("ns", "s1").expect("session key");
        let thread = ThreadKey::new(session, "main").expect("thread key");
        ModelCallView {
            thread,
            turn_id: "turn-1".to_string(),
            run_id: None,
            step_id: None,
            model_call_id: id.to_string(),
            model: Some(model.to_string()),
            purpose: Some(purpose.to_string()),
            iteration: Some(0),
            started_at: 0,
            ended_at: Some(10),
            duration_millis: Some(10),
            status: ModelStatus::Completed,
            observation: ModelObservation::ModelCall,
            usage,
            usage_complete: complete,
            collecting: false,
            requests,
        }
    }

    #[test]
    fn usage_aggregates_by_provider_and_model() -> Result<()> {
        let mut aggregate = UsageAccumulator::new();
        let first = model_call(
            "call-1",
            "gpt-4",
            "REASONING",
            vec![
                request(1, "openai", Some(tokens(Some(10), Some(5))), true),
                request(2, "backup", Some(tokens(Some(2), Some(1))), true),
            ],
            Some(tokens(Some(10), Some(5))),
            true,
        );
        aggregate.model(&first)?;
        let second = model_call(
            "call-2",
            "claude",
            "ACTING",
            vec![request(
                1,
                "anthropic",
                Some(tokens(Some(4), Some(3))),
                true,
            )],
            Some(tokens(Some(4), Some(3))),
            true,
        );
        aggregate.model(&second)?;
        let snapshot = aggregate.snapshot();
        assert_eq!(snapshot.total.calls, 2);
        assert_eq!(snapshot.total.requests, 3);
        assert_eq!(snapshot.total.retries, 1);
        assert_eq!(snapshot.total.tokens, tokens(Some(14), Some(8)));
        assert_eq!(snapshot.total.known_tokens(), 22);
        assert!(snapshot.total.complete);
        assert_eq!(snapshot.models.len(), 3);
        let openai = snapshot
            .models
            .iter()
            .find(|model| model.provider.as_deref() == Some("openai"))
            .expect("openai bucket");
        assert_eq!(openai.model.as_deref(), Some("gpt-4"));
        assert_eq!(openai.purpose.as_deref(), Some("REASONING"));
        assert_eq!(openai.usage.calls, 1);
        assert_eq!(openai.usage.requests, 1);
        assert_eq!(openai.usage.retries, 0);
        assert_eq!(openai.usage.tokens, tokens(Some(10), Some(5)));
        let backup = snapshot
            .models
            .iter()
            .find(|model| model.provider.as_deref() == Some("backup"))
            .expect("backup bucket");
        assert_eq!(
            backup.usage.calls, 0,
            "only the first attempt owns the call"
        );
        assert_eq!(backup.usage.requests, 1);
        assert_eq!(backup.usage.retries, 1);
        assert!(backup.usage.complete);
        let anthropic = snapshot
            .models
            .iter()
            .find(|model| model.provider.as_deref() == Some("anthropic"))
            .expect("anthropic bucket");
        assert_eq!(anthropic.model.as_deref(), Some("claude"));
        assert_eq!(anthropic.purpose.as_deref(), Some("ACTING"));
        assert_eq!(anthropic.usage.calls, 1);
        assert_eq!(anthropic.usage.requests, 1);
        assert_eq!(anthropic.usage.tokens, tokens(Some(4), Some(3)));
        Ok(())
    }

    #[test]
    fn a_request_without_usage_makes_complete_false() -> Result<()> {
        let mut aggregate = UsageAccumulator::new();
        let call = model_call(
            "call-1",
            "gpt-4",
            "REASONING",
            vec![request(1, "openai", None, false)],
            Some(tokens(Some(7), None)),
            true,
        );
        aggregate.model(&call)?;
        let snapshot = aggregate.snapshot();
        assert!(!snapshot.total.complete);
        assert_eq!(snapshot.total.tokens, tokens(Some(7), None));
        assert_eq!(snapshot.total.known_tokens(), 7);
        assert_eq!(snapshot.models.len(), 1);
        assert!(!snapshot.models[0].usage.complete);
        assert_eq!(snapshot.models[0].usage.tokens, TokenUsage::default());
        Ok(())
    }

    #[test]
    fn collecting_counts_a_call_once() -> Result<()> {
        let mut aggregate = UsageAccumulator::new();
        let normal = model_call(
            "call-1",
            "gpt-4",
            "REASONING",
            vec![request(1, "openai", Some(tokens(Some(10), Some(5))), true)],
            Some(tokens(Some(10), Some(5))),
            true,
        );
        aggregate.model(&normal)?;
        let mut collecting = model_call(
            "call-2",
            "gpt-4",
            "REASONING",
            vec![request(1, "openai", Some(tokens(Some(3), Some(2))), true)],
            Some(tokens(Some(3), Some(2))),
            true,
        );
        collecting.collecting = true;
        collecting.requests[0].collecting = true;
        aggregate.model(&collecting)?;
        aggregate.model(&collecting)?;
        let snapshot = aggregate.snapshot();
        assert_eq!(
            snapshot.total.calls, 1,
            "a collecting call adds usage without another call"
        );
        assert_eq!(snapshot.total.requests, 2);
        assert_eq!(snapshot.total.tokens, tokens(Some(13), Some(7)));
        assert_eq!(snapshot.models.len(), 1);
        assert_eq!(snapshot.models[0].usage.calls, 1);
        assert_eq!(snapshot.models[0].usage.requests, 2);
        assert_eq!(snapshot.models[0].usage.tokens, tokens(Some(13), Some(7)));
        Ok(())
    }

    #[test]
    fn tool_usage_counts_each_call_once_and_only_reported_usage() -> Result<()> {
        let mut aggregate = UsageAccumulator::new();
        aggregate.tool("exec-1", "web_search", Some(&tokens(Some(5), Some(1))))?;
        aggregate.tool("exec-1", "web_search", Some(&tokens(Some(5), Some(1))))?;
        aggregate.tool("exec-2", "web_search", None)?;
        let snapshot = aggregate.snapshot();
        let tool = snapshot.tools.get("web_search").expect("tool bucket");
        assert_eq!(tool.calls, 2);
        assert_eq!(tool.reports, 1);
        assert_eq!(tool.tokens, tokens(Some(5), Some(1)));
        Ok(())
    }

    #[tokio::test]
    async fn backend_usage_and_task_graph_read_committed_calls() -> Result<()> {
        let backend = TxnBackend::in_memory();
        let session = SessionKey::new("ns", "s1").expect("session key");
        let binding = ThreadBinding::new("harness", "def-1", "state-1").expect("binding");
        backend
            .create(SessionSpec {
                key: session.clone(),
                primary_binding: binding,
                metadata: serde_json::json!({}),
            })
            .await?;
        let thread = ThreadKey::new(session.clone(), "main").expect("thread key");
        let receipt = backend
            .submit(&thread, "req-1", serde_json::json!({}))
            .await?;
        let lease = backend
            .claim(&thread, "owner", Duration::from_secs(30))
            .await?
            .expect("claimable turn");
        let run = backend.prepare_run(&lease, "invoke-1").await?;
        let frame = backend.frame(&lease).await?;
        let mut commit = Commit::new("commit-1", frame.turn.revision, TurnStatus::Running);
        commit.model_calls.push(ModelCallChange {
            model_call_id: "call-1".to_string(),
            status: ModelStatus::Completed,
            model: Some("gpt-4".to_string()),
            purpose: Some("REASONING".to_string()),
            iteration: Some(0),
            step_id: Some("step-1".to_string()),
            provider: Some("openai".to_string()),
            usage: Some(tokens(Some(10), Some(5))),
            usage_complete: true,
            error_type: None,
        });
        backend.commit(&lease, commit).await?;

        let usage = backend
            .usage(&session, Some("main"), Some(&receipt.turn_id), None, false)
            .await?;
        assert_eq!(usage.total.calls, 1);
        assert_eq!(usage.total.requests, 1);
        assert_eq!(usage.total.retries, 0);
        assert_eq!(usage.total.tokens, tokens(Some(10), Some(5)));
        assert!(usage.total.complete);
        assert_eq!(usage.models.len(), 1);
        assert_eq!(usage.models[0].provider.as_deref(), Some("openai"));
        assert_eq!(usage.models[0].model.as_deref(), Some("gpt-4"));
        assert_eq!(usage.models[0].purpose.as_deref(), Some("REASONING"));
        assert!(usage.tools.is_empty());

        let scoped = backend
            .usage(
                &session,
                Some("main"),
                Some(&receipt.turn_id),
                Some(&run.run_id),
                false,
            )
            .await?;
        assert_eq!(scoped, usage);
        let whole = backend.usage(&session, None, None, None, true).await?;
        assert_eq!(whole, usage);
        let error = backend
            .usage(&session, None, Some(&receipt.turn_id), None, false)
            .await
            .expect_err("usage scope requires its parent");
        assert_eq!(error.code(), crate::ErrorCode::Invalid);

        let graph = backend.task_graph(&thread, &receipt.turn_id).await?;
        assert_eq!(graph.turn.turn_id, receipt.turn_id);
        assert_eq!(graph.runs.len(), 1);
        assert_eq!(graph.models.len(), 1);
        assert_eq!(graph.models[0].id, "call-1");
        assert_eq!(graph.models[0].origin.run_id, run.run_id);
        assert_eq!(graph.models[0].origin.step_id.as_deref(), Some("step-1"));
        assert_eq!(graph.models[0].status, ModelStatus::Completed);
        assert!(graph.tools.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn malformed_tool_usage_is_ignored_by_the_usage_query() -> Result<()> {
        let backend = TxnBackend::in_memory();
        let session = SessionKey::new("ns", "s1").expect("session key");
        let binding = ThreadBinding::new("harness", "def-1", "state-1").expect("binding");
        backend
            .create(SessionSpec {
                key: session.clone(),
                primary_binding: binding,
                metadata: serde_json::json!({}),
            })
            .await?;
        let thread = ThreadKey::new(session.clone(), "main").expect("thread key");
        let receipt = backend
            .submit(&thread, "req-1", serde_json::json!({}))
            .await?;
        let lease = backend
            .claim(&thread, "owner", Duration::from_secs(30))
            .await?
            .expect("claimable turn");
        let frame = backend.frame(&lease).await?;
        let mut intent = Commit::new("commit-tools", frame.turn.revision, TurnStatus::Running);
        intent.tools = vec![
            ToolCall::new("call-bad", "local", "search", serde_json::json!({}))?,
            ToolCall::new("call-negative", "local", "search", serde_json::json!({}))?,
            ToolCall::new("call-good", "local", "search", serde_json::json!({}))?,
        ];
        backend.commit(&lease, intent).await?;
        let frame = backend.frame(&lease).await?;
        let executions: Vec<String> = frame
            .tools
            .iter()
            .map(|tool| tool.request.execution_id.clone())
            .collect();
        for execution_id in &executions {
            backend.begin_dispatch(&lease, execution_id).await?;
        }
        backend
            .accept_result(
                &thread,
                &executions[0],
                ExecutionResult::succeeded(serde_json::json!({ "usage": "bad" })),
            )
            .await?;
        backend
            .accept_result(
                &thread,
                &executions[1],
                ExecutionResult::succeeded(serde_json::json!({
                    "usage": { "inputTokens": -1 }
                })),
            )
            .await?;
        backend
            .accept_result(
                &thread,
                &executions[2],
                ExecutionResult::succeeded(serde_json::json!({
                    "usage": { "inputTokens": 5, "outputTokens": 1 }
                })),
            )
            .await?;

        let usage = backend
            .usage(&session, Some("main"), Some(&receipt.turn_id), None, true)
            .await?;
        let tool = usage.tools.get("search").expect("tool bucket");
        assert_eq!(tool.calls, 3);
        assert_eq!(tool.reports, 1);
        assert_eq!(tool.tokens, tokens(Some(5), Some(1)));
        Ok(())
    }

    #[test]
    fn wire_defaults_keep_old_records_readable() {
        let call: ToolCall = serde_json::from_value(serde_json::json!({
            "callId": "call-1",
            "executor": "local",
            "name": "search",
            "arguments": {},
            "binding": null,
            "origin": null
        }))
        .expect("old tool call loads");
        assert_eq!(call.parent_call_id, None);
        let parented = call
            .clone()
            .with_parent_call_id("call-parent")
            .expect("valid parent");
        assert_eq!(parented.parent_call_id.as_deref(), Some("call-parent"));
        let error = call
            .clone()
            .with_parent_call_id("call-1")
            .expect_err("a call cannot own itself");
        assert_eq!(error.code(), crate::ErrorCode::Invalid);
        assert!(call.clone().with_parent_call_id("x".repeat(257)).is_err());
        let encoded = serde_json::to_value(&parented).expect("serialize");
        assert_eq!(
            encoded.get("parentCallId").and_then(Value::as_str),
            Some("call-parent")
        );
        let encoded_plain = serde_json::to_value(&call).expect("serialize");
        assert!(encoded_plain.get("parentCallId").is_none());

        let request_view: ModelRequestView = serde_json::from_value(serde_json::json!({
            "requestId": "r1",
            "attempt": 1,
            "provider": "openai",
            "status": "COMPLETED",
            "startedAt": 0,
            "endedAt": 1,
            "durationMillis": 1,
            "usage": null,
            "usageComplete": false,
            "errorType": null
        }))
        .expect("old request view loads");
        assert!(!request_view.collecting);
        let call_view: ModelCallView = serde_json::from_value(serde_json::json!({
            "thread": {
                "session": { "namespace": "ns", "sessionId": "s" },
                "threadId": "main"
            },
            "turnId": "t",
            "runId": null,
            "stepId": null,
            "modelCallId": "c",
            "model": "m",
            "purpose": "REASONING",
            "iteration": 0,
            "startedAt": 0,
            "endedAt": 1,
            "durationMillis": 1,
            "status": "COMPLETED",
            "observation": "MODEL_CALL",
            "usage": null,
            "usageComplete": false,
            "requests": [request_view]
        }))
        .expect("old model call view loads");
        assert!(!call_view.collecting);
        assert!(!call_view.requests[0].collecting);
        let encoded_call = serde_json::to_value(&call_view).expect("serialize");
        assert!(encoded_call.get("collecting").is_none());

        let page: EventPage = serde_json::from_value(serde_json::json!({
            "events": [],
            "cursor": "c:0",
            "highWatermark": "c:0"
        }))
        .expect("old event page loads");
        assert!(page.scanned_sequence.is_none());
        assert!(page.high_watermark_sequence.is_none());
        let full = EventPage {
            events: Vec::new(),
            cursor: Some("c:1".to_string()),
            high_watermark: Some("c:1".to_string()),
            scanned_sequence: Some("1".to_string()),
            high_watermark_sequence: Some("1".to_string()),
        };
        let roundtrip: EventPage = serde_json::from_value(
            serde_json::to_value(full.clone()).expect("encode old event page"),
        )
        .expect("decode old event page");
        assert_eq!(roundtrip, full);
    }
}
