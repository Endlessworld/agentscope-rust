//! The durable execution ledger: admit → publish (leased) → confirm.
//!
//! A single "dispatch marker" could answer "did this run?", but not "is anyone still working
//! on it?". The ledger therefore has three segments:
//!
//! 1. **Admit** — the request is written down before it can leave the process. `Pending` means
//!    "recorded, never sent".
//! 2. **Publish** — a claim takes a short lease and flips the record to `Dispatched`. The lease
//!    is what makes a dead publisher observable: a lease that was never renewed means the
//!    effect may have happened anyway, so it becomes `Unknown`, never `Pending`, and is never
//!    resent automatically.
//! 3. **Confirm** — the terminal result settles the record and drops it from the due index.
//!
//! Admitting a page of intents is one transaction, and confirming a page is one transaction, so
//! throughput is bounded by records and not by round trips.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::store::RecordStore;
use crate::types::{ExecutionRequest, ExecutionResult};
use crate::{now_millis, DurableError, Result};

/// How long a claim keeps its record before the publisher must renew.
///
/// Short enough that a crashed publisher stops blocking the record, long enough that a healthy
/// one renews a handful of times per minute.
pub const DEFAULT_PUBLICATION_LEASE_MILLIS: i64 = 30_000;

/// Where one dispatch is in the ledger.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum DispatchState {
    /// Recorded, not sent yet.
    Pending,
    /// Sent (or being sent) under a lease. Never resent while the lease is alive.
    Dispatched,
    /// A result is recorded.
    Settled,
    /// The effect may or may not have happened; no automatic retry.
    Unknown,
}

impl DispatchState {
    /// Whether this state still belongs in the durable readiness index.
    pub fn queued(self) -> bool {
        matches!(self, Self::Pending | Self::Dispatched)
    }
}

/// One execution the host admitted and what it knows about it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DispatchRecord {
    pub execution_id: String,
    pub request: ExecutionRequest,
    pub state: DispatchState,
    pub attempts: u32,
    pub dispatched_at: i64,
    /// When the publishing process must renew or lose the claim. `None` until claimed.
    ///
    /// Older records have no lease: they read as "not leased", which is the safe reading — a
    /// record whose publisher cannot be proven alive must not be resent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_until: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<ExecutionResult>,
}

impl DispatchRecord {
    /// A freshly admitted record: written down, not sent.
    pub fn admitted(request: &ExecutionRequest) -> Self {
        Self {
            execution_id: request.execution_id.clone(),
            request: request.clone(),
            state: DispatchState::Pending,
            attempts: 0,
            dispatched_at: 0,
            lease_until: None,
            result: None,
        }
    }

    /// Whether a publisher still owns this record at `now`.
    pub fn is_leased(&self, now: i64) -> bool {
        self.lease_until.is_some_and(|until| until >= now)
    }
}

/// What admitting one request produced.
#[derive(Debug, Clone, PartialEq)]
pub struct Admission {
    pub record: DispatchRecord,
    /// `false` when the execution id was already known: a replay, not a second admission.
    pub admitted: bool,
}

/// A record this caller now owns until `lease_until`.
#[derive(Debug, Clone, PartialEq)]
pub struct Publication {
    pub record: DispatchRecord,
    pub lease_until: i64,
}

/// The durable record of what left the process, in three segments.
///
/// Implementors provide the storage primitives (`put`/`put_batch`/`get`/`pending`); the segment
/// semantics live here, so an in-memory ledger and a transactional one cannot drift apart. A
/// store that can write a page atomically overrides `admit`/`finish_batch`.
pub trait ExecutionStore: Send + Sync {
    /// Writes one record as-is. The storage primitive; the segment methods use it.
    fn put(&self, record: &DispatchRecord) -> Result<()>;

    /// Writes a page of records. Defaults to one `put` each; a transactional store makes the
    /// page one commit.
    fn put_batch(&self, records: &[DispatchRecord]) -> Result<()> {
        for record in records {
            self.put(record)?;
        }
        Ok(())
    }

    fn get(&self, execution_id: &str) -> Result<Option<DispatchRecord>>;

