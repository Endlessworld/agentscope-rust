//! The executor wrapper that keeps the effect ledger.
//!
//! The ledger has three segments (see [`ExecutionStore`](agentscope_durable::ExecutionStore)):
//! admit → publish (leased) → confirm. This wrapper is the only place that walks them for a
//! tool call:
//!
//! * `admit` runs before anything is prepared, so an intent that cannot be sent is still known.
//! * `begin` takes the publication lease and flips a `Pending` record to `Dispatched`; a crash
//!   after this point must never let a restart resend.
//! * `finish`/`mark_unknown` record what the effect did — or that nobody can say.
//!
//! A `Dispatched` record whose lease expired is answered `UNKNOWN`: the publisher is gone and
//! the peer may have received the first attempt.

use std::sync::Arc;
use std::time::Duration;

use agentscope_durable::execution_store::{
    DispatchRecord, DispatchState, ExecutionStore, DEFAULT_PUBLICATION_LEASE_MILLIS,
};
use agentscope_durable::executor::{Executor, ExecutorCapabilities};
use agentscope_durable::preview::PreviewSink;
use agentscope_durable::types::{ExecutionRequest, ExecutionResult, ExecutionState};
use agentscope_durable::{now_millis, DurableError, Result};
use async_trait::async_trait;

/// Wraps an executor with a durable execution ledger.
pub struct QueuedExecutor {
    inner: Arc<dyn Executor>,
    store: Arc<dyn ExecutionStore>,
}

impl QueuedExecutor {
    pub fn new(inner: Arc<dyn Executor>, store: Arc<dyn ExecutionStore>) -> Self {
        Self { inner, store }
    }

    pub fn store(&self) -> &Arc<dyn ExecutionStore> {
        &self.store
    }

    /// Reconciles publications older than `max_age`.
    ///
    /// A lookup that answers is recorded; one that cannot tell becomes `Unknown`. Nothing is ever
    /// resent here: only [`Executor::start`] publishes, and only for a turn that is running.
    pub async fn sweep(&self, max_age: Duration, limit: usize) -> Result<usize> {
        let now = now_millis();
        let age = max_age.as_millis().min(i64::MAX as u128) as i64;
        let mut swept = 0;
        for record in self.store.pending(limit)? {
            if record.state != DispatchState::Dispatched {
                continue;
            }
            if now.saturating_sub(record.dispatched_at) < age {
                continue;
            }
            match self.inner.query(&record.request).await {
                Ok(result) if result.state.terminal() => {
                    self.store.finish(&record.execution_id, &result)?;
                }
                _ => {
                    self.store.mark_unknown(
                        &record.execution_id,
                        "the dispatch could not be reconciled",
                    )?;
                }
            }
            swept += 1;
        }
        Ok(swept)
    }

    /// Admits a page of intents in one write, then runs each one.
    ///
    /// Admission is what makes the page cheap: a host that knows ten calls are about to leave
    /// pays one commit instead of ten. The per-call work below is unchanged, and an intent that
    /// was already admitted is not admitted twice.
    pub async fn start_batch(&self, requests: &[ExecutionRequest]) -> Result<Vec<ExecutionResult>> {
        self.store.admit(requests)?;
        let mut results = Vec::with_capacity(requests.len());
        for request in requests {
            results.push(self.dispatch(request, None).await?);
        }
        Ok(results)
    }

