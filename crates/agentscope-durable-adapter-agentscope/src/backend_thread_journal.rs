//! `ThreadJournal` over a durable backend.
//!
//! The bridge writes under one lease, obtained in one of two ways:
//!
//! * **claim** (the default): [`ThreadJournal::acquire`] claims the thread's single-writer
//!   lease and [`ThreadJournal::release`] gives it back. This is how a host owns its own
//!   writer slot.
//! * **borrow** ([`BackendThreadJournal::attach_lease`]): the caller already holds the lease
//!   (a durable tick does), so `acquire` adopts it without claiming and `release` leaves it
//!   alone. The runtime stays the only owner: no epoch is bumped and no invariant depends on
//!   the bridge. The borrow lasts until [`BackendThreadJournal::detach_lease`], after which
//!   the bridge claims and releases again.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use agentscope_core::error::Result as CoreResult;
use agentscope_core::journal::{journal_error, Head, JournalEvent, ThreadJournal, Writer};
use agentscope_durable::{
    Commit, DurableError, JournalAppend, Lease, SessionBackend, ThreadKey, TurnStatus,
};
use async_trait::async_trait;
use serde_json::Value;

use crate::{checkpoint, model_facts, tool_facts};

/// How this bridge came to hold its writer lease.
enum Held {
    /// Claimed by [`ThreadJournal::acquire`]; releasing gives it back.
    Claimed(Lease),
    /// Handed over by [`BackendThreadJournal::attach_lease`]; releasing must not give it back.
    Borrowed(Lease),
}

impl Held {
    fn lease(&self) -> &Lease {
        match self {
            Held::Claimed(lease) | Held::Borrowed(lease) => lease,
        }
    }
}

/// A durable journal scoped to one thread.
///
/// Core's `expected_seq` is the native journal position, not the turn revision: the bridge
/// appends through [`JournalAppend`] and lets the durable transaction own both.
pub struct BackendThreadJournal {
    backend: Arc<dyn SessionBackend>,
    thread: ThreadKey,
    lease: Mutex<Option<Held>>,
    /// Whether the batch's tool facts are recorded in the same commit (see [`crate::tool_facts`]).
    tool_facts: bool,
    /// Where a tool call's executor/binding comes from; absent means every call is `"local"`.
    catalog: Option<Arc<dyn agentscope_durable::ToolCatalog>>,
    /// Replay policies frozen into `tool/dispatch` events (native recovery).
    native_recovery: Option<Arc<crate::native_recovery::NativeToolRecovery>>,
    /// What this bridge's last commit left behind (see [`Committed`]).
    committed: Mutex<Option<Committed>>,
}

/// The position and turn revision this bridge's last commit produced.
///
/// A bridge writes under one lease and commits batch after batch at the position its previous
/// commit produced. There the thread document only has to be read to learn the turn and its
/// revision -- both of which this bridge just wrote: a successful commit leaves exactly
/// `expected_revision + 1` behind (`backend::commit` bumps it once, after checking the one it was
/// given).
#[derive(Clone)]
struct Committed {
    /// Journal position after the commit (the next batch's `expected_seq`).
    seq: u64,
    /// Turn revision after the commit (the one the next commit expects).
    revision: u64,
    /// Turn the commit was applied to.
    turn_id: String,
}

impl BackendThreadJournal {
    pub fn new(backend: Arc<dyn SessionBackend>, thread: ThreadKey) -> Self {
        // The facts this journal carries include `required` extension events (the finalization
        // frames of `execution_host`), and a reader that does not know their codec stops
        // recovery: `settle_uncertain_tool_outcomes` replays the committed prefix before any
        // execution host is opened, so registering at the journal is the only place that covers
        // every reader — a second prompt in a fresh process, a session reload, a host resume.
        crate::execution_host::register_event_codecs();
        Self {
            backend,
            thread,
            lease: Mutex::new(None),
            tool_facts: true,
            catalog: None,
            native_recovery: None,
            committed: Mutex::new(None),
        }
    }

