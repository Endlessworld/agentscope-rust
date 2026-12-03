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
