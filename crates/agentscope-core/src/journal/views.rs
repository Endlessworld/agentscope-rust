//! Read-only projections over one committed session prefix, mirroring
//! `TurnViews`, `SessionViews`, `JournalProjection`, `SessionInteractions` and
//! `SessionTranscriptExport`.
//!
//! Inspection never repairs records, never acquires a writer and never invokes a model or a
//! tool: it only reads committed facts.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::formatter::document_reference;
use crate::message::{ContentBlock, Msg, MsgRole, TextBlock, ToolResultBlock};
use crate::state::TaskVerification;

use super::{journal_error, JournalEvent, ThreadJournal};

/// Read-only task and input projection over one committed execution prefix.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnViews {
    pub turns: Vec<Turn>,
    pub inputs: HashMap<String, Vec<Msg>>,
    pub started: BTreeSet<String>,
    pub applied: BTreeSet<String>,
}

/// One logical request and its execution status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Turn {
    pub turn_id: String,
    pub run_id: Option<String>,
    pub status: String,
}

impl Turn {
    /// Whether the turn can no longer be continued.
    ///
    /// A failed run is terminal: there is nothing to resume, so the next submit must be
    /// allowed to start instead of waiting for the failed turn forever.
    ///
    /// An `interrupted` turn is deliberately **not** terminal: its reconciled context can
    /// still be continued with the session's `resume` path (Java `handleInterrupt` parity),
    /// and the journal keeps the partial assistant message for exactly that. The cost is that
    /// an interrupted turn blocks new submissions until someone closes it — a host that gave
    /// up on it must call [`abandon_turn`](super::abandon_turn) (which records unknown tool
    /// outcomes as `interrupted` and writes `turn/cancelled`) rather than wait.
    pub fn ended(&self) -> bool {
        self.status == "completed" || self.status == "cancelled" || self.status == "failed"
    }
}

impl TurnViews {
    /// The most recently recorded turn, if any.
    pub fn latest(&self) -> Option<&Turn> {
        self.turns.last()
    }

    /// The original input messages of a turn (confirmation answers filtered out on resume).
    pub fn inputs_of(&self, turn_id: &str) -> &[Msg] {
        self.inputs.get(turn_id).map(Vec::as_slice).unwrap_or(&[])
    }

    /// Projects turns, inputs and inbox state from a committed prefix.
    pub async fn read(log: &dyn ThreadJournal) -> crate::error::Result<Self> {
        let views = replay_views(
            log,
            ViewSelection {
                turns: true,
                ..ViewSelection::default()
            },
            &mut |_| Ok(()),
        )
        .await?;
        Ok(views.turns.unwrap_or_default())
    }

    /// Folds one committed event into this projection.
    ///
    /// A caller that already holds the projection at an earlier head can advance it by
    /// visiting only the events committed since then, instead of replaying the whole
    /// journal.
    pub fn apply_event(&mut self, event: &JournalEvent) -> crate::error::Result<()> {
        let data = event.data()?;
        if event.event_type == "state/restored" {
            self.turns.clear();
            self.inputs.clear();
        }
        let turn_id = event.turn_id.clone();
        match event.event_type.as_str() {
            "turn/cancelled" => {
                if let Some(id) = &turn_id {
                    self.apply_turn(id, event.execution_run_id.clone(), "cancelled");
                }
            }
            "run/start" => {
                if let Some(id) = &turn_id {
                    self.apply_turn(id, event.execution_run_id.clone(), "running");
                }
            }
            "run/end" => {
                if let Some(id) = &turn_id {
                    let status = json_str(&data, "status").unwrap_or_else(|| "unknown".into());
                    self.apply_turn(id, event.execution_run_id.clone(), &status);
                }
            }
            "input/received" => {
                if let Some(id) = &turn_id {
                    let bucket = self.inputs.entry(id.clone()).or_default();
                    for value in data
                        .get("messages")
                        .and_then(|v| v.as_array())
                        .into_iter()
                        .flatten()
                    {
                        let msg: Msg = Msg::deserialize(value)?;
                        if !bucket.iter().any(|existing| existing.id == msg.id) {
                            bucket.push(msg);
                        }
                    }
                }
            }
            "inbox/started" => {
                if let Some(command_id) = json_str(&data, "commandId") {
                    self.started.insert(command_id);
                }
            }
            "inbox/applied" => {
                for value in data
                    .get("commandIds")
                    .and_then(|v| v.as_array())
                    .into_iter()
                    .flatten()
                {
                    if let Some(id) = value.as_str() {
                        self.applied.insert(id.to_string());
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn apply_turn(&mut self, turn_id: &str, run_id: Option<String>, status: &str) {
        if let Some(existing) = self.turns.iter_mut().find(|turn| turn.turn_id == turn_id) {
            existing.run_id = run_id;
            existing.status = status.to_string();
            return;
        }
        self.turns.push(Turn {
            turn_id: turn_id.to_string(),
            run_id,
            status: status.to_string(),
        });
    }
}

/// Rebuildable human/history views. Context replacement never erases earlier messages.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Transcript {
    pub as_of_seq: u64,
    pub messages: Vec<Msg>,
}

/// Accumulator for one transcript replay; see [`apply_projection_event`] for why this is a
/// struct instead of a closure.
#[derive(Default)]
pub(crate) struct TranscriptFold {
    ordered: Vec<String>,
    messages: HashMap<String, Msg>,
}

impl TranscriptFold {
    /// Seeds a replay from a snapshot: the message order is the transcript's.
    pub(crate) fn from_messages(messages: &[Msg]) -> Self {
        let mut fold = Self::default();
        for message in messages {
            if fold.messages.contains_key(&message.id) {
                continue;
            }
            fold.ordered.push(message.id.clone());
            fold.messages.insert(message.id.clone(), message.clone());
        }
        fold
    }
}

pub(crate) fn apply_transcript_event(
    fold: &mut TranscriptFold,
    event: &JournalEvent,
) -> crate::error::Result<()> {
    let TranscriptFold { ordered, messages } = fold;
    match event.event_type.as_str() {
        "migration/baseline" => {
            if let Some(state) = event.data()?.get("stateJson").and_then(|v| v.as_str()) {
                let restored = crate::state::AgentState::from_json_str(state)?;
                for msg in restored.context.iter().cloned() {
                    if !messages.contains_key(&msg.id) {
                        ordered.push(msg.id.clone());
                        messages.insert(msg.id.clone(), msg);
                    }
                }
            }
        }
        "message/user"
        | "message/assistant"
        | "tool/result"
        | "turn/output"
        | "x.rust.message.updated" => {
            let data = event.data()?;
            let Some(value) = data.get("message") else {
                return Ok(());
            };
            let msg: Msg = Msg::deserialize(value)?;
            // A turn end and an in-place update rewrite a message the fold already holds;
            // the other facts only append the first one for their id.
            let overwrites =
                event.event_type == "turn/output" || event.event_type == "x.rust.message.updated";
            if overwrites || !messages.contains_key(&msg.id) {
                if !messages.contains_key(&msg.id) {
                    ordered.push(msg.id.clone());
                }
                messages.insert(msg.id.clone(), msg);
            }
        }
        _ => {}
    }
    Ok(())
}

pub(crate) fn finish_transcript(mut fold: TranscriptFold, as_of_seq: u64) -> Transcript {
    // Take each message out of the fold instead of cloning it. The ordered ids are unique (a
    // message is only appended when the fold does not already hold it), so a removal returns the
    // same message a lookup would; a replay of a long session no longer holds the whole
    // conversation twice at once, which a resume measured as a doubled working set.
    let mut messages = Vec::with_capacity(fold.ordered.len());
    for id in fold.ordered {
        if let Some(message) = fold.messages.remove(&id) {
            messages.push(message);
        }
    }
    Transcript {
        as_of_seq,
        messages,
    }
}

/// Rebuilds the committed transcript up to the current head.
pub async fn transcript(log: &dyn ThreadJournal) -> crate::error::Result<Transcript> {
    let views = replay_views(
        log,
        ViewSelection {
            transcript: true,
            ..ViewSelection::default()
        },
        &mut |_| Ok(()),
    )
    .await?;
    Ok(views.transcript.unwrap_or_default())
}

/// Which views a single replay should build.
///
/// Cold-start callers used to walk the same committed prefix once per view; these flags let one
/// pass feed exactly the views that caller needs.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ViewSelection {
    pub turns: bool,
    pub projection: bool,
    pub pending: bool,
    pub transcript: bool,
}

/// The views produced by one replay; only the selected ones are `Some`.
#[derive(Debug, Default)]
pub(crate) struct SelectedViews {
    pub turns: Option<TurnViews>,
    pub projection: Option<JournalProjection>,
    pub pending: Option<BTreeMap<String, JournalEvent>>,
    pub transcript: Option<Transcript>,
}

/// Replays the committed prefix once and folds every selected view in the same pass.
///
/// `hook` sees each event too, which is how a caller adds its own check (the recorder's
/// duplicate run/turn guard) without paying for another replay.
/// Folds the committed prefix into every selected view, starting from the published snapshot
/// when there is one.
///
/// The snapshot is only a cache: it must name a commit that is still on this chain, otherwise a
/// replay seeded from it would merge facts from two different histories. When the journal has
/// already reclaimed the history below the snapshot, there is no safe way back, so the read
/// fails loudly instead of returning views that are silently missing their beginning.
pub(crate) async fn replay_views(
    log: &dyn ThreadJournal,
    selection: ViewSelection,
    hook: &mut (dyn for<'a> FnMut(&'a JournalEvent) -> crate::error::Result<()> + Send),
) -> crate::error::Result<SelectedViews> {
    let head = log.head().await?;
    let upper = head.seq;
    let seed = super::snapshot::load_verified(log).await?;
    let seed = match seed {
        Some(snapshot)
            if snapshot.as_of_seq <= upper
                && log.commit_at(snapshot.as_of_seq).await?
                    == Some(snapshot.as_of_commit_id.clone()) =>
        {
            Some(snapshot)
        }
        Some(snapshot) => {
            tracing::warn!(
                as_of_seq = snapshot.as_of_seq,
                head_seq = upper,
                "ignoring a session snapshot that does not match the committed chain"
            );
            None
        }
        None => None,
    };
    if let Some(snapshot) = &seed {
        match replay_seeded(log, selection, hook, Some(snapshot), upper).await {
            Ok(views) => return Ok(views),
            Err(error) => {
                // A snapshot is only a cache. When the chain it covers is still on disk, a
                // snapshot that does not replay (an older writer's inconsistent projection)
                // is discarded and the views are rebuilt from the chain itself.
                if log.reclaimed_floor().await?.unwrap_or(0) > 0 {
                    return Err(error);
                }
                tracing::warn!(
                    as_of_seq = snapshot.as_of_seq,
                    %error,
                    "discarding a session snapshot that does not replay; rebuilding from the chain"
                );
            }
        }
    }
    replay_seeded(log, selection, hook, None, upper).await
}

/// Folds the views once, either from `seed` (a validated snapshot) or from the start of the chain.
async fn replay_seeded(
    log: &dyn ThreadJournal,
    selection: ViewSelection,
    hook: &mut (dyn for<'a> FnMut(&'a JournalEvent) -> crate::error::Result<()> + Send),
    seed: Option<&super::snapshot::JournalSnapshot>,
    upper: u64,
) -> crate::error::Result<SelectedViews> {
    let start = match seed {
        Some(snapshot) => snapshot.as_of_seq,
        None => {
            if let Some(floor) = log.reclaimed_floor().await? {
                if floor > 0 {
                    return Err(journal_error(format!(
                        "Session history before seq {floor} was reclaimed and its snapshot is unusable"
                    )));
                }
            }
            0
        }
    };

    let mut turns = selection
        .turns
        .then(|| seed.map(|s| s.turns.clone()).unwrap_or_default());
    let mut projection = if selection.projection {
        Some(match seed {
            Some(snapshot) => seeded_fold(
                snapshot.projection.state_json.clone(),
                snapshot.projection.uncertain_tool_calls.clone(),
                snapshot.projection.active_runs.clone(),
                snapshot.projection.verifications.clone(),
                snapshot.projection.synthetic_message_ids.clone(),
            )?,
            None => ProjectionFold::default(),
        })
    } else {
        None
    };
    let mut pending = selection
        .pending
        .then(|| seed.map(|s| s.pending.clone()).unwrap_or_default());
    let mut transcript = selection.transcript.then(|| match seed {
        Some(snapshot) => TranscriptFold::from_messages(&snapshot.transcript.messages),
        None => TranscriptFold::default(),
    });
    let mut visit = |event: &JournalEvent| -> crate::error::Result<()> {
        let folded = (|| -> crate::error::Result<()> {
            if let Some(turns) = turns.as_mut() {
                turns.apply_event(event)?;
            }
            if let Some(fold) = projection.as_mut() {
                apply_projection_event(fold, event)?;
            }
            if let Some(pending) = pending.as_mut() {
                apply_pending_event(pending, event)?;
            }
            if let Some(fold) = transcript.as_mut() {
                apply_transcript_event(fold, event)?;
            }
            Ok(())
        })();
        match folded {
            Ok(()) => {}
            Err(error) if !event.required => {
                tracing::warn!(
                    seq = event.seq,
                    kind = %event.event_type,
                    %error,
                    "skipping an unreadable session event"
                );
            }
            Err(error) => return Err(error),
        }
        // The hook is an inspection callback, not a fold: what it rejects (a reused run or turn
        // id) is a caller mistake, never an unreadable optional event, so its error always
        // propagates.
        hook(event)
    };
    if start < upper {
        log.visit(start, upper, &mut visit).await?;
    }
    Ok(SelectedViews {
        turns,
        projection: projection
            .map(|fold| finish_projection(fold, upper))
            .transpose()?,
        pending,
        transcript: transcript.map(|fold| finish_transcript(fold, upper)),
    })
}

/// Turns plus pending interactions: what admitting a command needs, in one replay.
pub async fn admission_views(
    log: &dyn ThreadJournal,
) -> crate::error::Result<(TurnViews, BTreeMap<String, JournalEvent>)> {
    let views = replay_views(
        log,
        ViewSelection {
            turns: true,
            pending: true,
            ..ViewSelection::default()
        },
        &mut |_| Ok(()),
    )
    .await?;
    Ok((
        views.turns.unwrap_or_default(),
        views.pending.unwrap_or_default(),
    ))
}

/// Turns, projection and pending interactions: what closing an unfinished turn needs.
pub async fn recovery_views(
    log: &dyn ThreadJournal,
) -> crate::error::Result<(TurnViews, JournalProjection, BTreeMap<String, JournalEvent>)> {
    let views = replay_views(
        log,
        ViewSelection {
            turns: true,
            projection: true,
            pending: true,
            transcript: false,
        },
        &mut |_| Ok(()),
    )
    .await?;
    Ok((
        views.turns.unwrap_or_default(),
        views.projection.unwrap_or_default(),
        views.pending.unwrap_or_default(),
    ))
}

/// Projection plus transcript: what opening a recorder needs, in one replay.
pub(crate) async fn open_views(
    log: &dyn ThreadJournal,
    hook: &mut (dyn for<'a> FnMut(&'a JournalEvent) -> crate::error::Result<()> + Send),
) -> crate::error::Result<(JournalProjection, Transcript)> {
    let views = replay_views(
        log,
        ViewSelection {
            projection: true,
            transcript: true,
            ..ViewSelection::default()
        },
        hook,
    )
    .await?;
    Ok((
        views.projection.unwrap_or_default(),
        views.transcript.unwrap_or(Transcript {
            as_of_seq: 0,
            messages: Vec::new(),
        }),
    ))
}