    /// Routes tool calls through `catalog`: a hit names the executor and its binding digest, and
    /// a miss keeps the historical `"local"` executor.
    pub fn with_catalog(mut self, catalog: Arc<dyn agentscope_durable::ToolCatalog>) -> Self {
        self.catalog = Some(catalog);
        self
    }

    /// Freezes the configured native recovery policy (`replay`) into `tool/dispatch` events.
    pub fn with_native_recovery(
        mut self,
        recovery: Arc<crate::native_recovery::NativeToolRecovery>,
    ) -> Self {
        self.native_recovery = Some(recovery);
        self
    }

    /// Turns tool-fact derivation off, leaving the bridge a pure journal writer for tool calls.
    ///
    /// Only for callers that own tool records themselves; a batch then commits the journal
    /// alone and no dispatch/result fact is written. Model facts are always derived: they are
    /// the only record of what a real provider call cost.
    pub fn with_tool_facts(mut self, enabled: bool) -> Self {
        self.tool_facts = enabled;
        self
    }

    /// Borrows `lease` instead of claiming one.
    ///
    /// For a writer already inside the tick that holds the lease: `acquire` then adopts it
    /// (same owner, same epoch, nothing claimed) and `release` is a no-op, because the lease
    /// belongs to the runtime. Attach before the first `acquire`.
    pub fn attach_lease(self, lease: Lease) -> Self {
        if let Ok(mut guard) = self.lease.lock() {
            *guard = Some(Held::Borrowed(lease));
        }
        self
    }

    /// Ends the borrow, restoring claim/release semantics for every later `acquire`.
    ///
    /// A lease this bridge claimed itself is kept: only a borrow is dropped.
    pub fn detach_lease(&self) {
        if let Ok(mut guard) = self.lease.lock() {
            if matches!(guard.as_ref(), Some(Held::Borrowed(_))) {
                *guard = None;
            }
        }
    }

    pub fn thread(&self) -> &ThreadKey {
        &self.thread
    }

    /// Forgets what this bridge's last commit left behind.
    ///
    /// The remembered position and revision only hold while this bridge is the writer: a fenced
    /// lease, a released lease or a refused commit all mean another writer may have moved the
    /// thread, so the next commit has to read it again.
    fn forget_committed(&self) {
        if let Ok(mut committed) = self.committed.lock() {
            *committed = None;
        }
    }

