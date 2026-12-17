//! Timelines that branch: a tool call delegating to a child thread, and a native adapter
//! installing a settled baseline into an idle one.
//!
//! Both are rare — once per delegation, once per restore — so they may cost a handful of
//! transactions; neither runs on a tick, and neither rewrites a document a commit would rewrite
//! anyway.
//!
//! A lineage label is a journal branch. It is only ever given to a timeline that holds nothing
//! yet, because the only key walk a compaction performs is over the *current* branch: renaming the
//! branch of a history that already has entries would strand every byte under the old name.

use serde_json::json;

use super::*;

/// Registers a delegation and answers its lineage.
///
/// Idempotent per `request_id`: the child thread, its first turn and the link back to the parent
/// tool call are recorded once. A replay adopts what the first registration wrote, including the
/// one case a crash can leave behind — the link written, the receipt not.
pub(super) fn delegate(
    store: &dyn RecordStore,
    lease: &Lease,
    execution_id: &str,
    request_id: &str,
    target: DelegationTarget,
) -> Result<DelegationView> {
    json::text(request_id, "requestId")?;
    if target.child.key.session != lease.thread.session {
        return Err(DurableError::invalid(
            "A delegation must stay inside its session",
        ));
    }
    if let Some(view) = recorded(store, lease, execution_id, request_id)? {
        return Ok(view);
    }

    // The parent tool call names the lineage and holds the link a replay must adopt.
    let tool = tools::execution(store, &lease.thread, execution_id)?;
    let link = match tool.delegation.clone() {
        Some(link) => {
            // One tool call delegates once: adopting the recorded child is the idempotent answer,
            // but a request that names a different child is a mistake worth reporting.
            if link.thread != target.child.key {
                return Err(DurableError::conflict(
                    "Execution already delegates to another thread",
                ));
            }
            link
        }
        None => {
            let branch = branch_label("delegate", request_id);
            identity::create_thread_in_branch(store, target.child.clone(), Some(&branch))?;
            let parent = DelegationParent {
                thread: lease.thread.clone(),
                turn_id: lease.turn_id.clone(),
                execution_id: execution_id.to_string(),
                origin: tool.request.call.origin.clone(),
            };
            let receipt = turn::submit_with_parent(
                store,
                &target.child.key,
                request_id,
                target.input.clone(),
                Some(parent),
            )?;
            DelegationLink {
                thread: target.child.key.clone(),
                turn_id: receipt.turn_id,
            }
        }
    };

    let view = DelegationView {
        parent: tool.request,
        child: Some(link.clone()),
        cancel_requested: false,
    };
    with_session(store, &lease.thread.session, |txn| {
        let mut turn = require_turn(txn, &lease.turn_id)?;
        let current = turn
            .tools
            .get(execution_id)
            .and_then(|tool| tool.delegation.clone());
        match current {
            // An equal link is what the first registration wrote: recording the receipt again is
            // the only work left, and it needs no lease because the fact is already committed.
            Some(current) if current == link => {}
            Some(_) => return Err(DurableError::conflict("Execution already delegates")),
            None => {
                assert_owned(&turn, lease, txn.now())?;
                if let Some(tool) = turn.tools.get_mut(execution_id) {
                    tool.delegation = Some(link.clone());
                }
                save_turn(txn, &turn)?;
            }
        }
        store_json(txn, &delegation_part(request_id), &link)?;
        Ok(view)
    })
}

/// The lineage an earlier registration of this request recorded, rebuilt from the link.
///
/// Only the link is stored: the parent half of the view is the tool call that is already in the
/// turn, and copying a tool's arguments into a second record would be pure duplication.
fn recorded(
    store: &dyn RecordStore,
    lease: &Lease,
    execution_id: &str,
    request_id: &str,
) -> Result<Option<DelegationView>> {
    with_session(store, &lease.thread.session, |txn| {
        let turn = require_turn(txn, &lease.turn_id)?;
        let Some(link) = load_json::<DelegationLink>(txn, &delegation_part(request_id))? else {
            return Ok(None);
        };
        let tool = turn
            .tools
            .get(execution_id)
            .ok_or_else(|| DurableError::not_found("Execution does not exist"))?;
        Ok(Some(DelegationView {
            parent: tool.request.clone(),
            child: Some(link),
            cancel_requested: false,
        }))
    })
}