    /// Records that are due, ordered by readiness: `Pending` (never sent) and `Dispatched`
    /// (outcome unobserved).
    fn pending(&self, limit: usize) -> Result<Vec<DispatchRecord>>;

    // --- segment 1: admit -------------------------------------------------

    /// Records the requests that are not known yet, in one write where the store allows it.
    ///
    /// Idempotent by execution id: a replay returns the existing record and does not reset its
    /// state, so an admitted-but-unsent intent stays `Pending` and a published one keeps its
    /// lease.
    fn admit(&self, requests: &[ExecutionRequest]) -> Result<Vec<Admission>> {
        let mut admissions = Vec::with_capacity(requests.len());
        let mut fresh = Vec::new();
        for request in requests {
            match self.get(&request.execution_id)? {
                Some(record) => admissions.push(Admission {
                    record,
                    admitted: false,
                }),
                None => {
                    let record = DispatchRecord::admitted(request);
                    fresh.push(record.clone());
                    admissions.push(Admission {
                        record,
                        admitted: true,
                    });
                }
            }
        }
        if !fresh.is_empty() {
            self.put_batch(&fresh)?;
        }
        Ok(admissions)
    }

    // --- segment 2: publish ----------------------------------------------

    /// Claims up to `limit` due records for `lease_millis`.
    ///
    /// A `Pending` record becomes `Dispatched`. A `Dispatched` record whose lease expired is
    /// turned into `Unknown` (the publisher died; the peer may have run it) and is *not*
    /// returned: there is nothing safe to retry.
    fn claim(&self, now: i64, limit: usize, lease_millis: i64) -> Result<Vec<Publication>> {
        let mut publications = Vec::new();
        for mut record in self.pending(limit)? {
            match record.state {
                DispatchState::Pending => {
                    record.state = DispatchState::Dispatched;
                    record.attempts = record.attempts.saturating_add(1);
                    record.dispatched_at = now;
                    record.lease_until = Some(now.saturating_add(lease_millis));
                    self.put(&record)?;
                    publications.push(Publication {
                        lease_until: record.lease_until.unwrap_or(now),
                        record,
                    });
                }
                DispatchState::Dispatched if !record.is_leased(now) => {
                    record.state = DispatchState::Unknown;
                    record.lease_until = None;
                    record.result = Some(ExecutionResult::unknown(
                        "the publishing process stopped renewing its lease",
                    ));
                    self.put(&record)?;
                }
                _ => {}
            }
        }
        Ok(publications)
    }

    /// Claims one specific record (the `start` path, which already knows its id).
    ///
    /// Returns the current record whatever its state: the caller decides whether to send. Only
    /// a `Pending` record is flipped to `Dispatched`.
    fn begin(&self, execution_id: &str, lease_millis: i64) -> Result<Option<DispatchRecord>> {
        let Some(mut record) = self.get(execution_id)? else {
            return Ok(None);
        };
        if record.state != DispatchState::Pending {
            return Ok(Some(record));
        }
        let now = now_millis();
        record.state = DispatchState::Dispatched;
        record.attempts = record.attempts.saturating_add(1);
        record.dispatched_at = now;
        record.lease_until = Some(now.saturating_add(lease_millis));
        self.put(&record)?;
        Ok(Some(record))
    }

    /// Extends the lease of records this caller still owns. Returns how many were renewed.
    ///
    /// A record that is settled, unknown, or already expired is not renewed: a lease is a
    /// statement about a live publisher, not a way to revive one.
    fn renew(&self, execution_ids: &[String], lease_millis: i64) -> Result<usize> {
        let now = now_millis();
        let mut renewed = 0;
        for execution_id in execution_ids {
            let Some(mut record) = self.get(execution_id)? else {
                continue;
            };
            if record.state != DispatchState::Dispatched || !record.is_leased(now) {
                continue;
            }
            record.lease_until = Some(now.saturating_add(lease_millis));
            self.put(&record)?;
            renewed += 1;
        }
        Ok(renewed)
    }

    // --- segment 3: confirm ----------------------------------------------