    /// The lease this bridge writes under, for a host that must share the same writer.
    ///
    /// `None` before [`ThreadJournal::acquire`] and after [`ThreadJournal::release`]; a borrowed
    /// lease is returned until [`BackendThreadJournal::detach_lease`].
    pub fn lease(&self) -> Option<Lease> {
        self.lease
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().map(|held| held.lease().clone()))
    }

    /// The borrowed lease, when the caller already owns the writer slot.
    fn borrowed(&self) -> Option<Lease> {
        self.lease
            .lock()
            .ok()
            .and_then(|guard| match guard.as_ref() {
                Some(Held::Borrowed(lease)) => Some(lease.clone()),
                _ => None,
            })
    }

    /// The committed native state, which a later commit must not discard.
    fn lease_for(&self, writer: &Writer) -> CoreResult<Lease> {
        let guard = self
            .lease
            .lock()
            .map_err(|_| journal_error("Journal lease lock poisoned"))?;
        let lease = guard
            .as_ref()
            .map(Held::lease)
            .ok_or_else(|| journal_error("No writer lease was acquired"))?;
        if lease.owner != writer.owner || lease.epoch != writer.epoch {
            return Err(journal_error("Writer lease was fenced"));
        }
        Ok(lease.clone())
    }

    /// The head a batch already reached, when the journal holds that very batch.
    ///
    /// `Some` — the same ids and the same content are committed, so the batch is a replay whose
    /// receipt was lost. `None` — the position is free, so the caller's failure was about
    /// something else. An id match with different content is an error: swallowing it would hide
    /// a rebuilt event or a batch re-based onto another position.
    async fn replay_head(
        &self,
        expected_seq: u64,
        events: &[JournalEvent],
    ) -> CoreResult<Option<Head>> {
        // A batch can be longer than one page (`read_journal` caps a page at 1000 entries), so the
        // stored events are paged in rather than requested in one call.
        const JOURNAL_PAGE: usize = 1000;
        let mut existing = Vec::with_capacity(events.len().min(JOURNAL_PAGE));
        let mut after = expected_seq;
        while existing.len() < events.len() {
            let wanted = (events.len() - existing.len()).min(JOURNAL_PAGE);
            let page = self.read_after(after, wanted).await?;
            let full_page = page.len() == wanted;
            if let Some(last) = page.last() {
                after = last.seq;
            }
            existing.extend(page);
            if !full_page {
                break;
            }
        }
        if existing.is_empty() {
            return Ok(None);
        }
        let same_ids = existing.len() == events.len()
            && existing
                .iter()
                .zip(events)
                .all(|(stored, incoming)| stored.event_id == incoming.event_id);
        if !same_ids {
            return Err(journal_error("Journal position was taken by another batch"));
        }
        // A replay is idempotent only when it is *the same batch*: an id match alone would
        // silently swallow a fact whose content changed under the same id (a rebuilt event, a
        // batch re-based onto another position), which is exactly the corruption this check
        // exists to catch. The durable receipt compares digests for the same reason.
        let same_content = existing
            .iter()
            .zip(events)
            .all(|(stored, incoming)| stored == incoming);
        if !same_content {
            return Err(journal_error(
                "Journal batch was replayed with different content",
            ));
        }
        Ok(Some(self.head().await?))
    }
}

fn convert(error: DurableError) -> agentscope_core::error::Error {
    journal_error(format!("{error}"))
}

#[async_trait]
impl ThreadJournal for BackendThreadJournal {
    async fn head(&self) -> CoreResult<Head> {
        let state = self
            .backend
            .thread_state(&self.thread)
            .await
            .map_err(convert)?;
        Ok(Head {
            seq: state.journal_position,
            epoch: state.epoch,
            owner: state.owner,
            lease_until: state.lease_until,
            commit_id: None,
        })
    }

    async fn acquire(&self, owner: &str, lease: Duration) -> CoreResult<Writer> {
        // A new tenure: anything remembered from the previous one may have been overtaken.
        self.forget_committed();
        // A borrowed lease is already held by the caller (a durable tick): adopt it instead of
        // claiming, because claiming would be refused by our own writer slot.
        if let Some(borrowed) = self.borrowed() {
            return Ok(Writer {
                owner: borrowed.owner.clone(),
                epoch: borrowed.epoch,
            });
        }
        let acquired = self
            .backend
            .claim(&self.thread, owner, lease)
            .await
            .map_err(convert)?
            .ok_or_else(|| journal_error("No turn is ready to execute"))?;
        let writer = Writer {
            owner: acquired.owner.clone(),
            epoch: acquired.epoch,
        };
        let mut guard = self
            .lease
            .lock()
            .map_err(|_| journal_error("Journal lease lock poisoned"))?;
        *guard = Some(Held::Claimed(acquired));
        Ok(writer)
    }

    async fn renew(&self, writer: &Writer, lease: Duration) -> CoreResult<()> {
        let current = self.lease_for(writer)?;
        self.backend.renew(&current, lease).await.map_err(convert)
    }

    async fn release(&self, writer: &Writer) -> CoreResult<()> {
        let current = self.lease_for(writer)?;
        // A borrowed lease belongs to the tick that handed it over: releasing it here would
        // hand the thread to another writer while the runtime is still running it.
        if self.borrowed().is_some() {
            return Ok(());
        }
        let result = self
            .backend
            .release(&current, Duration::ZERO)
            .await
            .map_err(convert);
        if result.is_ok() {
            self.forget_committed();
            if let Ok(mut guard) = self.lease.lock() {
                *guard = None;
            }
        }
        result
    }