/// Read-only recovery view. Inspection never repairs records or invokes models/tools.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JournalProjection {
    pub as_of_seq: u64,
    pub state_json: Option<String>,
    pub uncertain_tool_calls: BTreeSet<String>,
    pub active_runs: BTreeSet<String>,
    /// Committed verification reports, in commit order and deduplicated by [`TaskVerification::id`].
    ///
    /// Java keeps a `Set` here; a `Vec` preserves replay order, which is what recovery needs.
    pub verifications: Vec<TaskVerification>,
    /// Message ids [`realign_tool_results`] synthesized into `state_json` from committed tool
    /// outcomes that no `message/*` fact carries yet.
    ///
    /// A prefix checkpoint hashes the conversation, so such a message cannot be rebuilt from
    /// the journal until its own fact is recorded. A caller that uses this projection as a
    /// recorder baseline must not treat these ids as already recorded.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub synthetic_message_ids: BTreeSet<String>,
}

/// Accumulator for one projection replay.
///
/// A struct plus a free function (rather than a closure) so several views can share a single
/// pass over the journal: a cold start used to walk the same prefix once per view.
#[derive(Default)]
pub(crate) struct ProjectionFold {
    state: Option<String>,
    uncertain: BTreeSet<String>,
    runs: BTreeSet<String>,
    results: BTreeMap<String, ToolResultBlock>,
    /// When each entry of [`Self::results`] was committed, used as the synthetic message's
    /// timestamp so two reads of the same journal agree byte for byte.
    result_times: BTreeMap<String, i64>,
    verifications: Vec<TaskVerification>,
    extensions: Vec<JournalEvent>,
    /// The conversation, rebuilt from the `message/*` facts in commit order.
    ///
    /// This is the single copy the journal keeps: a prefix checkpoint leaves `context` out and
    /// recovery splices this list back into it, so a checkpoint never repeats a conversation.
    messages: Vec<Msg>,
    /// Ids already in [`Self::messages`], so a replayed or re-committed message is not doubled.
    message_ids: HashSet<String>,
    /// Whether the newest checkpoint deferred its `context` to the facts above.
    context_from_events: bool,
    /// Whether [`Self::messages`] supersedes the `context` the newest checkpoint frame carries:
    /// a message fact or replacement changed it, or the seed held synthesized messages only.
    conversation_changed: bool,
    /// Ids in [`Self::messages`] that only a realignment synthesized (no journal fact backs
    /// them yet). Cleared when a fact carries the message or a state event replaces the list.
    synthetic_message_ids: BTreeSet<String>,
}

/// Appends a message, or replaces an already projected one when the same id is re-committed.
fn push_message(messages: &mut Vec<Msg>, ids: &mut HashSet<String>, message: Msg) {
    if ids.insert(message.id.clone()) {
        messages.push(message);
        return;
    }
    // The same id can be committed again when its content changed under it (a turn end stamps
    // the reply's generate reason). The newest fact wins and keeps the original position: the
    // transcript order has to stay the order the checked-out state's context had.
    if let Some(slot) = messages
        .iter_mut()
        .find(|existing| existing.id == message.id)
    {
        *slot = message;
    }
}

/// The message a conversation event carries, if it carries one.
///
/// `turn/output` has to be folded here as well: it rewrites the message the turn actually ended
/// with (same id, final text) and the transcript view already treats it as a conversation fact.
/// When only the transcript saw it, the recorder believed the rewritten message was journalled
/// (`recorded_messages` comes from the transcript) and stopped writing its `message/*` fact,
/// while a prefix checkpoint's `stateDigest` was computed over the live state that did contain
/// it — every later resume then failed with "checkpoint state digest ... does not match the
/// state rebuilt from the journal".
///
/// `x.rust.message.updated` is the same rewrite without the tool-result semantics: the message
/// replaces the one projected under its id, but it is not a tool outcome fact.
fn message_of(event: &JournalEvent) -> Option<Msg> {
    if !matches!(
        event.event_type.as_str(),
        "message/user"
            | "message/assistant"
            | "message/system"
            | "tool/result"
            | "turn/output"
            | "x.rust.message.updated"
    ) {
        return None;
    }
    let data = event.data().ok()?;
    Msg::deserialize(data.get("message")?).ok()
}

/// The conversation a checkpointed state carries; empty when it carries none.
fn context_of_state(state_json: Option<&str>) -> crate::error::Result<Vec<Msg>> {
    let Some(json) = state_json else {
        return Ok(Vec::new());
    };
    let mut state = crate::state::AgentState::from_json_str(json)?;
    Ok(std::mem::take(state.context_mut()))
}

/// Starts a fold from an already projected checkpoint.
///
/// The seed's state is whole (a projection always carries a complete `context`), so the
/// transcript is re-derived from it and the fold continues as if it had replayed the prefix.
/// Messages a realignment synthesized are not part of that transcript: they are moved back to
/// the committed outcomes they came from, so a later realignment re-adds exactly the ones the
/// conversation still leaves unanswered.
fn seeded_fold(
    state: Option<String>,
    uncertain: BTreeSet<String>,
    runs: BTreeSet<String>,
    verifications: Vec<TaskVerification>,
    synthetic_message_ids: BTreeSet<String>,
) -> crate::error::Result<ProjectionFold> {
    let mut messages = context_of_state(state.as_deref())?;
    let mut results = BTreeMap::new();
    let mut result_times = BTreeMap::new();
    let mut stripped = false;
    if !synthetic_message_ids.is_empty() {
        messages.retain(|message| {
            if !synthetic_message_ids.contains(&message.id) {
                return true;
            }
            stripped = true;
            for block in message.tool_result_blocks() {
                let Some(id) = block.id.clone() else {
                    continue;
                };
                if let Some(at) = synthetic_timestamp_millis(&message.timestamp) {
                    result_times.insert(id.clone(), at);
                }
                results.insert(id, block.clone());
            }
            false
        });
    }
    let message_ids = messages.iter().map(|message| message.id.clone()).collect();
    Ok(ProjectionFold {
        state,
        uncertain,
        runs,
        results,
        result_times,
        verifications,
        extensions: Vec::new(),
        messages,
        message_ids,
        context_from_events: false,
        conversation_changed: stripped,
        synthetic_message_ids,
    })
}

/// The commit time a realigned message's timestamp was formatted from.
fn synthetic_timestamp_millis(timestamp: &str) -> Option<i64> {
    chrono::NaiveDateTime::parse_from_str(timestamp, "%Y-%m-%d %H:%M:%S%.3f")
        .ok()
        .map(|at| at.and_utc().timestamp_millis())
}