    /// The three segments for one call. `preview` only changes which `start` variant runs.
    async fn dispatch(
        &self,
        request: &ExecutionRequest,
        preview: Option<PreviewSink>,
    ) -> Result<ExecutionResult> {
        // A record that already exists is answered from the ledger and never prepared again: a
        // revoked admission must not block cleaning up something that may already have happened.
        if let Some(answer) = self
            .store
            .get(&request.execution_id)?
            .and_then(|r| replay(&r))
        {
            return Ok(answer);
        }
        // Preparation may be retried (it writes nothing), and it runs before the admission so a
        // failure here leaves nothing to recover: the next attempt is a plain retry.
        self.prepare_start(request)?;
        // Segment 1: admit. A replay returns the record as it stands; nothing is reset.
        let admission = self
            .store
            .admit(std::slice::from_ref(request))?
            .into_iter()
            .next()
            .ok_or_else(|| DurableError::unavailable("the ledger admitted nothing"))?;
        if let Some(answer) = replay(&admission.record) {
            return Ok(answer);
        }
        // Segment 2: publish under a lease.
        let record = self
            .store
            .begin(&request.execution_id, DEFAULT_PUBLICATION_LEASE_MILLIS)?
            .ok_or_else(|| {
                DurableError::not_found(format!(
                    "execution `{}` left the ledger during dispatch",
                    request.execution_id
                ))
            })?;
        if record.state != DispatchState::Dispatched {
            // Another publisher settled it between the admission read and the claim.
            return Ok(replay(&record).unwrap_or_else(|| {
                ExecutionResult::unknown("the dispatch changed state while it was claimed")
            }));
        }
        let outcome = match preview {
            Some(sink) => self.inner.start_with_preview(request, sink).await,
            None => self.inner.start(request).await,
        };
        match outcome {
            // Still running: the ledger keeps the lease, a later query collects the answer.
            Ok(result) if result.state == ExecutionState::Pending => Ok(result),
            Ok(result) if result.state == ExecutionState::Unknown => {
                self.store.mark_unknown(
                    &request.execution_id,
                    result
                        .error
                        .as_deref()
                        .unwrap_or("the executor could not tell what happened"),
                )?;
                Ok(result)
            }
            // Segment 3: confirm.
            Ok(result) => {
                self.store.finish(&request.execution_id, &result)?;
                Ok(result)
            }
            Err(error) => {
                // The call failed, but it may already have reached the peer: never `Pending`.
                self.store
                    .mark_unknown(&request.execution_id, &error.to_string())?;
                Err(error)
            }
        }
    }
}

/// What a record that is not `Pending` should answer, if anything.
///
/// `None` means "admitted but never published": this call is the first attempt.
fn replay(record: &DispatchRecord) -> Option<ExecutionResult> {
    match record.state {
        DispatchState::Pending => None,
        DispatchState::Settled => Some(record.result.clone().unwrap_or_else(|| {
            ExecutionResult::unknown("the dispatch is settled without a result")
        })),
        DispatchState::Dispatched if record.is_leased(now_millis()) => {
            Some(pending(&record.request))
        }
        DispatchState::Dispatched => Some(ExecutionResult::unknown(
            "the publishing process stopped renewing its lease",
        )),
        DispatchState::Unknown => Some(record.result.clone().unwrap_or_else(|| {
            ExecutionResult::unknown("the previous dispatch has an unknown outcome")
        })),
    }
}

/// What a caller sees for an execution that was sent and has not answered yet.
fn pending(request: &ExecutionRequest) -> ExecutionResult {
    ExecutionResult {
        state: ExecutionState::Pending,
        handle: Some(request.execution_id.clone()),
        result: serde_json::Value::Null,
        error: None,
    }
}

#[async_trait]
impl Executor for QueuedExecutor {
    fn capabilities(&self) -> ExecutorCapabilities {
        self.inner.capabilities()
    }

    /// Forwarded so a caller that prepares before its own dispatch marker reaches the executor
    /// that actually needs the transport; `start` prepares through this, so it happens once.
    fn prepare_start(&self, request: &ExecutionRequest) -> Result<()> {
        self.inner.prepare_start(request)
    }

    async fn start(&self, request: &ExecutionRequest) -> Result<ExecutionResult> {
        self.dispatch(request, None).await
    }

    async fn start_with_preview(
        &self,
        request: &ExecutionRequest,
        preview: PreviewSink,
    ) -> Result<ExecutionResult> {
        // The ledger is written exactly as `start` does it: a previewed dispatch is still a
        // dispatch, and a crash after this point must never let a restart resend it.
        self.dispatch(request, Some(preview)).await
    }

    async fn query(&self, request: &ExecutionRequest) -> Result<ExecutionResult> {
        if let Some(record) = self.store.get(&request.execution_id)? {
            if let Some(result) = record.result {
                return Ok(result);
            }
            if record.state == DispatchState::Unknown {
                return Ok(ExecutionResult::unknown("the dispatch outcome is unknown"));
            }
        }
        self.inner.query(request).await
    }

    async fn cancel(&self, request: &ExecutionRequest) -> Result<ExecutionResult> {
        // A cancellation cannot be proven, so the ledger records that doubt before asking the
        // executor to stop: a later `query` must not report success for a cancelled effect.
        if let Some(record) = self.store.get(&request.execution_id)? {
            if matches!(
                record.state,
                DispatchState::Pending | DispatchState::Dispatched
            ) {
                self.store.mark_unknown(
                    &request.execution_id,
                    "the effect was cancelled while in flight",
                )?;
            }
        }
        self.inner.cancel(request).await
    }
}