    async fn commit(
        &self,
        writer: &Writer,
        batch_id: &str,
        expected_seq: u64,
        events: &[JournalEvent],
    ) -> CoreResult<Head> {
        if events.is_empty() {
            return Err(journal_error("Empty journal batch"));
        }
        let lease = self.lease_for(writer)?;
        // Native recovery freezes its replay policy into `tool/dispatch` before the batch is
        // stored, once: a later recovery reads the policy from the journal, never from the
        // host's current configuration.
        let frozen;
        let events: &[JournalEvent] = match &self.native_recovery {
            Some(recovery)
                if events
                    .iter()
                    .any(|event| event.event_type == "tool/dispatch") =>
            {
                frozen = recovery.freeze_dispatch_replay(events)?;
                &frozen
            }
            _ => events,
        };
        // A bridge writes under one lease and commits batch after batch at the position its own
        // previous commit produced. There the turn and its revision are already known -- a
        // successful commit leaves exactly `expected_revision + 1` behind -- so the thread
        // document does not have to be parsed again: it holds every entry and every checkpoint,
        // and reading it on every commit was the largest allocation of a commit.
        //
        // Anything else (the first commit of a tenure, a re-based batch, another turn) takes the
        // read path. So does a batch the backend refuses while running on what was remembered: a
        // control fact (a cancel, a settle) bumps the turn revision without moving the journal
        // position, which a remembered revision cannot see -- the second attempt reads it.
        let mut allow_cache = true;
        loop {
            let mut entries = Vec::with_capacity(events.len());
            for (index, event) in events.iter().enumerate() {
                let expected = expected_seq + 1 + index as u64;
                if event.seq != expected {
                    return Err(journal_error("Non-contiguous event sequence"));
                }
                entries.push(serde_json::to_value(event).map_err(|error| {
                    journal_error(format!("Cannot encode journal event: {error}"))
                })?);
            }
            agentscope_core::diag::mark("djournal:encode");
            let remembered = if allow_cache {
                self.committed
                    .lock()
                    .ok()
                    .and_then(|committed| committed.clone())
                    .filter(|committed| {
                        committed.seq == expected_seq && committed.turn_id == lease.turn_id
                    })
            } else {
                None
            };
            let used_cache = remembered.is_some();
            let (turn_id, revision, epoch, owner, lease_until) = match remembered {
                Some(committed) => (
                    committed.turn_id,
                    committed.revision,
                    lease.epoch,
                    Some(lease.owner.clone()),
                    lease.expires_at,
                ),
                None => {
                    // Idempotency is decided here, not by the durable receipt: a retry reads a
                    // new turn revision, so the same batch would otherwise look like changed
                    // content.
                    //
                    // The check runs only after the commit is refused (`replay_head`). A batch at
                    // its expected position is accepted outright; reading the journal back to
                    // prove what the position already established cost a scan of the scope
                    // document in every commit.
                    agentscope_core::diag::mark("djournal:read");
                    let state = self
                        .backend
                        .thread_state(&self.thread)
                        .await
                        .map_err(convert)?;
                    if state.journal_position != expected_seq {
                        // A retry of a batch whose receipt was lost finds its own events already
                        // written; that batch is acknowledged by the head it produced. Anything
                        // else is a conflict.
                        if let Some(head) = self.replay_head(expected_seq, events).await? {
                            return Ok(head);
                        }
                        return Err(journal_error("Journal position changed"));
                    }
                    let turn_id = state
                        .current_turn_id
                        .clone()
                        .ok_or_else(|| journal_error("No turn to commit into"))?;
                    let turn = self
                        .backend
                        .turn(&self.thread, &turn_id)
                        .await
                        .map_err(convert)?;
                    if turn.status.terminal() {
                        return Err(journal_error("Turn is already settled"));
                    }
                    (
                        turn_id,
                        turn.revision,
                        state.epoch,
                        state.owner,
                        state.lease_until,
                    )
                }
            };
            let mut commit = Commit::new(batch_id, revision, TurnStatus::Running);
            // The batch's tool facts land in the same transaction as the entries that imply them.
            let facts = if self.tool_facts {
                tool_facts::from_batch(&turn_id, events, self.catalog.as_deref())?
            } else {
                tool_facts::ToolFacts::default()
            };
            commit.tools = facts.intents;
            commit.dispatches = facts.dispatches;
            commit.results = facts.results;
            // Model facts ride the same transaction as the journal entries that imply them, so a
            // real provider call costs no extra commit (and a tick that writes no model fact
            // writes no model record).
            commit.model_calls = model_facts::from_batch(events)?;
            commit.journal = Some(JournalAppend {
                expected_position: expected_seq,
                entries,
            });
            // The batch's native state becomes the thread's checkpoint. A batch without one
            // leaves the committed checkpoint where it is: sending it again made every journal
            // fact re-encode and re-hash the whole conversation. `null` means "keep the current
            // state" to the backend.
            commit.checkpoint = checkpoint::from_batch(events)?.unwrap_or(Value::Null);
            agentscope_core::diag::mark("djournal:facts");
            if let Err(error) = self.backend.commit(&lease, commit).await {
                // Whatever the thread looked like when it was last seen, it is not that any more.
                self.forget_committed();
                if used_cache {
                    allow_cache = false;
                    continue;
                }
                // The position was taken between the read and the commit: the writer may have
                // been this very batch, whose receipt was lost, or another batch entirely.
                if let Some(head) = self.replay_head(expected_seq, events).await? {
                    return Ok(head);
                }
                return Err(convert(error));
            }
            agentscope_core::diag::mark("djournal:stored");
            // The append is atomic and applies exactly this batch (`apply_journal` refuses a stale
            // position and bumps it once per entry), so the new head is known here. Reading the
            // thread document again would parse it a second time in every commit.
            let seq = expected_seq + events.len() as u64;
            {
                let mut committed = self
                    .committed
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                *committed = Some(Committed {
                    seq,
                    revision: revision + 1,
                    turn_id,
                });
            }
            return Ok(Head {
                seq,
                epoch,
                owner,
                lease_until,
                commit_id: None,
            });
        }
    }

