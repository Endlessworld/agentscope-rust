//! One step: one tick, at most one decision, at most one effect — and never a wait.

use std::sync::{Arc, Mutex};

use agentscope_durable::preview::PreviewSink;
use agentscope_durable::types::{
    ExecutionRequest, ExecutionResult, ExecutionState, Signal, ThreadKey,
};
use agentscope_durable::{DurableRuntime, Result, TickOutcome};
use serde_json::json;

use crate::brain::{Brain, BrainView};
use crate::hands::Hands;
use crate::intent::{Intent, IntentKind};

/// The signal key an effect result is written back under.
///
/// One key for every effect keeps the brain's read side simple ("the results are the signals
/// with this key") while the signal id carries the execution identity, so the write-back is
/// idempotent by the same rule every other durable write is.
pub const HANDS_SIGNAL_KEY: &str = "hands.effect";

/// What one [`Worker::step`] did. Every field is a fact about that step only; nothing here is
/// remembered between steps (R1).
#[derive(Debug, Clone)]
pub struct StepReport {
    /// What the tick at the start of the step achieved.
    pub tick: TickOutcome,
    /// The decision that followed, when the tick left something to decide.
    pub intent: Option<Intent>,
    /// The effect the hands reported, when the decision was to act.
    pub effect: Option<ExecutionResult>,
    /// The durable signal id the effect was written back under.
    pub written_back: Option<String>,
    /// Whether the same host can make more progress right now without new input.
    ///
    /// Computed here, not in a driver: this is the one verdict both a resident loop and an
    /// edge wakeup have to agree on.
    pub more_work: bool,
}

impl StepReport {
    pub fn kind(&self) -> Option<IntentKind> {
        self.intent.as_ref().map(Intent::kind)
    }
}

/// Ties the durable tick to a [`Brain`] and a [`Hands`].
///
/// The worker is the only place the three meet, and it always in the same order: tick, decide,
/// act, write back. It owns no state of its own, so two hosts sharing a backend produce the same
/// behaviour as one.
pub struct Worker {
    runtime: Arc<DurableRuntime>,
    brain: Arc<dyn Brain>,
    hands: Arc<dyn Hands>,
    /// Where a step's previews go. Installed by the host that built this worker; the sink is
    /// best-effort and never changes what the step records.
    preview: Mutex<Option<PreviewSink>>,
}

impl Worker {
    pub fn new(runtime: Arc<DurableRuntime>, brain: Arc<dyn Brain>, hands: Arc<dyn Hands>) -> Self {
        Self {
            runtime,
            brain,
            hands,
            preview: Mutex::new(None),
        }
    }

    /// Installs the sink every subsequent [`step`](Self::step) forwards previews to.
    ///
    /// Installing it here rather than per call is what lets a driver keep using `step`: a long
    /// sandboxed command reports progress while it runs, and the host that owns the worker is
    /// the one that can render it.
    pub fn set_preview_sink(&self, sink: PreviewSink) {
        if let Ok(mut slot) = self.preview.lock() {
            *slot = Some(sink);
        }
    }

    fn preview_sink(&self) -> Option<PreviewSink> {
        self.preview.lock().ok().and_then(|slot| slot.clone())
    }

    pub fn runtime(&self) -> &Arc<DurableRuntime> {
        &self.runtime
    }

    /// Advances one thread by one unit of work.
    ///
    /// Exactly one tick runs, whatever the outcome; a tick that did not settle (idle, waiting,
    /// paused, failed, cancelled) leaves nothing to decide, so the brain is not asked. A settled
    /// tick on a live turn asks for at most one intent, applies at most that one effect, and
    /// writes its result back durably before returning.
    pub async fn step(&self, thread: &ThreadKey) -> Result<StepReport> {
        self.step_with_preview(thread, self.preview_sink()).await
    }

    /// Same as [`step`](Self::step), with best-effort previews forwarded to `preview`.
    ///
    /// The frames are display-only: they are not written back and never change the recorded
    /// result, so a host that installs no sink gets exactly [`step`](Self::step).
    pub async fn step_with_preview(
        &self,
        thread: &ThreadKey,
        preview: Option<PreviewSink>,
    ) -> Result<StepReport> {
        let tick = self.runtime.tick(thread).await?;
        let mut report = StepReport {
            tick,
            intent: None,
            effect: None,
            written_back: None,
            more_work: false,
        };
        if tick != TickOutcome::Settled {
            return Ok(report);
        }

        // The turn is read, never remembered: `thread_state` is the cheap pointer, `turn` the
        // revision the decision is made against.
        let state = self.runtime.backend().thread_state(thread).await?;
        let Some(turn_id) = state.current_turn_id else {
            return Ok(report);
        };
        let turn = self.runtime.turn(thread, &turn_id).await?;
        if turn.status.terminal() {
            // A terminal turn has nothing for a brain to decide; the host reads its ending.
            return Ok(report);
        }

        let intent = self
            .brain
            .think(&BrainView {
                thread,
                turn: Some(&turn),
                tick,
            })
            .await?;
        if let Intent::Act(request) = &intent {
            let effect = self.apply(request, preview.as_ref()).await;
            // An effect nobody can account for is not permission to keep going: the turn stops
            // here until a host reconciles it (never a retry, which would risk a second effect).
            report.more_work = effect.state != ExecutionState::Unknown;
            report.written_back = Some(self.write_back(thread, &turn_id, request, &effect).await?);
            report.effect = Some(effect);
        }
        report.intent = Some(intent);
        Ok(report)
    }

    /// Applies one intent. A failed apply is `UNKNOWN`, never "did not happen".
    async fn apply(
        &self,
        request: &ExecutionRequest,
        preview: Option<&PreviewSink>,
    ) -> ExecutionResult {
        let applied = match preview {
            Some(sink) => {
                self.hands
                    .apply_with_preview(request, Arc::clone(sink))
                    .await
            }
            None => self.hands.apply(request).await,
        };
        match applied {
            Ok(result) => result,
            Err(error) => ExecutionResult::unknown(error.message().to_string()),
        }
    }

    /// Records the effect durably, so the next step (in this process or another one) can see it.
    ///
    /// A signal is used instead of a checkpoint commit because the worker does not own the
    /// native conversation: the adapter that does commits the result into its state, and until
    /// then the durable answer to "what did the hands say" is this signal.
    async fn write_back(
        &self,
        thread: &ThreadKey,
        turn_id: &str,
        request: &ExecutionRequest,
        effect: &ExecutionResult,
    ) -> Result<String> {
        let signal = Signal::new(
            format!("{HANDS_SIGNAL_KEY}:{}", request.execution_id),
            HANDS_SIGNAL_KEY,
            json!({
                "executionId": request.execution_id,
                "callId": request.call.call_id,
                "state": effect.state,
                "handle": effect.handle,
                "result": effect.result,
                "error": effect.error,
            }),
        )?;
        self.runtime.signal(thread, turn_id, signal.clone()).await?;
        Ok(signal.id)
    }
}
