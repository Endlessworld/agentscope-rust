//! The job surface, rebuilt from the delegation records a session already holds.
//!
//! Delegations are stored one record per request under `delegation:`; the rest of that key is the
//! job id and the value is the child link the request froze. Everything else a job reports is the
//! child turn the link names, so a listing costs the records walked and never a second index that
//! could disagree with them.

use super::*;
use crate::job::JobAction;

/// How many delegation records one scan reads before it looks at them.
const SCAN: usize = 100;

pub(super) fn job(store: &dyn RecordStore, session: &SessionKey, job_id: &str) -> Result<JobView> {
    json::text(job_id, "jobId")?;
    with_session_read(store, session, |txn| {
        require_state(txn)?;
        let link = load_json::<DelegationLink>(txn, &job_part(job_id))?
            .ok_or_else(|| DurableError::not_found("Job does not exist"))?;
        let turn = require_turn(txn, &link.turn_id)?;
        view(job_id, &link, &turn)
    })
}

pub(super) fn jobs(
    store: &dyn RecordStore,
    session: &SessionKey,
    filter: &JobFilter,
    cursor: Option<&str>,
    limit: usize,
) -> Result<JobPage> {
    let limit = clamp_limit(limit)?;
    let prefix = delegation_prefix();
    with_session_read(store, session, |txn| {
        require_state(txn)?;
        // The cursor is the delegation key last looked at, not the last returned: a page that
        // filtered records out has still walked past them, and resuming in front of them would
        // hand the same records back.
        let mut after = cursor.map(str::to_string);
        let mut items = Vec::new();
        loop {
            let parts = txn.keys(&prefix, after.as_deref(), SCAN)?;
            if parts.is_empty() {
                return Ok(JobPage {
                    items,
                    cursor: None,
                });
            }
            for (part, value) in parts.iter().zip(txn.get_all(&parts)?) {
                after = Some(part.clone());
                let Some(id) = part.strip_prefix(&prefix) else {
                    continue;
                };
                let Some(value) = value else { continue };
                let link: DelegationLink = serde_json::from_value(value)?;
                let turn = require_turn(txn, &link.turn_id)?;
                let job = view(id, &link, &turn)?;
                if !filter.matches(&job) {
                    continue;
                }
                items.push(job);
                if items.len() == limit {
                    return Ok(JobPage {
                        items,
                        cursor: Some(part.clone()),
                    });
                }
            }
        }
    })
}

/// Applies one command to the job's child turn, then answers the job as it now stands.
///
/// The turn's own control path does the work, so a cancel that arrives twice is the replay the
/// control record already knows how to answer, and one that arrives after the turn settled is a
/// no-op rather than an error.
pub(super) fn command(
    store: &dyn RecordStore,
    session: &SessionKey,
    command: JobCommand,
) -> Result<JobView> {
    command.validate()?;
    let current = job(store, session, &command.job_id)?;
    // A job names exactly the one child turn its delegation record froze. A command that names a
    // different turn is about a job this session does not hold.
    if command
        .turn_id
        .as_deref()
        .is_some_and(|turn_id| turn_id != current.child.turn_id)
    {
        return Err(DurableError::not_found("Job Turn not found"));
    }
    match command.action {
        JobAction::Cancel => {
            turn::control(
                store,
                &current.child.thread,
                ControlCommand {
                    turn_id: current.child.turn_id.clone(),
                    request_id: command.request_id,
                    kind: ControlKind::Cancel,
                    target: None,
                    value: Value::Null,
                    // Cancellation does not compare revisions: it may arrive after the child
                    // turn moved on, and a settle is still the right answer.
                    expected_revision: 0,
                },
            )?;
        }
        JobAction::Steer => {
            // A steer folds the input into the turn a worker is executing; the control path
            // refuses a turn that is not active, which is the same guard the Java surface has.
            turn::control(
                store,
                &current.child.thread,
                ControlCommand {
                    turn_id: current.child.turn_id.clone(),
                    request_id: command.request_id,
                    kind: ControlKind::Steer,
                    target: None,
                    value: command.input.unwrap_or(Value::Null),
                    expected_revision: 0,
                },
            )?;
        }
        JobAction::Enqueue => {
            // Enqueue admits the next turn of the child thread with the parent's identity, so a
            // follow-up is still attributable to the tool call that started the job.
            turn::submit_with_parent(
                store,
                &current.child.thread,
                &command.request_id,
                command.input.unwrap_or(Value::Null),
                Some(current.parent.clone()),
            )?;
        }
        JobAction::Interrupt => {
            // Interrupt stops the active turn and queues its replacement in one command. Two
            // identities, derived from the command's request id, keep the cancel and the
            // admission apart in the store while both replay on a repeat.
            turn::control(
                store,
                &current.child.thread,
                ControlCommand {
                    turn_id: current.child.turn_id.clone(),
                    request_id: format!("{}:cancel", command.request_id),
                    kind: ControlKind::Cancel,
                    target: None,
                    value: Value::Null,
                    expected_revision: 0,
                },
            )?;
            turn::submit_with_parent(
                store,
                &current.child.thread,
                &command.request_id,
                command.input.unwrap_or(Value::Null),
                Some(current.parent.clone()),
            )?;
        }
    }
    job(store, session, &command.job_id)
}