pub(crate) fn apply_projection_event(
    fold: &mut ProjectionFold,
    event: &JournalEvent,
) -> crate::error::Result<()> {
    let ProjectionFold {
        state,
        uncertain,
        runs,
        results,
        result_times,
        verifications,
        extensions,
        messages,
        message_ids,
        context_from_events,
        conversation_changed,
        synthetic_message_ids,
    } = fold;
    super::JournalEventTypes::validate(event)?;
    let data = event.data()?;
    // The conversation lives once, in the `message/*` facts: folding it here is what lets a
    // checkpoint leave `context` out.
    if let Some(message) = message_of(event) {
        // A journal fact now carries this message, so it is no longer only synthesized.
        synthetic_message_ids.remove(&message.id);
        push_message(messages, message_ids, message);
        *conversation_changed = true;
    }
    // Dispatch/start and their terminal answers are the only facts that decide whether a call
    // is still uncertain; keeping the rule in one function lets a caller advance just that set
    // without replaying the state checkpoints a projection needs.
    apply_uncertain_tool_event(uncertain, event.event_type.as_str(), &data);
    match event.event_type.as_str() {
        "state/checkpoint" | "migration/baseline" | "state/restored" => {
            // Only a present payload replaces the state folded so far: a checkpoint whose payload
            // a newer checkpoint superseded (or a malformed event) must not erase it.
            if let Some(json) = data.get("stateJson").and_then(|value| value.as_str()) {
                // A full frame carries the conversation; a prefix frame leaves it to the
                // `message/*` facts folded above. The flag travels with the payload, so a
                // history that mixes both kinds still recovers.
                let from_events = data
                    .get("contextFromEvents")
                    .and_then(|value| value.as_bool())
                    .unwrap_or(false);
                // A prefix frame names the conversation it left out. Check that claim against
                // the rebuild as it stands *now*, the moment the frame is reached: facts
                // committed after it belong to a later state, so judging them against this
                // frame's hash would reject every resume taken before the next checkpoint.
                if from_events {
                    if let Some(expected) = data.get("stateDigest").and_then(|value| value.as_str())
                    {
                        let actual = super::recorder::context_digest(messages)?;
                        if actual != u64::from_str_radix(expected.trim(), 16).unwrap_or(actual) {
                            return Err(journal_error(format!(
                                "checkpoint state digest {expected} does not match the state \
                                 rebuilt from the journal"
                            )));
                        }
                    }
                }
                *state = Some(json.to_string());
                *context_from_events = from_events;
                if !from_events {
                    if let Ok(mut restored) = crate::state::AgentState::from_json_str(json) {
                        messages.clear();
                        message_ids.clear();
                        for message in std::mem::take(restored.context_mut()) {
                            push_message(messages, message_ids, message);
                        }
                        // A full frame's payload carries the conversation itself, so every
                        // message read from it is backed by the journal.
                        synthetic_message_ids.clear();
                        *conversation_changed = false;
                    }
                }
            }
            results.clear();
            result_times.clear();
            verifications.clear();
            extensions.clear();
        }
        // A replacement is the only fact that can drop messages: the conversation was
        // compacted and this event carries the list that replaced it, in full.
        "context/replaced" => {
            messages.clear();
            message_ids.clear();
            synthetic_message_ids.clear();
            *conversation_changed = true;
            if let Some(values) = data.get("messages").and_then(|value| value.as_array()) {
                for value in values {
                    if let Ok(message) = Msg::deserialize(value) {
                        push_message(messages, message_ids, message);
                    }
                }
            }
        }
        // A verification report is durable state, not optional telemetry: a payload that
        // cannot be decoded fails the projection instead of being skipped. A missing
        // `verification` key is the one tolerated case (Java guards with `!= null`).
        "verification/result" => {
            if let Some(value) = data.get("verification") {
                let report: TaskVerification = TaskVerification::deserialize(value)?;
                match verifications.iter_mut().find(|known| known.id == report.id) {
                    // Same id committed again: the later fact wins, in place.
                    Some(known) => *known = report,
                    None => verifications.push(report),
                }
            }
        }
        "action/end" => {
            // An explicit null is a missing result, not a result to decode: earlier
            // writers recorded the field unconditionally, and trying to parse it fails
            // the whole projection (and with it every resume of that session).
            if let Some(value) = data.get("result").filter(|value| !value.is_null()) {
                let id = json_str(&data, "toolCallId").unwrap_or_default();
                // Early native action payloads omitted the polymorphic discriminator.
                let mut value = value.clone();
                if let Some(object) = value.as_object_mut() {
                    object
                        .entry("type")
                        .or_insert_with(|| serde_json::json!("tool_result"));
                }
                results.insert(id.clone(), serde_json::from_value(value)?);
                result_times.insert(id, event.occurred_at);
            }
        }
        "tool/result" => {
            // The result message may be newer than the checkpoint (a batch that records only
            // the result commits no state). Folding it into the same recovery map as
            // `action/end` makes `restore()` answer the call even when the checkpoint does not.
            if let Some(value) = data.get("message") {
                if let Ok(message) = Msg::deserialize(value) {
                    for result in message.tool_result_blocks() {
                        if let Some(id) = result.id.clone() {
                            results.insert(id.clone(), result.clone());
                            result_times.insert(id, event.occurred_at);
                        }
                    }
                }
            }
        }
        // The message was already folded above; a rewrite is a presentation update, not an
        // outcome: keeping it out of `results` leaves the committed tool result authoritative.
        "x.rust.message.updated" => {}
        "recovery/applied" => {
            if let Some(ids) = data.get("interruptedRuns").and_then(|v| v.as_array()) {
                for id in ids.iter().filter_map(|v| v.as_str()) {
                    runs.remove(id);
                }
            }
            if let Some(ids) = data.get("resolvedToolCallIds").and_then(|v| v.as_array()) {
                for id in ids.iter().filter_map(|v| v.as_str()) {
                    uncertain.remove(id);
                }
            }
        }
        "run/start" => {
            if let Some(id) = &event.execution_run_id {
                runs.insert(id.clone());
            }
        }
        "run/end" => {
            if let Some(id) = &event.execution_run_id {
                runs.remove(id);
            }
        }
        other => {
            if !super::JournalEventTypes::is_builtin(other) {
                extensions.push(event.clone());
            }
        }
    }
    Ok(())
}

/// Applies the dispatch/outcome facts that decide whether a tool call is still uncertain.
///
/// Kept separate from [`apply_projection_event`] so a caller that only needs this set can fold
/// new events without materializing state checkpoints or transcripts.
fn apply_uncertain_tool_event(
    uncertain: &mut BTreeSet<String>,
    event_type: &str,
    data: &serde_json::Value,
) {
    match event_type {
        // `action/start` is the first durable fact of a tool execution. Treating it as
        // uncertain means a crash between "tool started" and "action/end" is recoverable
        // even when the writer never got to record `tool/dispatch`.
        "tool/dispatch" | "action/start" => {
            if let Some(id) = json_str(data, "toolCallId") {
                uncertain.insert(id);
            }
        }
        // A persisted tool result is the authoritative outcome, regardless of whether the
        // action observer managed to write `action/end` (a denied or plan-rejected call never
        // runs one). It must clear dispatch uncertainty; otherwise every later open demands
        // reconciliation for a settled call.
        //
        // `tool/deferred` says the same thing about *uncertainty* and nothing about the
        // conversation: a middleware that offloads a call answered it with a placeholder of its
        // own, so the message it carries is not part of the state's context. Folding it into the
        // transcript would splice a message the state never held - and make the next prefix
        // checkpoint's digest unverifiable.
        "tool/result" | "tool/deferred" => {
            if let Some(value) = data.get("message") {
                if let Ok(message) = crate::message::Msg::deserialize(value) {
                    for result in message.tool_result_blocks() {
                        if let Some(id) = result.id.as_deref() {
                            uncertain.remove(id);
                        }
                    }
                }
            }
        }
        // The attempt ended, so it is no longer *uncertain* — even when the tool failed before
        // producing a result (`result: null`). Leaving it uncertain would make every later open
        // of the session demand a reconciliation for a failure the run already recorded.
        "action/end" => {
            if let Some(id) = json_str(data, "toolCallId") {
                uncertain.remove(&id);
            }
        }
        _ => {}
    }
}

/// Appends one synthetic tool message per committed result the state does not carry yet.
///
/// The journal and the checkpoint are written by different batches: a result can be committed
/// while the newest checkpoint predates it. Restoring only the checkpoint then leaves the call
/// looking unanswered, and the next acting phase would execute the same effect again.
///
/// Returns the ids of the messages it appended. They have no backing `message/*` fact yet, so
/// a caller that hands this state to a recorder must not present them as already recorded
/// (see [`JournalProjection::synthetic_message_ids`]).
pub fn realign_tool_results(
    state: &mut crate::state::AgentState,
    results: &BTreeMap<String, ToolResultBlock>,
) -> Vec<String> {
    realign_tool_results_with_times(state, results, &BTreeMap::new())
}

/// [`realign_tool_results`], stamping each synthetic message with the time its outcome was
/// committed.
///
/// The timestamp is part of the message's serialized form (and so of a checkpoint digest):
/// using `occurred_at` instead of the wall clock keeps two reads of the same journal identical.
pub fn realign_tool_results_with_times(
    state: &mut crate::state::AgentState,
    results: &BTreeMap<String, ToolResultBlock>,
    occurred_at: &BTreeMap<String, i64>,
) -> Vec<String> {
    // Only a call the context still asks for is replayed: a result whose call was dropped from
    // the conversation (compaction replaced the context) must stay dropped, or the recovered
    // state would resurrect history the writer no longer holds.
    let mut used = HashSet::new();
    let mut answered = HashSet::new();
    for message in state.context() {
        used.extend(message.tool_use_blocks().map(|call| call.id.clone()));
        answered.extend(
            message
                .tool_result_blocks()
                .filter_map(|result| result.id.clone()),
        );
    }
    let pending: HashSet<String> = used.difference(&answered).cloned().collect();
    let mut added = Vec::new();
    for (id, result) in results {
        // A *suspended* result is a committed outcome as well, and skipping it re-opened the
        // bug the realignment exists to prevent: the call looked unanswered, so the next acting
        // phase re-entered a tool whose work had already been handed to an external executor
        // (#4104). The block keeps `state = Suspended`, so the model still sees that no result
        // exists yet — it is the request being replayed, not a fabricated answer.
        if !pending.contains(id) {
            continue;
        }
        let mut block = result.clone();
        block.id = Some(id.clone());
        let message_id = format!("recovered_{id}");
        let timestamp = occurred_at
            .get(id)
            .and_then(|at| chrono::DateTime::from_timestamp_millis(*at))
            .map(|at| at.naive_utc().format("%Y-%m-%d %H:%M:%S%.3f").to_string())
            .unwrap_or_default();
        state.context_mut().push(
            crate::message::MsgBuilder::new()
                .id(message_id.clone())
                .role(MsgRole::Tool)
                .content(vec![ContentBlock::ToolResult(block)])
                .timestamp(timestamp)
                .build(),
        );
        added.push(message_id);
    }
    added
}

/// Collects the committed tool outcomes in `events`, keyed by call id.
///
/// Both facts are authoritative: `action/end` carries the result the observer saw, and a
/// `tool/result` message is the result the invocation folded back into its context. Either may
/// be newer than the newest `state/checkpoint`, so a caller restoring that checkpoint must
/// replay these before acting on pending calls.
pub fn committed_tool_results(
    events: &[JournalEvent],
) -> crate::error::Result<BTreeMap<String, ToolResultBlock>> {
    Ok(committed_tool_results_with_times(events)?.0)
}