    /// Records the terminal result and drops the record from the due index.
    ///
    /// A `Pending` record was never sent, so settling it would confirm an effect that never
    /// happened. `Unknown` is accepted: a late result is the explicit reconciliation of an
    /// effect that may have happened. A repeat on `Settled` is idempotent when the result is
    /// unchanged, and a conflict otherwise.
    fn finish(&self, execution_id: &str, result: &ExecutionResult) -> Result<()> {
        let mut record = self.get(execution_id)?.ok_or_else(|| {
            DurableError::not_found(format!("execution `{execution_id}` is not recorded"))
        })?;
        match record.state {
            DispatchState::Dispatched | DispatchState::Unknown => {}
            DispatchState::Settled => {
                if record.result.as_ref() == Some(result) {
                    return Ok(());
                }
                return Err(DurableError::conflict("Execution is already settled"));
            }
            DispatchState::Pending => {
                return Err(DurableError::conflict("Execution was never dispatched"));
            }
        }
        record.state = DispatchState::Settled;
        record.lease_until = None;
        record.result = Some(result.clone());
        self.put(&record)
    }

    /// Confirms a page of outcomes. Defaults to one `finish` each.
    fn finish_batch(&self, outcomes: &[(String, ExecutionResult)]) -> Result<usize> {
        let mut finished = 0;
        for (execution_id, result) in outcomes {
            self.finish(execution_id, result)?;
            finished += 1;
        }
        Ok(finished)
    }

    /// Records that an effect may or may not have happened. Never retried automatically.
    fn mark_unknown(&self, execution_id: &str, error: &str) -> Result<()> {
        let mut record = self.get(execution_id)?.ok_or_else(|| {
            DurableError::not_found(format!("execution `{execution_id}` is not recorded"))
        })?;
        record.state = DispatchState::Unknown;
        record.lease_until = None;
        record.result = Some(ExecutionResult::unknown(error));
        self.put(&record)
    }

    /// Kept for callers that speak the two-segment vocabulary: confirming is finishing.
    fn settle(&self, execution_id: &str, result: &ExecutionResult) -> Result<()> {
        self.finish(execution_id, result)
    }
}

/// The in-process implementation; the durable one below is the production shape.
#[derive(Default)]
pub struct MemoryExecutionStore {
    records: Mutex<BTreeMap<String, DispatchRecord>>,
}

impl MemoryExecutionStore {
    pub fn new() -> Self {
        Self::default()
    }

    fn records(&self) -> Result<std::sync::MutexGuard<'_, BTreeMap<String, DispatchRecord>>> {
        self.records
            .lock()
            .map_err(|_| DurableError::unavailable("execution store lock is poisoned"))
    }
}

impl ExecutionStore for MemoryExecutionStore {
    fn put(&self, record: &DispatchRecord) -> Result<()> {
        self.records()?
            .insert(record.execution_id.clone(), record.clone());
        Ok(())
    }

    fn put_batch(&self, records: &[DispatchRecord]) -> Result<()> {
        let mut held = self.records()?;
        for record in records {
            held.insert(record.execution_id.clone(), record.clone());
        }
        Ok(())
    }

    fn get(&self, execution_id: &str) -> Result<Option<DispatchRecord>> {
        Ok(self.records()?.get(execution_id).cloned())
    }

    fn pending(&self, limit: usize) -> Result<Vec<DispatchRecord>> {
        Ok(self
            .records()?
            .values()
            .filter(|record| record.state.queued())
            .take(limit)
            .cloned()
            .collect())
    }
}

/// An execution ledger over any [`RecordStore`].
///
/// Records live in one scope (`hand:executions`) and the due list is the store's own readiness
/// index, so a host that already runs a `RecordStore` needs no second database. The queue name
/// carries the scope because the readiness index is global to the store.
pub struct RecordStoreExecutionStore {
    store: Arc<dyn RecordStore>,
}

impl RecordStoreExecutionStore {
    pub const SCOPE: &'static str = "hand:executions";
    pub const QUEUE: &'static str = "exec:hand:executions";

    pub fn new(store: Arc<dyn RecordStore>) -> Self {
        Self { store }
    }

    fn part(execution_id: &str) -> String {
        format!("exec:{execution_id}")
    }