/// One job: the frozen link plus the child turn that gives it its state.
fn view(job_id: &str, link: &DelegationLink, turn: &TurnData) -> Result<JobView> {
    if turn.thread_id != link.thread.thread_id {
        return Err(DurableError::conflict("Delegated turn changed thread"));
    }
    let parent = turn
        .parent
        .clone()
        .ok_or_else(|| DurableError::invalid("Delegated turn has no parent"))?;
    Ok(JobView {
        job_id: job_id.to_string(),
        parent,
        child: link.clone(),
        status: turn.status,
        cancel_requested: turn.cancel,
        output: turn.output.clone(),
        error: turn.error.clone(),
        waiting: turn
            .waiting
            .as_ref()
            .map(serde_json::to_value)
            .transpose()?,
        interaction_ids: turn.waiting.iter().map(|wait| wait.key.clone()).collect(),
        // This runtime executes locally, so there is no remote deployment to report.
        remote: None,
        created_at: turn.admitted_at,
        updated_at: updated_at(turn),
    })
}

/// The newest moment one of the turn's own facts carries.
///
/// The store keeps no separate "modified" clock: the turn, its runs, its steps and its model
/// calls each record when they were written, and the latest of them is what an operator means by
/// updated. Deriving it costs nothing beyond the turn record already loaded.
fn updated_at(turn: &TurnData) -> i64 {
    let mut latest = turn.admitted_at;
    for run in turn.runs.values() {
        latest = latest.max(
            run.ended_at
                .unwrap_or(run.started_at.unwrap_or(run.prepared_at)),
        );
    }
    for step in turn.steps.values() {
        latest = latest.max(step.ended_at.unwrap_or(step.started_at));
    }
    for call in turn.model_calls.values() {
        latest = latest.max(call.ended_at.unwrap_or(call.started_at));
    }
    latest
}

/// The part a job id addresses: the record is keyed by the hash of its request id, and that hash
/// is what the job is called.
fn job_part(job_id: &str) -> String {
    format!("{}{job_id}", delegation_prefix())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// Cancelling a job twice answers the first receipt: the identity derived from the job makes
    /// the repeat a replay rather than a second control record.
    #[tokio::test]
    async fn cancelling_a_job_twice_answers_the_first_receipt() {
        let backend = TxnBackend::in_memory();
        let session = SessionKey::new("ns", "s1").expect("session key");
        let binding = ThreadBinding::new("harness", "def-1", "state-1").expect("binding");
        backend
            .create(SessionSpec {
                key: session.clone(),
                primary_binding: binding.clone(),
                metadata: serde_json::json!({}),
            })
            .await
            .expect("create");
        let parent = ThreadKey::new(session.clone(), "main").expect("parent thread");
        backend
            .submit(&parent, "req-1", serde_json::json!({}))
            .await
            .expect("submit");
        let lease = backend
            .claim(&parent, "owner", Duration::from_secs(30))
            .await
            .expect("claim")
            .expect("a claimable turn");
        backend.prepare_run(&lease, "invoke-1").await.expect("run");
        let frame = backend.frame(&lease).await.expect("frame");
        let call =
            ToolCall::new("call-1", "local", "delegate", serde_json::json!({})).expect("tool call");
        let mut intent = Commit::new("intent", frame.turn.revision, TurnStatus::Running);
        intent.tools = vec![call];
        backend.commit(&lease, intent).await.expect("intent");
        let execution_id = backend.frame(&lease).await.expect("frame").tools[0]
            .request
            .execution_id
            .clone();
        let child = ThreadKey::new(session.clone(), "child").expect("child thread");
        backend
            .delegate(
                &lease,
                &execution_id,
                "delegate-1",
                DelegationTarget {
                    child: ThreadSpec {
                        key: child,
                        binding,
                    },
                    input: serde_json::json!({ "task": "x" }),
                },
            )
            .await
            .expect("delegate");
        let job_id = crate::json::hash_text("delegate-1");

        let command = JobCommand::cancel(job_id.clone()).expect("cancel");
        let first = backend
            .command_job(&session, command.clone())
            .await
            .expect("cancel");
        assert_eq!(
            first.status,
            TurnStatus::Cancelled,
            "a queued turn settles at cancel"
        );
        assert!(first.cancel_requested);
        let second = backend
            .command_job(&session, command)
            .await
            .expect("replay");
        assert_eq!(first, second, "a repeat answers the first receipt");
        assert_eq!(backend.job(&session, &job_id).await.expect("job"), first);
    }
}