/// The lineage label one request gives a timeline.
///
/// The prefix says where the timeline came from; the digest keeps two labels from colliding
/// without carrying a whole hash into every journal key of the branch.
fn branch_label(prefix: &str, request_id: &str) -> String {
    let digest = json::hash_text(request_id);
    format!("{prefix}-{}", &digest[..32])
}

/// Deletes every key of prefix strictly after after.
fn delete_keys_after(txn: &mut dyn Txn, prefix: &str, after: &str) -> Result<()> {
    let mut cursor = after.to_string();
    loop {
        let keys = txn.keys(prefix, Some(&cursor), 1000)?;
        if keys.is_empty() {
            break;
        }
        let last = keys[keys.len() - 1].clone();
        for key in keys {
            txn.put(&key, None)?;
        }
        if last <= cursor {
            break;
        }
        cursor = last;
    }
    Ok(())
}

/// Rewinds an idle thread to an earlier settled checkpoint of its current branch.
///
/// The journal and checkpoint history after the target are truncated in place, unfinished turns
/// are cancelled, and the thread metadata points back at the target checkpoint. The prefix is
/// untouched, so earlier cursors and checkpoints stay readable.
pub(super) fn rewind(
    store: &dyn RecordStore,
    thread_key: &ThreadKey,
    request_id: &str,
    expected_position: u64,
    target_position: u64,
) -> Result<ThreadView> {
    json::text(request_id, "requestId")?;
    with_session(store, &thread_key.session, |txn| {
        let mut state = require_state(txn)?;
        let mut thread = require_thread(txn, thread_key)?;
        if thread.status != Lifecycle::Open {
            return Err(DurableError::conflict("Thread is closed"));
        }
        if current_turn(txn, &thread)?.is_some() {
            return Err(DurableError::conflict("Rewind requires an idle thread"));
        }
        if thread.journal_position != expected_position {
            return Err(DurableError::conflict("Journal position changed"));
        }
        let record = load_json::<CheckpointRecord>(
            txn,
            &checkpoint_history_part(&thread_key.thread_id, target_position),
        )?
        .ok_or_else(|| DurableError::not_found("Checkpoint does not exist"))?;
        if !record.settled {
            return Err(DurableError::invalid("Checkpoint is not settled"));
        }
        if !record.metadata.matches(&thread.definition) {
            return Err(DurableError::incompatible(
                "Checkpoint binding/version mismatch",
            ));
        }
        if record.branch != thread.journal_branch {
            return Err(DurableError::invalid(
                "Checkpoint belongs to another journal branch",
            ));
        }
        if record.journal_position > thread.journal_position {
            return Err(DurableError::invalid(
                "Checkpoint is ahead of the thread journal",
            ));
        }
        let checkpoint_value = checkpoint_state(txn, &thread_key.thread_id, &record)?;
        if checkpoint_value.is_null() {
            return Err(DurableError::invalid("Checkpoint state is unavailable"));
        }

        let journal_prefix_key = journal_prefix(&thread_key.thread_id, &thread.journal_branch);
        let journal_after = journal_part(
            &thread_key.thread_id,
            &thread.journal_branch,
            record.journal_position,
        );
        delete_keys_after(txn, &journal_prefix_key, &journal_after)?;
        let history_prefix = checkpoint_history_prefix(&thread_key.thread_id);
        let history_after = checkpoint_history_part(&thread_key.thread_id, target_position);
        delete_keys_after(txn, &history_prefix, &history_after)?;

        thread.journal_position = record.journal_position;
        thread.checkpoint_position = target_position;
        let mut metadata = record.metadata.clone();
        metadata.position = target_position.to_string();
        thread.checkpoint_metadata = Some(metadata);
        thread.resource_position = record.resource_position;

        let ids = queue_ids(txn, &thread_key.thread_id)?;
        for turn_id in &ids {
            let Some(mut turn) = load_turn(txn, turn_id)? else {
                continue;
            };
            if turn.status.terminal() {
                continue;
            }
            turn.status = TurnStatus::Cancelled;
            turn.cancel = true;
            turn.owner = None;
            turn.expires_at = 0;
            turn.pause_requested = false;
            turn.waiting = None;
            turn.next_attempt_at = 0;
            turn.revision += 1;
            save_turn(txn, &turn)?;
        }
        thread.settled = ids.len() as u64;
        let now = txn.now();
        // Rewinding removes history that started background work: cancel unfinished turns of
        // child threads delegated from this thread (and nested descendants) as well.
        let mut all_threads: Vec<ThreadData> = Vec::new();
        scan_keys(txn, &thread_prefix(), None, |txn, part| {
            if let Some(data) = load_json::<ThreadData>(txn, part)? {
                all_threads.push(data);
            }
            Ok(true)
        })?;
        let mut cancelled_threads = vec![thread_key.thread_id.clone()];
        let mut expanded = true;
        while expanded {
            expanded = false;
            for data in &all_threads {
                let child_id = &data.definition.key.thread_id;
                if cancelled_threads.iter().any(|known| known == child_id) {
                    continue;
                }
                let mut belongs = false;
                for turn_id in queue_ids(txn, child_id)? {
                    let Some(turn) = load_turn(txn, &turn_id)? else {
                        continue;
                    };
                    let Some(parent) = &turn.parent else {
                        continue;
                    };
                    if parent.thread.session == thread_key.session
                        && cancelled_threads
                            .iter()
                            .any(|known| known == &parent.thread.thread_id)
                    {
                        belongs = true;
                        break;
                    }
                }
                if belongs {
                    cancelled_threads.push(child_id.clone());
                    expanded = true;
                }
            }
        }
        for child_id in cancelled_threads.iter().skip(1) {
            let Some(mut child) = load_thread(txn, child_id)? else {
                continue;
            };
            let child_ids = queue_ids(txn, child_id)?;
            for turn_id in &child_ids {
                let Some(mut turn) = load_turn(txn, turn_id)? else {
                    continue;
                };
                if turn.status.terminal() {
                    continue;
                }
                turn.status = TurnStatus::Cancelled;
                turn.cancel = true;
                turn.owner = None;
                turn.expires_at = 0;
                turn.pause_requested = false;
                turn.waiting = None;
                turn.next_attempt_at = 0;
                turn.revision += 1;
                save_turn(txn, &turn)?;
            }
            child.settled = child_ids.len() as u64;
            schedule_thread(txn, &child, None, now)?;
            save_thread(txn, &child)?;
        }
        schedule_thread(txn, &thread, None, now)?;
        append_event(
            txn,
            &mut state,
            thread_key,
            "",
            None,
            None,
            &format!("thread.rewound.{request_id}"),
            "thread.rewound",
            json!({
                "checkpointPosition": target_position,
                "journalPosition": record.journal_position,
                "resourcePosition": record.resource_position,
            }),
        )?;
        save_thread(txn, &thread)?;
        save_state(txn, &state)?;
        Ok(ThreadView {
            definition: thread.definition.clone(),
            status: thread.status,
        })
    })
}