    async fn read_after(&self, after: u64, limit: usize) -> CoreResult<Vec<JournalEvent>> {
        let entries = self
            .backend
            .read_journal(&self.thread, after, limit)
            .await
            .map_err(convert)?;
        entries
            .into_iter()
            .map(|entry| {
                serde_json::from_value(entry)
                    .map_err(|error| journal_error(format!("Corrupt journal entry: {error}")))
            })
            .collect()
    }

    async fn visit(
        &self,
        after: u64,
        through: u64,
        visitor: &mut (dyn for<'a> FnMut(&'a JournalEvent) -> CoreResult<()> + Send),
    ) -> CoreResult<()> {
        if through < after {
            return Err(journal_error("Invalid committed prefix"));
        }
        // A page is folded and dropped before the next one is read. The default `visit`
        // collects the whole range through `scan`, which for a long session holds every
        // checkpoint and tool payload at once; a projection only needs one page at a time.
        const PAGE: usize = 128;
        let mut cursor = after;
        while cursor < through {
            let limit = std::cmp::min(PAGE, (through - cursor) as usize);
            let batch = self.read_after(cursor, limit).await?;
            if batch.is_empty() {
                return Err(journal_error("Missing committed prefix"));
            }
            let mut progressed = false;
            for event in &batch {
                if event.seq > through {
                    break;
                }
                if event.seq != cursor + 1 {
                    return Err(journal_error("Non-contiguous event sequence"));
                }
                cursor = event.seq;
                progressed = true;
                visitor(event)?;
            }
            if !progressed {
                return Err(journal_error("Missing committed prefix"));
            }
        }
        Ok(())
    }
}