    /// Writes `record` and keeps the readiness index in step in the same transaction.
    fn write(txn: &mut dyn crate::store::Txn, record: &DispatchRecord) -> Result<()> {
        let value = serde_json::to_value(record)?;
        txn.put(&Self::part(&record.execution_id), Some(value))?;
        if record.state.queued() {
            let payload = serde_json::to_value(record)?;
            txn.schedule(Self::QUEUE, &record.execution_id, txn.now(), Some(payload))
        } else {
            txn.schedule(Self::QUEUE, &record.execution_id, -1, None)
        }
    }
}

fn decode(value: serde_json::Value) -> Result<DispatchRecord> {
    serde_json::from_value(value)
        .map_err(|error| DurableError::invalid(format!("dispatch record: {error}")))
}

impl ExecutionStore for RecordStoreExecutionStore {
    fn put(&self, record: &DispatchRecord) -> Result<()> {
        self.store
            .transaction(Self::SCOPE, &mut |txn| Self::write(txn, record))
    }

    /// One commit for the whole page: admitting N intents is one write, not N.
    fn put_batch(&self, records: &[DispatchRecord]) -> Result<()> {
        if records.is_empty() {
            return Ok(());
        }
        self.store.transaction(Self::SCOPE, &mut |txn| {
            for record in records {
                Self::write(txn, record)?;
            }
            Ok(())
        })
    }

    fn get(&self, execution_id: &str) -> Result<Option<DispatchRecord>> {
        let mut value = None;
        self.store.read_transaction(Self::SCOPE, &mut |txn| {
            value = txn.get(&Self::part(execution_id))?;
            Ok(())
        })?;
        value.map(decode).transpose()
    }

    fn pending(&self, limit: usize) -> Result<Vec<DispatchRecord>> {
        let due = self.store.ready(Self::QUEUE, now_millis(), limit)?;
        let mut records = Vec::with_capacity(due.len());
        for item in due {
            // The scheduled payload is the record itself, so a page of due work costs one read
            // of the index, not one transaction per record.
            let record = match item.payload {
                Some(payload) => Some(decode(payload)?),
                None => self.get(&item.work_id)?,
            };
            if let Some(record) = record {
                records.push(record);
            }
        }
        Ok(records)
    }

    /// Claims a page in one transaction, so two publishers cannot both win the same record.
    fn claim(&self, now: i64, limit: usize, lease_millis: i64) -> Result<Vec<Publication>> {
        // `now` decides whether a lease is alive; the readiness index is read against the real
        // clock, so a caller that passes a logical time still sees work admitted right now.
        let due_at = now.max(now_millis());
        let due = self.store.ready(Self::QUEUE, due_at, limit)?;
        let mut publications = Vec::new();
        if due.is_empty() {
            return Ok(publications);
        }
        self.store.transaction(Self::SCOPE, &mut |txn| {
            for item in &due {
                let Some(value) = txn.get(&Self::part(&item.work_id))? else {
                    continue;
                };
                let mut record = decode(value)?;
                match record.state {
                    DispatchState::Pending => {
                        record.state = DispatchState::Dispatched;
                        record.attempts = record.attempts.saturating_add(1);
                        record.dispatched_at = now;
                        record.lease_until = Some(now.saturating_add(lease_millis));
                        Self::write(txn, &record)?;
                        publications.push(Publication {
                            lease_until: record.lease_until.unwrap_or(now),
                            record,
                        });
                    }
                    DispatchState::Dispatched if !record.is_leased(now) => {
                        record.state = DispatchState::Unknown;
                        record.lease_until = None;
                        record.result = Some(ExecutionResult::unknown(
                            "the publishing process stopped renewing its lease",
                        ));
                        Self::write(txn, &record)?;
                    }
                    _ => {}
                }
            }
            Ok(())
        })?;
        Ok(publications)
    }