/// [`committed_tool_results`] plus the time each outcome's event was committed.
pub fn committed_tool_results_with_times(
    events: &[JournalEvent],
) -> crate::error::Result<(BTreeMap<String, ToolResultBlock>, BTreeMap<String, i64>)> {
    let mut results: BTreeMap<String, ToolResultBlock> = BTreeMap::new();
    let mut times: BTreeMap<String, i64> = BTreeMap::new();
    for event in events {
        // Parse only the two outcome-bearing types: a `state/checkpoint` payload repeats the
        // whole conversation and must not be materialized a second time here.
        match event.event_type.as_str() {
            "action/end" | "tool/result" => {}
            _ => continue,
        }
        let data = event.data()?;
        match event.event_type.as_str() {
            "action/end" => {
                let id = json_str(&data, "toolCallId").unwrap_or_default();
                // An explicit null is a missing result, not a result to decode.
                if let Some(value) = data.get("result").filter(|value| !value.is_null()) {
                    // Early native action payloads omitted the polymorphic discriminator.
                    let mut value = value.clone();
                    if let Some(object) = value.as_object_mut() {
                        object
                            .entry("type")
                            .or_insert_with(|| serde_json::json!("tool_result"));
                    }
                    results.insert(id.clone(), serde_json::from_value(value)?);
                    times.insert(id, event.occurred_at);
                }
            }
            "tool/result" => {
                if let Some(value) = data.get("message") {
                    if let Ok(message) = Msg::deserialize(value) {
                        for result in message.tool_result_blocks() {
                            if let Some(id) = result.id.clone() {
                                results.insert(id.clone(), result.clone());
                                times.insert(id, event.occurred_at);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    Ok((results, times))
}

/// Finalizes a projection replay: realigns the recovered state with facts an older checkpoint
/// may not contain.
pub(crate) fn finish_projection(
    fold: ProjectionFold,
    upper: u64,
) -> crate::error::Result<JournalProjection> {
    let ProjectionFold {
        mut state,
        uncertain,
        runs,
        results,
        result_times,
        verifications,
        extensions,
        messages,
        // The transcript is spent here: the projection carries a state whose `context` is whole.
        message_ids: _,
        context_from_events,
        conversation_changed,
        mut synthetic_message_ids,
    } = fold;
    {
        // Realign a recovered state with facts whose effect may be lost in an older
        // checkpoint: committed tool results, verification reports and extension events. Both
        // frame kinds also need their conversation spliced back in: a prefix frame deliberately
        // left the messages out (they are journalled once as `message/*` facts), and a full frame
        // only carries the conversation as of its own seq, which later facts supersede.
        if let Some(state_json) = &state {
            let splice = context_from_events || conversation_changed;
            if splice || !results.is_empty() || !extensions.is_empty() {
                let mut restored = crate::state::AgentState::from_json_str(state_json)?;
                if splice {
                    *restored.context_mut() = messages;
                    // Every message kept is backed by a fact; only a realignment may re-add one.
                    synthetic_message_ids.clear();
                }
                synthetic_message_ids.extend(realign_tool_results_with_times(
                    &mut restored,
                    &results,
                    &result_times,
                ));
                for extension in &extensions {
                    super::JournalEventCodecRegistry::default_registry()
                        .apply_extension(&mut restored, extension)?;
                }
                state = Some(restored.to_json()?);
            }
        }
    }

    Ok(JournalProjection {
        // The projection is written back after the head, even when an unreadable segment
        // truncated the replay: new facts must continue the committed chain, not refill a
        // hole nobody can read.
        as_of_seq: upper,
        state_json: state,
        uncertain_tool_calls: uncertain,
        active_runs: runs,
        verifications,
        synthetic_message_ids,
    })
}

impl JournalProjection {
    /// Walks a committed prefix and folds state, tool outcomes and live runs.
    pub async fn read(log: &dyn ThreadJournal) -> crate::error::Result<Self> {
        let views = replay_views(
            log,
            ViewSelection {
                projection: true,
                ..ViewSelection::default()
            },
            &mut |_| Ok(()),
        )
        .await?;
        Ok(views.projection.unwrap_or_default())
    }

    /// Restores the projected state, if a checkpoint exists.
    pub fn restore(&self) -> crate::error::Result<Option<crate::state::AgentState>> {
        match &self.state_json {
            Some(json) => Ok(Some(crate::state::AgentState::from_json_str(json)?)),
            None => Ok(None),
        }
    }

    /// Folds the events committed since `as_of_seq` onto this projection.
    ///
    /// A caller that keeps a projection across ticks pays only for the facts committed since
    /// the previous one instead of replaying a journal whose size is dominated by checkpoints.
    pub async fn catch_up(&mut self, log: &dyn ThreadJournal) -> crate::error::Result<()> {
        let head = log.head().await?;
        if head.seq < self.as_of_seq {
            // The journal was replaced or truncated underneath the projection: only a full
            // read describes the new chain.
            *self = Self::read(log).await?;
            return Ok(());
        }
        if head.seq == self.as_of_seq {
            return Ok(());
        }
        let mut fold = seeded_fold(
            self.state_json.clone(),
            self.uncertain_tool_calls.clone(),
            self.active_runs.clone(),
            self.verifications.clone(),
            self.synthetic_message_ids.clone(),
        )?;
        log.visit(self.as_of_seq, head.seq, &mut |event| {
            apply_projection_event(&mut fold, event)
        })
        .await?;
        *self = finish_projection(fold, head.seq)?;
        Ok(())
    }
}

/// Tracks only which tool calls a journal prefix left unanswered.
///
/// `settle` asks the journal one question — is any dispatched call still unanswered? — and a full
/// [`JournalProjection`] answers it by also decoding every checkpoint payload and rebuilding the
/// transcript, which is several megabytes per prompt. This type folds the same events but keeps
/// only the uncertainty set, so catching up costs the delta and nothing else.
#[derive(Debug, Default, Clone)]
pub struct UncertaintyTracker {
    /// Sequence the set describes.
    pub as_of_seq: u64,
    /// Calls with a dispatch (or start) and no terminal answer.
    pub uncertain_tool_calls: BTreeSet<String>,
}

impl UncertaintyTracker {
    /// Reads the uncertainty of a whole journal.
    pub async fn read(log: &dyn ThreadJournal) -> crate::error::Result<Self> {
        let head = log.head().await?;
        let mut tracker = Self::default();
        if head.seq > 0 {
            log.visit(0, head.seq, &mut |event| {
                apply_uncertain_tool_event(
                    &mut tracker.uncertain_tool_calls,
                    event.event_type.as_str(),
                    &event.data()?,
                );
                Ok(())
            })
            .await?;
        }
        tracker.as_of_seq = head.seq;
        Ok(tracker)
    }

    /// Folds the events committed since [`Self::as_of_seq`].
    pub async fn catch_up(&mut self, log: &dyn ThreadJournal) -> crate::error::Result<()> {
        let head = log.head().await?;
        let from = self.as_of_seq;
        if head.seq < from {
            // The journal was replaced or truncated underneath the tracker.
            *self = Self::read(log).await?;
            return Ok(());
        }
        if head.seq == from {
            return Ok(());
        }
        let mut uncertain = std::mem::take(&mut self.uncertain_tool_calls);
        let outcome = log
            .visit(from, head.seq, &mut |event| {
                apply_uncertain_tool_event(
                    &mut uncertain,
                    event.event_type.as_str(),
                    &event.data()?,
                );
                Ok(())
            })
            .await;
        self.uncertain_tool_calls = uncertain;
        outcome?;
        self.as_of_seq = head.seq;
        Ok(())
    }
}

/// Outstanding typed requests at a committed prefix; callers cannot invent tool outcomes.
///
/// Resolves a tool continuation against committed pending requests.
pub async fn continuation_turn(
    log: &dyn ThreadJournal,
    request_ids: &BTreeSet<String>,
) -> crate::error::Result<String> {
    if request_ids.is_empty() {
        return Err(journal_error("Tool result IDs are required"));
    }
    let requests = pending_interactions(log).await?;
    let mut turn: Option<String> = None;
    for id in request_ids {
        let request = requests
            .get(id)
            .ok_or_else(|| journal_error(format!("No pending external execution request: {id}")))?;
        let data = request.data()?;
        if data.get("kind").and_then(|v| v.as_str()) != Some("external_execution") {
            return Err(journal_error(format!(
                "No pending external execution request: {id}"
            )));
        }
        let request_turn = request
            .turn_id
            .as_deref()
            .filter(|t| !t.trim().is_empty())
            .ok_or_else(|| journal_error(format!("Pending request has no logical turn: {id}")))?;
        if let Some(existing) = &turn {
            if existing != request_turn {
                return Err(journal_error("Tool results belong to different turns"));
            }
        }
        turn = Some(request_turn.to_string());
    }
    turn.ok_or_else(|| journal_error("Tool result IDs are required"))
}

/// The unresolved interaction requests, keyed by request id.
pub async fn pending_interactions(
    log: &dyn ThreadJournal,
) -> crate::error::Result<BTreeMap<String, JournalEvent>> {
    let views = replay_views(
        log,
        ViewSelection {
            pending: true,
            ..ViewSelection::default()
        },
        &mut |_| Ok(()),
    )
    .await?;
    Ok(views.pending.unwrap_or_default())
}

/// Folds one `interaction/*` event into a pending-request map.
///
/// Callers that already hold the map at an earlier head can advance it incrementally.
pub fn apply_pending_event(
    pending: &mut BTreeMap<String, JournalEvent>,
    event: &JournalEvent,
) -> crate::error::Result<()> {
    let data = event.data()?;
    if event.event_type == "interaction/requested" {
        if let Some(id) = json_str(&data, "requestId") {
            pending.insert(id, event.clone());
        }
    }
    if event.event_type == "interaction/resolved" {
        if let Some(id) = json_str(&data, "requestId") {
            pending.remove(&id);
        }
    }
    Ok(())
}

/// A flat, client-facing transcript entry.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TranscriptEntry {
    pub id: String,
    pub role: String,
    pub content: String,
    pub timestamp_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_input: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_result: Option<String>,
}

/// Read-time export for clients that still consume flat transcript entries. Never writes.
pub fn transcript_entries(transcript: &Transcript) -> Vec<TranscriptEntry> {
    let mut entries = Vec::new();
    for message in &transcript.messages {
        let timestamp = timestamp_millis(&message.timestamp);
        // Tool results are exported as their own entries below, so they stay out of the text.
        let text = document_reference::render_message_text(message, false);
        let has_tools = message
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::ToolUse(_) | ContentBlock::ToolResult(_)));
        if !text.trim().is_empty() || !has_tools {
            entries.push(TranscriptEntry {
                id: message.id.clone(),
                role: role_name(message.role).to_string(),
                content: text,
                timestamp_ms: timestamp,
                tool_name: None,
                tool_input: None,
                tool_result: None,
            });
        }
        for (index, block) in message.content.iter().enumerate() {
            let id = format!("{}:{index}", message.id);
            match block {
                ContentBlock::ToolUse(call) => entries.push(TranscriptEntry {
                    id,
                    role: "TOOL".into(),
                    content: String::new(),
                    timestamp_ms: timestamp,
                    tool_name: Some(call.name.clone()),
                    tool_input: Some(serde_json::Value::Object(call.input.clone())),
                    tool_result: None,
                }),
                ContentBlock::ToolResult(result) => {
                    let output = tool_result_text(&result.output);
                    entries.push(TranscriptEntry {
                        id,
                        role: "TOOL".into(),
                        content: String::new(),
                        timestamp_ms: timestamp,
                        tool_name: result.name.clone(),
                        tool_input: None,
                        tool_result: Some(output),
                    });
                }
                _ => {}
            }
        }
    }
    entries
}

/// Renders a tool result for a flat transcript.
///
/// Text and document blocks become readable text. Anything else (images, audio) keeps the
/// existing JSON representation, because the flat entry has no place for a block — but a
/// document among them still collapses to its reference, so a mixed result never embeds the
/// document's base64 payload into the transcript.
fn tool_result_text(output: &[ContentBlock]) -> String {
    let textual = output
        .iter()
        .all(|block| matches!(block, ContentBlock::Text(_) | ContentBlock::Document(_)));
    if textual {
        return output
            .iter()
            .map(|block| match block {
                ContentBlock::Text(text) => text.text.clone(),
                ContentBlock::Document(document) => document_reference::render(document),
                _ => String::new(),
            })
            .collect::<Vec<_>>()
            // One line per block, like `Msg::text_content` / Java `getTextContent`: a document
            // reference must not be glued onto the preceding text.
            .join("\n");
    }
    if output
        .iter()
        .any(|block| matches!(block, ContentBlock::Document(_)))
    {
        let rendered: Vec<ContentBlock> = output.iter().map(reference_or_self).collect();
        return serde_json::to_string(&rendered).unwrap_or_default();
    }
    serde_json::to_string(output).unwrap_or_default()
}

/// Replaces a document block with its one-line reference, leaving every other block alone.
fn reference_or_self(block: &ContentBlock) -> ContentBlock {
    match block {
        ContentBlock::Document(document) => {
            ContentBlock::Text(TextBlock::new(document_reference::render(document)))
        }
        other => other.clone(),
    }
}

/// One JSONL row per transcript entry, mirroring `SessionTranscriptExport.jsonl`.
pub fn transcript_jsonl(transcript: &Transcript) -> String {
    let mut out = String::new();
    for entry in transcript_entries(transcript) {
        let mut row = serde_json::Map::new();
        row.insert("type".into(), serde_json::json!("message"));
        row.insert("id".into(), serde_json::json!(entry.id));
        row.insert("role".into(), serde_json::json!(entry.role));
        row.insert("content".into(), serde_json::json!(entry.content));
        row.insert(
            "timestamp".into(),
            serde_json::json!(entry.timestamp_ms as f64 / 1000.0),
        );
        if let Some(tool) = &entry.tool_name {
            row.insert("toolName".into(), serde_json::json!(tool));
        }
        if let Some(input) = &entry.tool_input {
            row.insert("toolInput".into(), input.clone());
        }
        if let Some(result) = &entry.tool_result {
            row.insert("toolResult".into(), serde_json::json!(result));
        }
        out.push_str(&serde_json::Value::Object(row).to_string());
        out.push('\n');
    }
    out
}

fn role_name(role: MsgRole) -> &'static str {
    match role {
        MsgRole::System => "SYSTEM",
        MsgRole::User => "USER",
        MsgRole::Assistant => "ASSISTANT",
        MsgRole::Tool => "TOOL",
    }
}

fn json_str(value: &serde_json::Value, key: &str) -> Option<String> {
    value.get(key).and_then(|v| v.as_str()).map(str::to_string)
}

/// Parses the SDK timestamp format; unparsable timestamps report `0` like the Java export.
fn timestamp_millis(timestamp: &str) -> i64 {
    chrono::NaiveDateTime::parse_from_str(timestamp, "%Y-%m-%d %H:%M:%S%.3f")
        .map(|dt| dt.and_utc().timestamp_millis())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use super::*;
    use crate::journal::{
        AtomicJournalStorage, AtomicThreadJournal, MemoryJournalStorage, ThreadJournal, Writer,
    };
    use crate::message::TextBlock;
    use crate::message::ToolResultState;

    /// Renders a text-only block list for transcript/result fixtures.
    fn text_blocks(text: &str) -> Vec<ContentBlock> {
        vec![ContentBlock::Text(TextBlock::new(text))]
    }

    /// A state whose assistant message asked for `call_id` and has no result yet.
    fn state_with_pending_call(call_id: &str) -> crate::state::AgentState {
        let mut state = crate::state::AgentState::builder().session_id("s1").build();
        state
            .context_mut()
            .push(Msg::assistant_blocks(vec![ContentBlock::ToolUse(
                crate::message::ToolUseBlock::new(call_id, "create_order", Default::default()),
            )]));
        state
    }

    /// A consumed fold must yield a replaced message once, in first-seen order.
    ///
    /// `turn/output` carries the message id the fold already holds, with the text the turn
    /// actually ended with. Taking messages out by id (instead of cloning them) is only correct
    /// while the ordered ids are unique - this pins that: two events, two messages, one entry
    /// for the replaced id, and it carries the newer text.
    #[test]
    fn finish_transcript_yields_a_replaced_message_once() {
        let mut fold = TranscriptFold::default();
        let user = Msg::user("first");
        let assistant = Msg::assistant("second");
        apply_transcript_event(
            &mut fold,
            &event(
                1,
                "message/user",
                None,
                None,
                serde_json::json!({ "message": serde_json::to_value(&user).unwrap() }),
            ),
        )
        .expect("a user message folds");
        apply_transcript_event(
            &mut fold,
            &event(
                2,
                "message/assistant",
                None,
                None,
                serde_json::json!({ "message": serde_json::to_value(&assistant).unwrap() }),
            ),
        )
        .expect("an assistant message folds");
        let mut rewritten = assistant.clone();
        *rewritten.content_mut() = text_blocks("second, rewritten");
        apply_transcript_event(
            &mut fold,
            &event(
                3,
                "turn/output",
                None,
                None,
                serde_json::json!({ "message": serde_json::to_value(&rewritten).unwrap() }),
            ),
        )
        .expect("a turn output replaces the assistant message");

        let transcript = finish_transcript(fold, 3);
        assert_eq!(transcript.messages.len(), 2, "the replaced id appears once");
        assert_eq!(transcript.messages[0].id(), user.id());
        assert_eq!(transcript.messages[1].id(), assistant.id());
        let text = match &transcript.messages[1].content()[0] {
            ContentBlock::Text(text) => text.text.clone(),
            other => panic!("expected a text block, got {other:?}"),
        };
        assert_eq!(text, "second, rewritten", "the newer text wins");
    }

    fn event(
        seq: u64,
        kind: &str,
        run: Option<&str>,
        turn: Option<&str>,
        payload: serde_json::Value,
    ) -> JournalEvent {
        JournalEvent::new(
            format!("e{seq}"),
            seq,
            0,
            kind,
            run.map(str::to_string),
            turn.map(str::to_string),
            true,
            payload.to_string(),
        )
        .unwrap()
    }

    async fn journal() -> (
        Arc<dyn AtomicJournalStorage>,
        Arc<dyn ThreadJournal>,
        Writer,
    ) {
        let storage: Arc<dyn AtomicJournalStorage> = Arc::new(MemoryJournalStorage::new());
        let log: Arc<dyn ThreadJournal> =
            Arc::new(AtomicThreadJournal::new(Arc::clone(&storage), "s1"));
        let writer = log.acquire("run-1", Duration::from_secs(60)).await.unwrap();
        (storage, log, writer)
    }

    async fn commit(
        log: &dyn ThreadJournal,
        writer: &Writer,
        batch: &str,
        events: &[JournalEvent],
    ) {
        let head = log.head().await.unwrap();
        log.commit(writer, batch, head.seq, events).await.unwrap();
    }

    /// One replay must produce exactly what the per-view readers produce.
    ///
    /// Opening a recorder now folds projection and transcript in a single pass; a divergence
    /// between the combined fold and the standalone readers would silently change what a
    /// resumed run sees, so they are compared on the same journal.
    #[tokio::test]
    async fn one_replay_matches_the_individual_views() {
        let (_storage, log, writer) = journal().await;
        commit(
            &*log,
            &writer,
            "b1",
            &[
                event(
                    1,
                    "run/start",
                    Some("run-1"),
                    Some("t1"),
                    serde_json::json!({}),
                ),
                event(
                    2,
                    "message/user",
                    Some("run-1"),
                    Some("t1"),
                    serde_json::json!({ "message": Msg::user("hello") }),
                ),
                event(
                    3,
                    "interaction/requested",
                    Some("run-1"),
                    Some("t1"),
                    serde_json::json!({ "requestId": "r1", "kind": "external_execution" }),
                ),
                event(
                    4,
                    "state/checkpoint",
                    Some("run-1"),
                    Some("t1"),
                    serde_json::json!({ "stateJson": crate::state::AgentState::default().to_json().unwrap() }),
                ),
            ],
        )
        .await;

        let (projection, tx) = open_views(&*log, &mut |_| Ok(())).await.unwrap();
        assert_eq!(projection, JournalProjection::read(&*log).await.unwrap());
        assert_eq!(tx, super::transcript(&*log).await.unwrap());

        let (turns, pending) = admission_views(&*log).await.unwrap();
        assert_eq!(turns, TurnViews::read(&*log).await.unwrap());
        assert_eq!(pending, pending_interactions(&*log).await.unwrap());
        assert_eq!(pending.len(), 1);
    }

    #[tokio::test]
    async fn turns_track_running_interrupted_and_completed_statuses() {
        let (_storage, log, writer) = journal().await;
        commit(
            &*log,
            &writer,
            "b1",
            &[
                event(
                    1,
                    "run/start",
                    Some("run-1"),
                    Some("t1"),
                    serde_json::json!({}),
                ),
                event(
                    2,
                    "input/received",
                    None,
                    Some("t1"),
                    serde_json::json!({ "messages": [Msg::user("hello")] }),
                ),
            ],
        )
        .await;

        let turns = TurnViews::read(&*log).await.unwrap();
        assert_eq!(turns.turns.len(), 1);
        let turn = turns.latest().unwrap();
        assert_eq!(turn.turn_id, "t1");
        assert_eq!(turn.run_id.as_deref(), Some("run-1"));
        assert_eq!(turn.status, "running");
        assert!(!turn.ended());
        assert_eq!(turns.inputs_of("t1").len(), 1);

        commit(
            &*log,
            &writer,
            "b2",
            &[event(
                3,
                "run/end",
                Some("run-1"),
                Some("t1"),
                serde_json::json!({ "status": "interrupted" }),
            )],
        )
        .await;
        let turns = TurnViews::read(&*log).await.unwrap();
        // Interrupted turns are not terminal: they can still be resumed.
        assert_eq!(turns.latest().unwrap().status, "interrupted");
        assert!(!turns.latest().unwrap().ended());
    }

    #[tokio::test]
    async fn cancelled_turns_are_terminal() {
        let (_storage, log, writer) = journal().await;
        commit(
            &*log,
            &writer,
            "b1",
            &[
                event(
                    1,
                    "run/start",
                    Some("run-1"),
                    Some("t1"),
                    serde_json::json!({}),
                ),
                event(2, "turn/cancelled", None, Some("t1"), serde_json::json!({})),
            ],
        )
        .await;
        let turns = TurnViews::read(&*log).await.unwrap();
        assert!(turns.latest().unwrap().ended());
    }

    #[tokio::test]
    async fn failed_turns_are_terminal() {
        let (_storage, log, writer) = journal().await;
        commit(
            &*log,
            &writer,
            "b1",
            &[
                event(
                    1,
                    "run/start",
                    Some("run-1"),
                    Some("t1"),
                    serde_json::json!({}),
                ),
                event(
                    2,
                    "run/end",
                    Some("run-1"),
                    Some("t1"),
                    serde_json::json!({ "status": "failed" }),
                ),
            ],
        )
        .await;
        let turns = TurnViews::read(&*log).await.unwrap();
        assert!(turns.latest().unwrap().ended());
    }

    #[tokio::test]
    async fn state_restored_resets_earlier_turns() {
        let (_storage, log, writer) = journal().await;
        commit(
            &*log,
            &writer,
            "b1",
            &[
                event(
                    1,
                    "run/start",
                    Some("run-1"),
                    Some("t1"),
                    serde_json::json!({}),
                ),
                event(2, "state/restored", None, None, serde_json::json!({})),
                event(
                    3,
                    "run/start",
                    Some("run-2"),
                    Some("t2"),
                    serde_json::json!({}),
                ),
            ],
        )
        .await;
        let turns = TurnViews::read(&*log).await.unwrap();
        assert_eq!(turns.turns.len(), 1);
        assert_eq!(turns.latest().unwrap().turn_id, "t2");
    }

    #[tokio::test]
    async fn transcript_keeps_first_message_but_lets_output_replace_it() {
        let (_storage, log, writer) = journal().await;
        let mut assistant = Msg::assistant("partial");
        assistant.id = "a1".into();
        let mut final_msg = Msg::assistant("final answer");
        final_msg.id = "a1".into();
        let mut user = Msg::user("hi");
        user.id = "u1".into();
        commit(
            &*log,
            &writer,
            "b1",
            &[
                event(
                    1,
                    "message/user",
                    Some("run-1"),
                    Some("t1"),
                    serde_json::json!({ "message": user }),
                ),
                event(
                    2,
                    "message/assistant",
                    Some("run-1"),
                    Some("t1"),
                    serde_json::json!({ "message": assistant }),
                ),
                event(
                    3,
                    "turn/output",
                    Some("run-1"),
                    Some("t1"),
                    serde_json::json!({ "message": final_msg }),
                ),
            ],
        )
        .await;
        let transcript = transcript(&*log).await.unwrap();
        assert_eq!(transcript.as_of_seq, 3);
        assert_eq!(transcript.messages.len(), 2);
        assert_eq!(transcript.messages[0].id, "u1");
        assert_eq!(transcript.messages[1].text_content(), "final answer");
    }

    #[tokio::test]
    async fn projection_recovers_state_and_flags_uncertain_tool_calls() {
        let (_storage, log, writer) = journal().await;
        let mut state = crate::state::AgentState::builder().session_id("s1").build();
        state.summary = "checkpoint".into();
        commit(
            &*log,
            &writer,
            "b1",
            &[
                event(
                    1,
                    "state/checkpoint",
                    Some("run-1"),
                    Some("t1"),
                    serde_json::json!({ "stateJson": state.to_json().unwrap() }),
                ),
                event(
                    2,
                    "tool/dispatch",
                    Some("run-1"),
                    Some("t1"),
                    serde_json::json!({ "toolCallId": "call-1" }),
                ),
                event(
                    3,
                    "run/start",
                    Some("run-1"),
                    Some("t1"),
                    serde_json::json!({}),
                ),
            ],
        )
        .await;

        let projection = JournalProjection::read(&*log).await.unwrap();
        assert_eq!(projection.as_of_seq, 3);
        assert!(projection.uncertain_tool_calls.contains("call-1"));
        assert!(projection.active_runs.contains("run-1"));
        assert_eq!(projection.restore().unwrap().unwrap().summary, "checkpoint");
    }

    #[tokio::test]
    async fn action_end_clears_uncertainty_and_replays_the_result() {
        let (_storage, log, writer) = journal().await;
        let state = state_with_pending_call("call-1");
        let result = ToolResultBlock::new(
            "call-1",
            "create_order",
            text_blocks("Order ORD-42 confirmed"),
        );
        commit(
            &*log,
            &writer,
            "b1",
            &[
                event(
                    1,
                    "state/checkpoint",
                    Some("run-1"),
                    Some("t1"),
                    serde_json::json!({ "stateJson": state.to_json().unwrap() }),
                ),
                event(
                    2,
                    "tool/dispatch",
                    Some("run-1"),
                    Some("t1"),
                    serde_json::json!({ "toolCallId": "call-1" }),
                ),
                event(
                    3,
                    "action/end",
                    Some("run-1"),
                    Some("t1"),
                    serde_json::json!({ "toolCallId": "call-1", "result": serde_json::to_value(&result).unwrap() }),
                ),
                event(4, "run/end", Some("run-1"), Some("t1"), serde_json::json!({ "status": "completed" })),
            ],
        )
        .await;

        let projection = JournalProjection::read(&*log).await.unwrap();
        assert!(projection.uncertain_tool_calls.is_empty());
        assert!(projection.active_runs.is_empty());
        // The recovered state carries a synthetic tool-result message for the committed result.
        let restored = projection.restore().unwrap().unwrap();
        let recovered: Vec<_> = restored
            .context
            .iter()
            .filter(|m| m.id.starts_with("recovered_call-1"))
            .collect();
        assert_eq!(recovered.len(), 1);
    }

    /// A recovered tool result that only the realignment synthesized has no `message/*` fact
    /// behind it, so a recorder baseline must not count it as already recorded. Its timestamp
    /// comes from the committed event (not the wall clock), so two reads agree byte for byte.
    #[tokio::test]
    async fn a_realigned_tool_result_is_marked_synthetic_until_a_fact_backs_it() {
        let (_storage, log, writer) = journal().await;
        let state = state_with_pending_call("call-1");
        let result = ToolResultBlock::new(
            "call-1",
            "create_order",
            text_blocks("Order ORD-42 confirmed"),
        );
        commit(
            &*log,
            &writer,
            "b1",
            &[
                event(
                    1,
                    "state/checkpoint",
                    Some("run-1"),
                    Some("t1"),
                    serde_json::json!({ "stateJson": state.to_json().unwrap() }),
                ),
                event(
                    2,
                    "action/end",
                    Some("run-1"),
                    Some("t1"),
                    serde_json::json!({
                        "toolCallId": "call-1",
                        "result": serde_json::to_value(&result).unwrap(),
                    }),
                ),
            ],
        )
        .await;

        let mut projection = JournalProjection::read(&*log).await.unwrap();
        assert_eq!(
            projection
                .synthetic_message_ids
                .iter()
                .cloned()
                .collect::<Vec<_>>(),
            vec!["recovered_call-1".to_string()]
        );
        let restored = projection.restore().unwrap().expect("state");
        let recovered = restored
            .context()
            .iter()
            .find(|message| message.id == "recovered_call-1")
            .expect("the committed outcome must be realigned into the state");
        assert_eq!(
            recovered.timestamp, "1970-01-01 00:00:00.000",
            "the synthetic timestamp comes from the committed event, not the wall clock"
        );
        assert_eq!(projection, JournalProjection::read(&*log).await.unwrap());

        // The marker survives a catch-up that folds unrelated facts ...
        commit(
            &*log,
            &writer,
            "b2",
            &[event(
                3,
                "message/user",
                Some("run-1"),
                Some("t1"),
                serde_json::json!({ "message": Msg::user("later") }),
            )],
        )
        .await;
        projection.catch_up(&*log).await.unwrap();
        assert!(
            projection
                .synthetic_message_ids
                .contains("recovered_call-1"),
            "an unrelated fact must not pass the recovered message off as recorded"
        );

        // ... and clears once a journal fact actually carries the message.
        commit(
            &*log,
            &writer,
            "b3",
            &[event(
                4,
                "tool/result",
                Some("run-1"),
                Some("t1"),
                serde_json::json!({ "message": recovered.clone() }),
            )],
        )
        .await;
        projection.catch_up(&*log).await.unwrap();
        assert!(
            projection.synthetic_message_ids.is_empty(),
            "a message fact now backs the recovered message"
        );
    }

    #[tokio::test]
    async fn a_committed_suspended_result_is_realigned_so_the_tool_is_not_run_again() {
        // #4104: a suspended call has no result the model can use, but its request *was*
        // dispatched and is waiting on an external executor. Leaving it out of the recovered
        // context made the next acting phase enter the tool a second time.
        let (_storage, log, writer) = journal().await;
        let state = state_with_pending_call("call-1");
        let result = ToolResultBlock::new("call-1", "await_approval", text_blocks("pending"))
            .with_state(ToolResultState::Suspended);
        commit(
            &*log,
            &writer,
            "b1",
            &[
                event(
                    1,
                    "state/checkpoint",
                    Some("run-1"),
                    Some("t1"),
                    serde_json::json!({ "stateJson": state.to_json().unwrap() }),
                ),
                event(
                    2,
                    "action/end",
                    Some("run-1"),
                    Some("t1"),
                    serde_json::json!({ "toolCallId": "call-1", "result": serde_json::to_value(&result).unwrap() }),
                ),
                event(3, "run/end", Some("run-1"), Some("t1"), serde_json::json!({ "status": "suspended" })),
            ],
        )
        .await;

        let projection = JournalProjection::read(&*log).await.unwrap();
        let restored = projection.restore().unwrap().unwrap();
        let replayed = restored
            .context
            .iter()
            .flat_map(|message| message.tool_result_blocks())
            .find(|block| block.id.as_deref() == Some("call-1"))
            .expect("the suspended request must be replayed into the context");
        assert!(replayed.is_suspended());
    }

    /// A full checkpoint carries the conversation only as of its own seq. Facts after it
    /// (`message/*`, `context/replaced`, committed tool outcomes) own the rebuild: a snapshot
    /// published after them must seed the next replay with that rebuilt conversation. Seeding
    /// the stale checkpoint context (plus synthesized results for calls compaction dropped)
    /// made the next prefix checkpoint's digest fail against the live conversation.
    #[tokio::test]
    async fn a_snapshot_after_a_full_checkpoint_seeds_the_conversation_from_the_facts() {
        let (_storage, log, writer) = journal().await;
        let mut initial = crate::state::AgentState::builder().session_id("s1").build();
        initial.context_mut().push(Msg::user("start"));
        let call = |id: &str| {
            Msg::assistant_blocks(vec![ContentBlock::ToolUse(
                crate::message::ToolUseBlock::new(id, "search", Default::default()),
            )])
        };
        let result = |id: &str| ToolResultBlock::new(id, "search", text_blocks("found"));
        let answered = crate::message::MsgBuilder::new()
            .id("t1")
            .role(MsgRole::Tool)
            .content(vec![ContentBlock::ToolResult(result("call-1"))])
            .build();
        let summary = Msg::user("compacted summary");
        let second = call("call-2");
        let answered_second = crate::message::MsgBuilder::new()
            .id("t2")
            .role(MsgRole::Tool)
            .content(vec![ContentBlock::ToolResult(result("call-2"))])
            .build();
        let final_message = Msg::assistant("done");

        let full = serde_json::json!({ "stateJson": initial.to_json().unwrap() });
        let replaced = serde_json::json!({
            "reason": "after_acting",
            "messages": [
                serde_json::to_value(&summary).unwrap(),
                serde_json::to_value(&second).unwrap(),
            ],
            "previousAsOfSeq": 0,
        });
        let live_messages = vec![
            summary.clone(),
            second.clone(),
            answered_second.clone(),
            final_message.clone(),
        ];
        let mut live = crate::state::AgentState::builder().session_id("s1").build();
        *live.context_mut() = live_messages.clone();
        let digest = super::super::recorder::context_digest(&live_messages).unwrap();
        let prefix = serde_json::json!({
            "projectorVersion": 1,
            "contextFromEvents": true,
            "stateDigest": format!("{digest:016x}"),
            "stateJson": serde_json::to_string(&crate::state::SansContext(&live)).unwrap(),
            "reason": "run_completed",
        });

        commit(
            &*log,
            &writer,
            "b1",
            &[
                event(1, "state/checkpoint", Some("run-1"), Some("t1"), full),
                event(
                    2,
                    "message/assistant",
                    Some("run-1"),
                    Some("t1"),
                    serde_json::json!({ "message": call("call-1") }),
                ),
                event(
                    3,
                    "action/end",
                    Some("run-1"),
                    Some("t1"),
                    serde_json::json!({
                        "toolCallId": "call-1",
                        "result": serde_json::to_value(result("call-1")).unwrap(),
                    }),
                ),
                event(
                    4,
                    "message/assistant",
                    Some("run-1"),
                    Some("t1"),
                    serde_json::json!({ "message": answered }),
                ),
                event(5, "context/replaced", Some("run-1"), Some("t1"), replaced),
                event(
                    6,
                    "tool/result",
                    Some("run-1"),
                    Some("t1"),
                    serde_json::json!({ "message": answered_second }),
                ),
            ],
        )
        .await;

        let published = log
            .publish_snapshot(&writer, crate::journal::JournalRetention::OFF)
            .await
            .unwrap();
        assert_eq!(published, Some(6));

        commit(
            &*log,
            &writer,
            "b2",
            &[
                event(
                    7,
                    "message/assistant",
                    Some("run-1"),
                    Some("t1"),
                    serde_json::json!({ "message": final_message }),
                ),
                event(8, "state/checkpoint", Some("run-1"), Some("t1"), prefix),
            ],
        )
        .await;

        let projection = JournalProjection::read(&*log).await.unwrap();
        let restored = projection.restore().unwrap().unwrap();
        let ids: Vec<&str> = restored
            .context()
            .iter()
            .map(|message| message.id.as_str())
            .collect();
        assert_eq!(
            ids,
            vec![
                summary.id.as_str(),
                second.id.as_str(),
                answered_second.id.as_str(),
                final_message.id.as_str()
            ]
        );
        assert!(projection.synthetic_message_ids.is_empty());
    }

    /// A published snapshot is only a cache. One written by an older build whose projection
    /// carried a stale conversation (plus synthesized recovered results) must not wedge the
    /// session: when the chain below it is still on disk, the read discards it and rebuilds.
    #[tokio::test]
    async fn a_snapshot_that_does_not_replay_is_rebuilt_from_the_chain() {
        let (storage, log, writer) = journal().await;
        let mut initial = crate::state::AgentState::builder().session_id("s1").build();
        initial.context_mut().push(Msg::user("start"));
        let summary = Msg::user("compacted summary");
        let final_message = Msg::assistant("done");
        let live_messages = vec![summary.clone(), final_message.clone()];
        let mut live = crate::state::AgentState::builder().session_id("s1").build();
        *live.context_mut() = live_messages.clone();
        let digest = super::super::recorder::context_digest(&live_messages).unwrap();
        commit(
            &*log,
            &writer,
            "b1",
            &[
                event(
                    1,
                    "state/checkpoint",
                    Some("run-1"),
                    Some("t1"),
                    serde_json::json!({ "stateJson": initial.to_json().unwrap() }),
                ),
                event(
                    2,
                    "context/replaced",
                    Some("run-1"),
                    Some("t1"),
                    serde_json::json!({
                        "reason": "after_acting",
                        "messages": [serde_json::to_value(&summary).unwrap()],
                        "previousAsOfSeq": 0,
                    }),
                ),
            ],
        )
        .await;
        let published = log
            .publish_snapshot(&writer, crate::journal::JournalRetention::OFF)
            .await
            .unwrap();
        assert_eq!(published, Some(2));

        // Simulate an older snapshot: its projection's conversation carries a stale message no
        // journal fact backs.
        let pointer_path = "s1/snapshot.json";
        let stored = storage.read(pointer_path).await.unwrap().expect("pointer");
        let mut pointer: crate::journal::SnapshotPointer =
            serde_json::from_slice(&stored.bytes).unwrap();
        let object_path = crate::journal::snapshot::object_path("s1", &pointer.hash);
        let object = storage.read(&object_path).await.unwrap().expect("object");
        let mut snapshot: crate::journal::JournalSnapshot =
            serde_json::from_slice(&object.bytes).unwrap();
        let mut aged = crate::state::AgentState::from_json_str(
            snapshot.projection.state_json.as_deref().expect("state"),
        )
        .unwrap();
        aged.context_mut().push(
            crate::message::MsgBuilder::new()
                .id("recovered_call-stale")
                .role(MsgRole::Tool)
                .content(vec![ContentBlock::ToolResult(ToolResultBlock::new(
                    "call-stale",
                    "search",
                    text_blocks("found"),
                ))])
                .build(),
        );
        snapshot.projection.state_json = Some(aged.to_json().unwrap());
        let bytes = serde_json::to_vec(&snapshot).unwrap();
        let hash = crate::journal::snapshot::hash_hex(&bytes);
        assert!(storage
            .compare_and_set(
                &crate::journal::snapshot::object_path("s1", &hash),
                0,
                &bytes
            )
            .await
            .unwrap());
        pointer.hash = hash;
        assert!(storage
            .compare_and_set(
                pointer_path,
                stored.version,
                &serde_json::to_vec(&pointer).unwrap()
            )
            .await
            .unwrap());

        commit(
            &*log,
            &writer,
            "b2",
            &[
                event(
                    3,
                    "message/assistant",
                    Some("run-1"),
                    Some("t1"),
                    serde_json::json!({ "message": final_message }),
                ),
                event(
                    4,
                    "state/checkpoint",
                    Some("run-1"),
                    Some("t1"),
                    serde_json::json!({
                        "projectorVersion": 1,
                        "contextFromEvents": true,
                        "stateDigest": format!("{digest:016x}"),
                        "stateJson": serde_json::to_string(&crate::state::SansContext(&live)).unwrap(),
                        "reason": "run_completed",
                    }),
                ),
            ],
        )
        .await;

        let projection = JournalProjection::read(&*log).await.unwrap();
        let restored = projection.restore().unwrap().unwrap();
        let ids: Vec<&str> = restored
            .context()
            .iter()
            .map(|message| message.id.as_str())
            .collect();
        assert_eq!(ids, vec![summary.id.as_str(), final_message.id.as_str()]);
    }

    #[tokio::test]
    async fn a_projection_catches_up_without_replaying_the_state() {
        let (_storage, log, writer) = journal().await;
        commit(
            &*log,
            &writer,
            "b1",
            &[
                event(
                    1,
                    "tool/dispatch",
                    Some("run-1"),
                    Some("t1"),
                    serde_json::json!({ "toolCallId": "call-1" }),
                ),
                event(
                    2,
                    "action/start",
                    Some("run-1"),
                    Some("t1"),
                    serde_json::json!({ "toolCallId": "call-2" }),
                ),
            ],
        )
        .await;

        let mut view = JournalProjection::read(&*log).await.unwrap();
        assert_eq!(view.as_of_seq, 2);
        assert_eq!(
            view.uncertain_tool_calls
                .iter()
                .cloned()
                .collect::<Vec<_>>(),
            vec!["call-1".to_string(), "call-2".to_string()]
        );

        let result = ToolResultBlock::new("call-2", "tool", text_blocks("ok"));
        let message = crate::message::MsgBuilder::new()
            .role(MsgRole::Tool)
            .content(vec![ContentBlock::ToolResult(result)])
            .build();
        commit(
            &*log,
            &writer,
            "b2",
            &[
                event(
                    3,
                    "action/end",
                    Some("run-1"),
                    Some("t1"),
                    serde_json::json!({ "toolCallId": "call-1", "result": null }),
                ),
                event(
                    4,
                    "tool/result",
                    Some("run-1"),
                    Some("t1"),
                    serde_json::json!({ "message": message }),
                ),
            ],
        )
        .await;

        view.catch_up(&*log).await.unwrap();
        assert_eq!(view.as_of_seq, 4);
        assert!(view.uncertain_tool_calls.is_empty());
        assert_eq!(view, JournalProjection::read(&*log).await.unwrap());
    }

    #[tokio::test]
    async fn action_end_with_a_null_result_does_not_break_the_projection() {
        // Earlier writers recorded the field unconditionally. A null result means "no result
        // captured", not a payload to decode: failing here used to make every resume of the
        // session fail with a JSON error.
        let (_storage, log, writer) = journal().await;
        let state = crate::state::AgentState::builder().session_id("s1").build();
        commit(
            &*log,
            &writer,
            "b1",
            &[
                event(
                    1,
                    "state/checkpoint",
                    Some("run-1"),
                    Some("t1"),
                    serde_json::json!({ "stateJson": state.to_json().unwrap() }),
                ),
                event(
                    2,
                    "action/end",
                    Some("run-1"),
                    Some("t1"),
                    serde_json::json!({ "toolCallId": "call-1", "result": null }),
                ),
            ],
        )
        .await;

        let projection = JournalProjection::read(&*log).await.unwrap();
        assert_eq!(projection.as_of_seq, 2);
        assert!(projection.uncertain_tool_calls.is_empty());
    }

    #[tokio::test]
    async fn an_action_start_alone_marks_the_tool_uncertain() {
        // A crash between "tool started" and its result must be recoverable even when the
        // writer never recorded `tool/dispatch`: the side effect may already have happened.
        let (_storage, log, writer) = journal().await;
        let state = crate::state::AgentState::builder().session_id("s1").build();
        commit(
            &*log,
            &writer,
            "b1",
            &[
                event(
                    1,
                    "state/checkpoint",
                    Some("run-1"),
                    Some("t1"),
                    serde_json::json!({ "stateJson": state.to_json().unwrap() }),
                ),
                event(
                    2,
                    "action/start",
                    Some("run-1"),
                    Some("t1"),
                    serde_json::json!({ "toolCallId": "call-crash" }),
                ),
            ],
        )
        .await;

        let projection = JournalProjection::read(&*log).await.unwrap();
        assert!(
            projection.uncertain_tool_calls.contains("call-crash"),
            "{:?}",
            projection.uncertain_tool_calls
        );
    }

    #[tokio::test]
    async fn a_persisted_tool_result_clears_dispatch_uncertainty() {
        // A denied or plan-rejected call writes `tool/result` without a matching `action/end`.
        // It is settled, so a later open must not demand a reconciliation.
        let (_storage, log, writer) = journal().await;
        let state = crate::state::AgentState::builder().session_id("s1").build();
        let result = ToolResultBlock::new(
            "call-denied",
            "write_file",
            text_blocks("Permission denied by rules"),
        )
        .with_state(ToolResultState::Denied);
        let msg = Msg::builder()
            .role(MsgRole::Tool)
            .content(vec![ContentBlock::ToolResult(result)])
            .build();
        commit(
            &*log,
            &writer,
            "b1",
            &[
                event(
                    1,
                    "state/checkpoint",
                    Some("run-1"),
                    Some("t1"),
                    serde_json::json!({ "stateJson": state.to_json().unwrap() }),
                ),
                event(
                    2,
                    "tool/dispatch",
                    Some("run-1"),
                    Some("t1"),
                    serde_json::json!({ "toolCallId": "call-denied" }),
                ),
                event(
                    3,
                    "tool/result",
                    Some("run-1"),
                    Some("t1"),
                    serde_json::json!({ "message": msg }),
                ),
            ],
        )
        .await;

        let projection = JournalProjection::read(&*log).await.unwrap();
        assert!(
            projection.uncertain_tool_calls.is_empty(),
            "{:?}",
            projection.uncertain_tool_calls
        );
    }

    #[tokio::test]
    async fn recovery_fact_resolves_runs_and_tool_calls() {
        let (_storage, log, writer) = journal().await;
        let state = crate::state::AgentState::builder().session_id("s1").build();
        commit(
            &*log,
            &writer,
            "b1",
            &[
                event(
                    1,
                    "state/checkpoint",
                    Some("run-1"),
                    Some("t1"),
                    serde_json::json!({ "stateJson": state.to_json().unwrap() }),
                ),
                event(2, "run/start", Some("run-1"), Some("t1"), serde_json::json!({})),
                event(3, "tool/dispatch", Some("run-1"), Some("t1"), serde_json::json!({ "toolCallId": "call-9" })),
                event(
                    4,
                    "recovery/applied",
                    Some("run-9"),
                    None,
                    serde_json::json!({ "interruptedRuns": ["run-1"], "resolvedToolCallIds": ["call-9"] }),
                ),
            ],
        )
        .await;
        let projection = JournalProjection::read(&*log).await.unwrap();
        assert!(projection.active_runs.is_empty());
        assert!(projection.uncertain_tool_calls.is_empty());
    }

    #[tokio::test]
    async fn pending_interactions_are_added_and_removed() {
        let (_storage, log, writer) = journal().await;
        commit(
            &*log,
            &writer,
            "b1",
            &[
                event(
                    1,
                    "interaction/requested",
                    Some("run-1"),
                    Some("t1"),
                    serde_json::json!({ "requestId": "r1", "kind": "external_execution", "call": { "type": "tool_use", "id": "r1", "name": "create_order", "input": {} } }),
                ),
            ],
        )
        .await;
        let pending = pending_interactions(&*log).await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(
            continuation_turn(&*log, &BTreeSet::from(["r1".to_string()]))
                .await
                .unwrap(),
            "t1"
        );

        commit(
            &*log,
            &writer,
            "b2",
            &[event(
                2,
                "interaction/resolved",
                Some("run-1"),
                Some("t1"),
                serde_json::json!({ "requestId": "r1", "kind": "external_execution" }),
            )],
        )
        .await;
        assert!(pending_interactions(&*log).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn continuation_requires_external_execution_requests() {
        let (_storage, log, writer) = journal().await;
        commit(
            &*log,
            &writer,
            "b1",
            &[event(
                1,
                "interaction/requested",
                Some("run-1"),
                Some("t1"),
                serde_json::json!({ "requestId": "c1", "kind": "confirmation" }),
            )],
        )
        .await;
        // A confirmation is not an external-execution continuation.
        let err = continuation_turn(&*log, &BTreeSet::from(["c1".to_string()]))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("external execution"), "{err}");
        assert!(continuation_turn(&*log, &BTreeSet::new()).await.is_err());
        assert!(
            continuation_turn(&*log, &BTreeSet::from(["nope".to_string()]))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn transcript_export_splits_tool_blocks_into_entries() {
        let mut assistant = Msg::builder()
            .id("a1")
            .role(MsgRole::Assistant)
            .content(vec![
                ContentBlock::Text(TextBlock::new("calling")),
                ContentBlock::ToolUse(crate::message::ToolUseBlock {
                    id: "call-1".into(),
                    name: "read_file".into(),
                    input: serde_json::json!({ "path": "a.txt" })
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                    content: None,
                    metadata: Default::default(),
                    state: Default::default(),
                }),
            ])
            .build();
        assistant.timestamp = "2026-10-20 10:11:12.345".into();
        let tool = Msg::builder()
            .id("t1")
            .role(MsgRole::Tool)
            .content(vec![ContentBlock::ToolResult(ToolResultBlock::new(
                "call-1",
                "read_file",
                text_blocks("file body"),
            ))])
            .build();
        let transcript = Transcript {
            as_of_seq: 2,
            messages: vec![assistant, tool],
        };
        let entries = transcript_entries(&transcript);
        // Text entry, tool-use entry, then the tool-result entry.
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].role, "ASSISTANT");
        assert_eq!(entries[1].role, "TOOL");
        assert_eq!(entries[1].tool_name.as_deref(), Some("read_file"));
        assert_eq!(entries[2].tool_result.as_deref(), Some("file body"));
        assert!(entries[0].timestamp_ms > 0);

        let jsonl = transcript_jsonl(&transcript);
        let rows: Vec<serde_json::Value> = jsonl
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1]["toolName"], "read_file");
        assert!(rows[1]["timestamp"].is_f64());
    }

    /// A turn whose only content is an attachment used to export as an empty string, which
    /// every consumer then dropped — the document itself vanished from the transcript.
    #[test]
    fn transcript_export_keeps_a_document_only_turn() {
        let user = Msg::builder()
            .id("u1")
            .role(MsgRole::User)
            .content(vec![ContentBlock::Document(
                crate::message::DocumentBlock::builder()
                    .source(crate::message::Source::Url(crate::message::URLSource::new(
                        "https://example.test/report.pdf",
                    )))
                    .name("report.pdf")
                    .mime_type("application/pdf")
                    .build(),
            )])
            .build();
        let transcript = Transcript {
            as_of_seq: 1,
            messages: vec![user],
        };
        let entries = transcript_entries(&transcript);
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].content,
            "[document: report.pdf, application/pdf, url: https://example.test/report.pdf]"
        );
    }

    /// The flat entry has no place for a block, but it must not carry the base64 payload.
    #[test]
    fn transcript_export_renders_a_document_inside_a_tool_result() {
        let tool = Msg::builder()
            .id("t1")
            .role(MsgRole::Tool)
            .content(vec![ContentBlock::ToolResult(ToolResultBlock::new(
                "call-1",
                "fetch_report",
                vec![
                    ContentBlock::Text(TextBlock::new("report ready")),
                    ContentBlock::Document(
                        crate::message::DocumentBlock::builder()
                            .source(crate::message::Source::Base64(
                                crate::message::Base64Source::new(
                                    "application/pdf",
                                    "aGVsbG8gd29ybGQ=",
                                ),
                            ))
                            .name("report.pdf")
                            .build(),
                    ),
                ],
            ))])
            .build();
        let transcript = Transcript {
            as_of_seq: 1,
            messages: vec![tool],
        };
        let entries = transcript_entries(&transcript);
        assert_eq!(entries.len(), 1);
        let output = entries[0].tool_result.as_deref().unwrap();
        assert!(output.contains("report ready"), "{output}");
        assert!(output.contains("[document: report.pdf"), "{output}");
        assert!(!output.contains("aGVsbG8gd29ybGQ="), "{output}");
    }

    #[test]
    fn unparsable_timestamp_reports_zero() {
        assert_eq!(timestamp_millis("not-a-time"), 0);
        assert!(timestamp_millis("2026-10-20 10:11:12.345") > 0);
    }

    /// P1-14: one corrupt segment must not make the whole session unopenable.
    #[tokio::test]
    async fn a_corrupt_segment_still_opens_the_session_from_the_last_checkpoint() {
        let storage = Arc::new(MemoryJournalStorage::new());
        let log: Arc<dyn ThreadJournal> = Arc::new(AtomicThreadJournal::new(
            Arc::clone(&storage) as Arc<dyn AtomicJournalStorage>,
            "s1",
        ));
        let writer = log.acquire("run-1", Duration::from_secs(60)).await.unwrap();

        let state = crate::state::AgentState::builder()
            .session_id("s1")
            .add_message(Msg::user("hi"))
            .build();
        commit(
            &*log,
            &writer,
            "b1",
            &[
                event(
                    1,
                    "run/start",
                    Some("run-1"),
                    Some("t1"),
                    serde_json::json!({}),
                ),
                event(2, "turn/start", None, Some("t1"), serde_json::json!({})),
            ],
        )
        .await;
        commit(
            &*log,
            &writer,
            "b2",
            &[event(
                3,
                "message/user",
                None,
                Some("t1"),
                serde_json::json!({ "message": Msg::user("hi") }),
            )],
        )
        .await;
        commit(
            &*log,
            &writer,
            "b3",
            &[event(
                4,
                "state/checkpoint",
                None,
                Some("t1"),
                serde_json::json!({ "stateJson": state.to_json().unwrap() }),
            )],
        )
        .await;

        // Corrupt the middle segment: its checksum no longer matches, so the chain cannot be
        // walked through it.
        let head = log.head().await.unwrap();
        let head_path = format!("s1/commits/{}.json", head.commit_id.clone().unwrap());
        let head_commit: serde_json::Value =
            serde_json::from_slice(&storage.read(&head_path).await.unwrap().unwrap().bytes)
                .unwrap();
        let middle = head_commit["parent"].as_str().unwrap().to_string();
        assert!(storage
            .compare_and_set(
                &format!("s1/commits/{middle}.json"),
                1,
                b"{\"broken\":true}"
            )
            .await
            .unwrap());

        // A strict read still reports the damage.
        assert!(log.scan(0, head.seq).await.is_err());

        // Recovery replays the readable suffix — which is where the latest checkpoint lives —
        // and the projection still continues the committed chain.
        let projection = JournalProjection::read(&*log).await.unwrap();
        assert_eq!(projection.as_of_seq, head.seq);
        let restored = projection
            .restore()
            .unwrap()
            .expect("the latest checkpoint is still replayed");
        assert_eq!(restored.context.len(), 1);
        // The transcript opens as well.
        assert!(transcript(&*log).await.is_ok());
    }

    /// P1-14: an optional fact a view cannot decode is skipped; a required one still stops.
    #[tokio::test]
    async fn an_unreadable_optional_event_is_skipped_but_a_required_one_is_not() {
        let unreadable = serde_json::json!({ "verification": { "not": "a report" } }).to_string();

        let (_storage, log, writer) = journal().await;
        let optional = JournalEvent::new(
            "e1",
            1,
            0,
            "verification/result",
            None,
            None,
            false,
            unreadable.clone(),
        )
        .unwrap();
        commit(&*log, &writer, "b1", &[optional]).await;
        let projection = JournalProjection::read(&*log).await.unwrap();
        assert!(projection.verifications.is_empty());

        let (_storage, log, writer) = journal().await;
        let required = JournalEvent::new(
            "e1",
            1,
            0,
            "verification/result",
            None,
            None,
            true,
            unreadable,
        )
        .unwrap();
        commit(&*log, &writer, "b1", &[required]).await;
        assert!(JournalProjection::read(&*log).await.is_err());
    }
}