/// Installs a settled baseline into an idle thread whose journal is still where the baseline was
/// taken.
///
/// One transaction: the checkpoint, the journal entries it expects, the resources it depends on
/// and the receipt that makes a replay cheap are all or nothing. Nothing that already exists is
/// overwritten — a checkpoint is installed as a new history position, journal entries are
/// appended after `expected_position`, and resource values are written by their own key.
pub(super) fn restore(store: &dyn RecordStore, restoration: Restoration) -> Result<ThreadView> {
    json::text(&restoration.request_id, "requestId")?;
    if restoration.checkpoint.is_null() {
        return Err(DurableError::invalid("Restoration requires a checkpoint"));
    }
    for value in &restoration.resources {
        value.validate()?;
    }
    let target = restoration.target.clone();
    with_session(store, &target.key.session, |txn| {
        let mut state = require_state(txn)?;
        let mut thread = require_thread(txn, &target.key)?;
        if thread.definition != target {
            return Err(DurableError::conflict("Thread binding is immutable"));
        }
        if let Some(view) = load_json::<ThreadView>(txn, &restore_part(&restoration.request_id))? {
            return Ok(view);
        }
        if thread.status != Lifecycle::Open {
            return Err(DurableError::conflict("Thread is closed"));
        }
        // A baseline is installed into an idle thread: a live turn would be written on top of the
        // state this installation replaces, and a moved journal means the baseline is stale.
        if current_turn(txn, &thread)?.is_some() {
            return Err(DurableError::conflict(
                "Restoration requires an idle thread",
            ));
        }
        if restoration.expected_position != thread.journal_position {
            return Err(DurableError::conflict("Journal position changed"));
        }
        // See the module comment: only a timeline with nothing in it may be renamed, so a restore
        // on top of existing history stays a continuation of that history.
        if thread.journal_position == 0 && thread.checkpoint_metadata.is_none() {
            thread.journal_branch = branch_label("restore", &restoration.request_id);
        }
        for entry in &restoration.journal {
            thread.journal_position += 1;
            store_json(
                txn,
                &journal_part(
                    &target.key.thread_id,
                    &thread.journal_branch,
                    thread.journal_position,
                ),
                entry,
            )?;
        }
        for value in &restoration.resources {
            store_json(txn, &resource_part(&value.namespace, &value.key), value)?;
            thread.resource_position += 1;
        }
        // The baseline is a settled checkpoint: it becomes the newest history position, so the
        // previous one stays readable and the thread resumes from the installed state.
        thread.checkpoint_position += 1;
        let metadata = CheckpointMetadata {
            schema_version: CHECKPOINT_SCHEMA_VERSION.to_string(),
            harness: target.harness().to_string(),
            definition_version: target.definition_version().to_string(),
            state_version: target.state_version().to_string(),
            position: thread.checkpoint_position.to_string(),
            digest: json::hash(&restoration.checkpoint)?,
        };
        let record = CheckpointRecord {
            metadata: metadata.clone(),
            // A restoration's state comes from the caller, not from a journal entry, so this is
            // the one checkpoint that still inlines it.
            checkpoint: restoration.checkpoint.clone(),
            branch: thread.journal_branch.clone(),
            journal_position: thread.journal_position,
            resource_position: thread.resource_position,
            settled: true,
            journal_seq: 0,
        };
        store_json(
            txn,
            &checkpoint_history_part(&target.key.thread_id, thread.checkpoint_position),
            &record,
        )?;
        thread.checkpoint_metadata = Some(metadata);
        append_event(
            txn,
            &mut state,
            &target.key,
            "",
            None,
            None,
            &format!("thread.restored.{}", restoration.request_id),
            "thread.restored",
            json!({
                "checkpointPosition": thread.checkpoint_position,
                "journalPosition": thread.journal_position,
                "resourcePosition": thread.resource_position,
            }),
        )?;
        save_thread(txn, &thread)?;
        save_state(txn, &state)?;
        let view = ThreadView {
            definition: thread.definition.clone(),
            status: thread.status,
        };
        store_json(txn, &restore_part(&restoration.request_id), &view)?;
        Ok(view)
    })
}