    /// Confirms a page in one transaction.
    fn finish_batch(&self, outcomes: &[(String, ExecutionResult)]) -> Result<usize> {
        if outcomes.is_empty() {
            return Ok(0);
        }
        let mut finished = 0;
        self.store.transaction(Self::SCOPE, &mut |txn| {
            for (execution_id, result) in outcomes {
                let part = Self::part(execution_id);
                let Some(value) = txn.get(&part)? else {
                    continue;
                };
                let mut record = decode(value)?;
                record.state = DispatchState::Settled;
                record.lease_until = None;
                record.result = Some(result.clone());
                Self::write(txn, &record)?;
                finished += 1;
            }
            Ok(())
        })?;
        Ok(finished)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::store::memory::InMemoryStore;
    use crate::types::{ExecutionState, ThreadKey, ToolCall};

    fn request(execution_id: &str) -> ExecutionRequest {
        ExecutionRequest::new(
            execution_id,
            ThreadKey::new(
                crate::types::SessionKey::new("ns", "s1").expect("session key"),
                "main",
            )
            .expect("thread key"),
            "turn-1",
            ToolCall::new("call-1", "local", "echo", json!({"text": "hi"})).expect("call"),
        )
        .expect("request")
    }

    fn record(state: DispatchState) -> DispatchRecord {
        DispatchRecord {
            execution_id: "exec-1".to_string(),
            request: request("exec-1"),
            state,
            attempts: 1,
            dispatched_at: 1,
            lease_until: None,
            result: None,
        }
    }

    fn stores() -> Vec<Box<dyn ExecutionStore>> {
        let memory = Arc::new(InMemoryStore::new());
        vec![
            Box::new(MemoryExecutionStore::new()),
            Box::new(RecordStoreExecutionStore::new(memory)),
        ]
    }

    #[test]
    fn admitting_the_same_request_twice_reuses_the_record() {
        for store in stores() {
            let request = request("exec-1");
            let first = store.admit(std::slice::from_ref(&request)).expect("admit");
            assert!(first[0].admitted);
            assert_eq!(first[0].record.state, DispatchState::Pending);
            let again = store.admit(std::slice::from_ref(&request)).expect("admit");
            assert!(!again[0].admitted);
            assert_eq!(
                again[0].record.attempts, 0,
                "a replay must not bump attempts"
            );
            assert_eq!(store.pending(10).expect("pending").len(), 1);
        }
    }

    #[test]
    fn a_page_of_intents_is_admitted_together() {
        for store in stores() {
            let requests: Vec<_> = (0..3).map(|i| request(&format!("exec-{i}"))).collect();
            let admissions = store.admit(&requests).expect("admit");
            assert_eq!(admissions.len(), 3);
            assert!(admissions.iter().all(|admission| admission.admitted));
            assert_eq!(store.pending(10).expect("pending").len(), 3);
        }
    }

    #[test]
    fn a_claim_takes_a_lease_and_marks_the_record_dispatched() {
        for store in stores() {
            store.admit(&[request("exec-1")]).expect("admit");
            let claimed = store.claim(1_000, 10, 5_000).expect("claim");
            assert_eq!(claimed.len(), 1);
            assert_eq!(claimed[0].record.state, DispatchState::Dispatched);
            assert_eq!(claimed[0].record.attempts, 1);
            assert_eq!(claimed[0].lease_until, 6_000);
            // The same record is not claimable a second time while the lease lives.
            assert!(store.claim(2_000, 10, 5_000).expect("claim").is_empty());
        }
    }

    #[test]
    fn an_expired_lease_becomes_unknown_and_is_not_reclaimed() {
        for store in stores() {
            store.admit(&[request("exec-1")]).expect("admit");
            store.claim(1_000, 10, 1_000).expect("claim");
            let later = store.claim(10_000, 10, 1_000).expect("claim");
            assert!(later.is_empty(), "a dead publisher is not retried");
            let record = store.get("exec-1").expect("get").expect("record");
            assert_eq!(record.state, DispatchState::Unknown);
            assert!(store.pending(10).expect("pending").is_empty());
        }
    }

    #[test]
    fn a_lease_can_be_renewed_only_while_it_is_alive() {
        let store = MemoryExecutionStore::new();
        store.admit(&[request("exec-1")]).expect("admit");
        store.claim(now_millis(), 10, 5_000).expect("claim");
        let renewed = store.renew(&["exec-1".to_string()], 60_000).expect("renew");
        assert_eq!(renewed, 1);
        store
            .finish("exec-1", &ExecutionResult::succeeded(json!(null)))
            .expect("finish");
        assert_eq!(
            store.renew(&["exec-1".to_string()], 60_000).expect("renew"),
            0,
            "a settled record has no publisher to renew"
        );
    }

    #[test]
    fn a_begin_of_an_admitted_record_is_the_single_record_claim() {
        for store in stores() {
            store.admit(&[request("exec-1")]).expect("admit");
            let begun = store
                .begin("exec-1", DEFAULT_PUBLICATION_LEASE_MILLIS)
                .expect("begin")
                .expect("record");
            assert_eq!(begun.state, DispatchState::Dispatched);
            assert!(begun.lease_until.is_some());
            // A second begin does not bump attempts: the first call owns it now.
            let again = store
                .begin("exec-1", DEFAULT_PUBLICATION_LEASE_MILLIS)
                .expect("begin")
                .expect("record");
            assert_eq!(again.attempts, begun.attempts);
        }
    }

    #[test]
    fn finishing_clears_the_lease_and_the_due_list() {
        for store in stores() {
            store.admit(&[request("exec-1")]).expect("admit");
            store.claim(now_millis(), 10, 5_000).expect("claim");
            store
                .finish("exec-1", &ExecutionResult::succeeded(json!({"ok": true})))
                .expect("finish");
            let stored = store.get("exec-1").expect("get").expect("record");
            assert_eq!(stored.state, DispatchState::Settled);
            assert_eq!(stored.lease_until, None);
            assert!(store.pending(10).expect("pending").is_empty());
        }
    }

    #[test]
    fn finishing_a_page_is_one_commit() {
        let store = RecordStoreExecutionStore::new(Arc::new(InMemoryStore::new()));
        let requests: Vec<_> = (0..3).map(|i| request(&format!("exec-{i}"))).collect();
        store.admit(&requests).expect("admit");
        let outcomes: Vec<_> = (0..3)
            .map(|i| {
                (
                    format!("exec-{i}"),
                    ExecutionResult::succeeded(json!({"i": i})),
                )
            })
            .collect();
        assert_eq!(store.finish_batch(&outcomes).expect("finish"), 3);
        assert!(store.pending(10).expect("pending").is_empty());
    }

    #[test]
    fn marking_unknown_stops_the_due_list() {
        for store in stores() {
            store.admit(&[request("exec-1")]).expect("admit");
            store
                .mark_unknown("exec-1", "peer unreachable")
                .expect("unknown");
            let stored = store.get("exec-1").expect("get").expect("record");
            assert_eq!(stored.state, DispatchState::Unknown);
            assert!(store.pending(10).expect("pending").is_empty());
        }
    }

    #[test]
    fn the_execution_inbox_has_a_stable_wire_shape() {
        let value = serde_json::to_value(record(DispatchState::Dispatched)).expect("serialize");
        assert_eq!(value["state"], json!("DISPATCHED"));
        assert_eq!(value["executionId"], json!("exec-1"));
        assert!(
            value.get("leaseUntil").is_none(),
            "an unleased record omits the field"
        );
        let back: DispatchRecord = serde_json::from_value(value).expect("deserialize");
        assert_eq!(back.state, DispatchState::Dispatched);
        assert_eq!(back.lease_until, None);
    }

    #[test]
    fn a_legacy_record_without_a_lease_still_reads() {
        let mut value = serde_json::to_value(record(DispatchState::Dispatched)).expect("serialize");
        assert!(value.get("leaseUntil").is_none());
        value["state"] = json!("DISPATCHED");
        let record: DispatchRecord = serde_json::from_value(value).expect("deserialize");
        assert!(
            !record.is_leased(now_millis()),
            "no lease means no live publisher"
        );
    }

    #[test]
    fn a_finish_of_an_unrecorded_execution_is_not_found() {
        let store = MemoryExecutionStore::new();
        let error = store
            .finish("missing", &ExecutionResult::missing())
            .expect_err("must fail");
        assert_eq!(error.code(), crate::ErrorCode::NotFound);
    }

    #[test]
    fn finishing_a_never_dispatched_record_is_a_conflict() {
        for store in stores() {
            store.put(&record(DispatchState::Pending)).expect("put");
            let error = store
                .finish("exec-1", &ExecutionResult::succeeded(json!(null)))
                .expect_err("a pending effect cannot be settled");
            assert_eq!(error.code(), crate::ErrorCode::Conflict);
            assert_eq!(
                store.get("exec-1").expect("get").expect("record").state,
                DispatchState::Pending
            );
        }
    }

    #[test]
    fn finishing_a_settled_record_is_idempotent_for_the_same_result() {
        for store in stores() {
            store.put(&record(DispatchState::Dispatched)).expect("put");
            let result = ExecutionResult::succeeded(json!({ "ok": true }));
            store.finish("exec-1", &result).expect("first finish");
            store
                .finish("exec-1", &result)
                .expect("the same ending replays");
            let changed = ExecutionResult::succeeded(json!({ "ok": false }));
            let error = store
                .finish("exec-1", &changed)
                .expect_err("a different ending conflicts");
            assert_eq!(error.code(), crate::ErrorCode::Conflict);
        }
    }

    #[test]
    fn finishing_an_unknown_record_reconciles_it() {
        for store in stores() {
            store.put(&record(DispatchState::Unknown)).expect("put");
            store
                .finish(
                    "exec-1",
                    &ExecutionResult::succeeded(json!({ "late": true })),
                )
                .expect("a late result reconciles Unknown");
            assert_eq!(
                store.get("exec-1").expect("get").expect("record").state,
                DispatchState::Settled
            );
        }
    }

    #[test]
    fn a_dispatch_record_survives_a_new_store_handle() {
        let dir = std::env::temp_dir().join(format!(
            "durable-execution-store-{}-{}",
            std::process::id(),
            now_millis()
        ));
        {
            let store: Arc<dyn RecordStore> =
                Arc::new(crate::store::file::FileStore::open(&dir).expect("store"));
            let ledger = RecordStoreExecutionStore::new(store);
            ledger.admit(&[request("exec-1")]).expect("admit");
            ledger.begin("exec-1", 5_000).expect("begin");
        }
        let store: Arc<dyn RecordStore> =
            Arc::new(crate::store::file::FileStore::open(&dir).expect("reopen"));
        let ledger = RecordStoreExecutionStore::new(store);
        let stored = ledger.get("exec-1").expect("get").expect("record");
        assert_eq!(stored.state, DispatchState::Dispatched);
        assert!(stored.lease_until.is_some());
        assert_eq!(ledger.pending(10).expect("pending").len(), 1);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_settled_record_is_not_pending_after_a_reopen() {
        let dir = std::env::temp_dir().join(format!(
            "durable-execution-settled-{}-{}",
            std::process::id(),
            now_millis()
        ));
        let store: Arc<dyn RecordStore> =
            Arc::new(crate::store::file::FileStore::open(&dir).expect("store"));
        let ledger = RecordStoreExecutionStore::new(Arc::clone(&store));
        ledger.admit(&[request("exec-1")]).expect("admit");
        ledger.begin("exec-1", 5_000).expect("begin");
        ledger
            .finish("exec-1", &ExecutionResult::succeeded(json!(null)))
            .expect("finish");
        drop(ledger);
        drop(store);
        let store: Arc<dyn RecordStore> =
            Arc::new(crate::store::file::FileStore::open(&dir).expect("reopen"));
        let ledger = RecordStoreExecutionStore::new(store);
        assert!(ledger.pending(10).expect("pending").is_empty());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn pending_is_bounded_by_the_limit() {
        let store = MemoryExecutionStore::new();
        let requests: Vec<_> = (0..5).map(|i| request(&format!("exec-{i}"))).collect();
        store.admit(&requests).expect("admit");
        assert_eq!(store.pending(2).expect("pending").len(), 2);
    }

    #[test]
    fn a_settle_is_a_finish() {
        let store = MemoryExecutionStore::new();
        store.admit(&[request("exec-1")]).expect("admit");
        store.begin("exec-1", 5_000).expect("begin");
        store
            .settle("exec-1", &ExecutionResult::succeeded(json!(null)))
            .expect("settle");
        assert_eq!(
            store.get("exec-1").expect("get").expect("record").state,
            DispatchState::Settled
        );
        assert_eq!(
            store
                .get("exec-1")
                .expect("get")
                .expect("record")
                .result
                .map(|result| result.state),
            Some(ExecutionState::Succeeded)
        );
    }
}
