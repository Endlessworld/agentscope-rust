//! Per-execution ordered acceptance and acknowledged checkpoints, mirroring
//! `InvocationRecorder`.
//!
//! The recorder holds the execution writer lease for the lifetime of a run. Facts are buffered
//! in acceptance order and published by one commit; a failed commit is retained as a sticky
//! failure so later writes never pretend to have been persisted.
//!
//! Two independent duties that Java bundles into one 1s heartbeat thread are kept apart here:
//!
//! * **Lease renewal** is a background tick. A run can be silent for minutes (one long model
//!   stream, one slow tool) while it still owns the session; without renewal the lease expires
//!   and the next fact fails with `Session writer ownership expired or fenced` — which for an
//!   observation is fatal, because the tool already ran and must not be replayed.
//! * **Publishing facts** stays caller-driven ([`InvocationRecorder::flush`]). A background commit
//!   could race the agent loop's own flush on the same pending buffer and turn a healthy run
//!   into a sticky "Stale committed prefix" failure.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::snapshot::{JournalRetention, SNAPSHOT_EVERY, SNAPSHOT_EVERY_EVENTS};
use super::{
    journal_error, JournalEvent, JournalExporter, JournalProjection, ThreadJournal, Writer,
};
use crate::agent::RuntimeContext;
use crate::message::{ContentBlock, GenerateReason, Msg, MsgRole, ToolResultBlock};
use crate::state::{AgentState, SansContext};

/// Runtime-context key carrying the active [`InvocationRecorder`].
pub const RECORDER_CONTEXT_KEY: &str = "agentscope.journal.recorder";
/// Runtime-context key carrying the turn id pinned for this execution.
pub const TURN_ID_CONTEXT_KEY: &str = "agentscope.journal.turnId";
/// Runtime-context key carrying the parent session recorder.
pub const PARENT_CONTEXT_KEY: &str = "agentscope.journal.parent";

/// The execution writer lease duration.
///
/// A short lease bounds how long a crashed process blocks the next writer; the heartbeat
/// renews it well before expiry, so even a slow model stream or a long tool stays owned.
/// The previous 120s made a lost process look alive for two minutes, which is long enough
/// for a host to give up and send another prompt into an open turn.
const LEASE: Duration = Duration::from_secs(30);

/// How many times opening a recorder waits for a writer that is still finishing.
///
/// A run that is cancelled, times out or unwinds releases its lease from `Drop`, asynchronously:
/// a follow-up turn can arrive before that release lands and used to fail the whole turn with
/// `Session already has an active writer`. A writer that is really alive keeps renewing its
/// lease, so the wait is bounded and still ends in the same error.
const ACQUIRE_ATTEMPTS: usize = 40;

/// Delay between writer-acquisition attempts when opening a recorder.
const ACQUIRE_RETRY_DELAY: Duration = Duration::from_millis(50);

/// Lower bound for the renewal tick, so a deliberately short lease (tests) still renews.
const MIN_RENEW_INTERVAL: Duration = Duration::from_millis(50);

/// Renewal cadence for a lease: a quarter of it, keeping Java's generous safety margin.
fn renew_interval(lease: Duration) -> Duration {
    std::cmp::max(lease / 4, MIN_RENEW_INTERVAL)
}

/// Ceiling for one buffered batch before acceptance refuses to grow it further.
///
/// A fact is indivisible: the journal commits it as one entry and spills payloads above 64 KiB
/// to immutable blobs, so this is a memory guard against a caller that keeps appending without
/// flushing, not a per-event limit. It has to stay well above a legitimate batch, because
/// `capture_state` buffers the whole conversation twice (`context/replaced` and then the
/// required `state/checkpoint` that repeats it): refusing that second append failed the whole
/// turn with `Session pending buffer exhausted`, and the session could not continue.
const MAX_PENDING_BYTES: usize = 64 * 1024 * 1024;

/// Journal payload bytes between two full `state/checkpoint` snapshots.
///
/// A checkpoint is a full `AgentState`; the facts after it are the deltas. Writing the full
/// state every turn repeats the conversation for no recovery benefit — a replay already folds
/// the facts — so only the first capture and every `CHECKPOINT_INTERVAL_BYTES` after it write
/// one. The interval balances the write cost against the replay cost (`S* ≈ sqrt(2·B·R)`, with
/// the state around 2.9MB); the 20-turn diagnostic stays well below it.
const CHECKPOINT_INTERVAL_BYTES: u64 = 15 << 20;

/// Whether a turn boundary may write a prefix checkpoint (a P-frame: the state without
/// `context`).
///
/// On: a turn boundary writes the state without its `context` and names the `message/*` facts
/// that carry it; recovery splices them back through `JournalProjection`. The first capture and
/// every `CHECKPOINT_INTERVAL_BYTES` still write a full frame, so a history always has at least
/// one frame that carries the conversation itself.
///
/// `AgentScopeExecutionHost::open` reads a prefix frame through the projection (see
/// [`checkpoint::decode_frame`] in the durable adapter); a caller that only decodes the raw
/// checkpoint would resume with an empty context.
const CHECKPOINT_PREFIX_FRAMES: bool = true;

/// Whether a `bytes`-sized fact may join the pending buffer.
///
/// The first fact of a batch is always admitted, however large: a checkpoint of a long
/// conversation is one fact, and the journal spills it to a blob at commit. What the ceiling
/// bounds is how far a batch that already holds facts may grow.
fn admits_bytes(pending: usize, inflight: usize, bytes: usize) -> bool {
    let buffered = pending.saturating_add(inflight);
    buffered == 0 || buffered.saturating_add(bytes) <= MAX_PENDING_BYTES
}

/// How many times a flush retries a transient persistence failure before giving up.
const FLUSH_ATTEMPTS: usize = 6;

/// Initial backoff between flush attempts.
const FLUSH_RETRY_BASE: Duration = Duration::from_millis(100);

/// How many times a flush re-bases its batch onto a head that advanced under it.
///
/// A re-base is not a retry: it renumbers unpublished facts after the new head. It is bounded
/// because a prefix that keeps moving means this recorder is no longer the writer.
const FLUSH_REBASES: usize = 3;

/// Whether a persistence failure is transient enough to retry the same batch.
///
/// Fencing, sealing, corrupted history and non-contiguous prefixes are ownership/data
/// failures: retrying them would either duplicate work or hide a real inconsistency.
fn is_retryable_session_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    const FATAL: &[&str] = &[
        "fenced",
        "sealed",
        "stale committed prefix",
        "non-contiguous",
        "batch id reused",
        "checksum mismatch",
        "missing committed",
        "broken committed",
        "incomplete committed",
        "immutable commit conflict",
        "immutable payload blob conflict",
        "invalid committed",
        "commit chain cycle",
    ];
    if FATAL.iter().any(|needle| lower.contains(needle)) {
        return false;
    }
    const RETRYABLE: &[&str] = &[
        "contention",
        "busy",
        "timeout",
        "timed out",
        "i/o",
        "io error",
        "connection",
        "temporar",
        "unavailable",
        "failed to commit",
        "storage",
        "database is locked",
    ];
    RETRYABLE.iter().any(|needle| lower.contains(needle))
}

/// Whether the journal rejected the batch because the committed prefix moved.
///
/// Distinct from a transient failure (retry the same batch) and from fencing (stop): the facts
/// are still unpublished and can be renumbered onto the new head.
fn is_stale_prefix(message: &str) -> bool {
    message
        .to_ascii_lowercase()
        .contains("stale committed prefix")
}

/// The logical outcome of a normally returned result, independent of the caller's handle.
///
/// Mirrors Java `InvocationRecorder.outcome`.
pub fn outcome(reason: GenerateReason) -> &'static str {
    match reason {
        GenerateReason::ToolSuspended
        | GenerateReason::PermissionAsking
        | GenerateReason::ReasoningStopRequested
        | GenerateReason::ActingStopRequested
        | GenerateReason::MiddlewareStopRequested => "suspended",
        GenerateReason::Interrupted => "interrupted",
        GenerateReason::MaxIterations | GenerateReason::AllToolsDenied => "failed",
        _ => "completed",
    }
}

/// Journal-safe view of [`crate::model::GenerateOptions`].
///
/// Unlike Java, Rust `GenerateOptions` is not `Serialize`: it also carries secrets (`api_key`)
/// and opaque passthrough maps (`additional_headers` / `additional_body_params`). The journal
/// therefore records only the generation-relevant, non-secret subset; the request content is
/// already covered by `messages` and `tools`.
fn options_payload(options: &crate::model::GenerateOptions) -> serde_json::Value {
    serde_json::json!({
        "modelName": options.model_name,
        "stream": options.stream,
        "temperature": options.temperature,
        "topP": options.top_p,
        "topK": options.top_k,
        "maxTokens": options.max_tokens,
        "maxCompletionTokens": options.max_completion_tokens,
        "frequencyPenalty": options.frequency_penalty,
        "presencePenalty": options.presence_penalty,
        "thinkingBudget": options.thinking_budget,
        "reasoningEffort": options.reasoning_effort,
        "seed": options.seed,
        "cacheControl": options.cache_control,
        "parallelToolCalls": options.parallel_tool_calls,
        "toolChoice": options.tool_choice,
        "responseFormat": options.response_format,
    })
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

/// The state fields whose changes are recorded as separate facts.
///
/// `capture_state` compares these against the previous checkpoint. Parsing only these fields
/// avoids materializing the full `AgentState` JSON tree (which contains the whole context)
/// twice per checkpoint, which was the single largest allocation source per turn.
#[derive(Debug, Default, serde::Deserialize)]
struct CheckpointFields {
    #[serde(default)]
    tasks_context: Option<serde_json::Value>,
    #[serde(default)]
    plan_mode_context: Option<serde_json::Value>,
    #[serde(default)]
    permission_context: Option<serde_json::Value>,
}

/// One message's identity for the prefix comparison between two captures.
///
/// Storing the serialized message would keep a second copy of the whole conversation alive
/// for as long as the turn runs; a length plus a hash answers the same "is this still the
/// same message?" question in sixteen bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct MessageFingerprint {
    len: usize,
    hash: u64,
}

/// A cheap, in-process fingerprint: only ever compared against fingerprints taken in the same
/// process, so it needs to be fast, not stable across runs.
fn fingerprint(bytes: &[u8]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

/// A JSON sink that only hashes what is written to it.
///
/// `serde_json::to_writer` over a hashing sink answers "did this change?" without ever
/// materializing the JSON text, which for a checkpoint means the whole conversation is never
/// held as a second `String`.
#[derive(Default)]
struct HashingSink {
    hasher: std::collections::hash_map::DefaultHasher,
    len: usize,
    /// Bytes the same input occupies once escaped as a JSON string body.
    escaped_len: usize,
}

impl HashingSink {
    fn finish(self) -> MessageFingerprint {
        use std::hash::Hasher;
        MessageFingerprint {
            len: self.len,
            hash: self.hasher.finish(),
        }
    }
}

impl std::io::Write for HashingSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        use std::hash::Hasher;
        self.len += buf.len();
        self.escaped_len += escaped_len_of(buf);
        self.hasher.write(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A sink that escapes what is written to it as the body of a JSON string.
///
/// The checkpoint payload embeds the state as a *string* (schema unchanged), so the state
/// JSON has to be escaped. Writing it through this sink escapes it as serde produces it,
/// instead of first materializing the state text and escaping that.
struct JsonStringSink<'a> {
    out: &'a mut Vec<u8>,
}

impl std::io::Write for JsonStringSink<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        escape_json_into(self.out, buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Appends `bytes` escaped for use inside a JSON string.
///
/// UTF-8 continuation bytes pass through untouched: every byte this rewrites is ASCII, so a
/// multi-byte sequence is never split.
/// Byte length `bytes` occupies once escaped as a JSON string body.
///
/// The checkpoint payload escapes the whole state into one buffer. Measuring that length while
/// the state is hashed lets the payload reserve its exact capacity, instead of growing by
/// doubling and keeping the old and new buffers alive at once during the final realloc.
fn escaped_len_of(bytes: &[u8]) -> usize {
    bytes
        .iter()
        .map(|&byte| match byte {
            b'"' | b'\\' | 0x08 | 0x09 | 0x0a | 0x0c | 0x0d => 2,
            control if control < 0x20 => 6,
            _ => 1,
        })
        .sum()
}

fn escape_json_into(out: &mut Vec<u8>, bytes: &[u8]) {
    for &byte in bytes {
        match byte {
            b'"' => out.extend_from_slice(b"\\\""),
            b'\\' => out.extend_from_slice(b"\\\\"),
            0x08 => out.extend_from_slice(b"\\b"),
            0x09 => out.extend_from_slice(b"\\t"),
            0x0a => out.extend_from_slice(b"\\n"),
            0x0c => out.extend_from_slice(b"\\f"),
            0x0d => out.extend_from_slice(b"\\r"),
            control if control < 0x20 => {
                const HEX: &[u8; 16] = b"0123456789abcdef";
                out.extend_from_slice(b"\\u00");
                out.push(HEX[(control >> 4) as usize]);
                out.push(HEX[(control & 0x0f) as usize]);
            }
            other => out.push(other),
        }
    }
}

/// What a recorder persists for each model call.
///
/// A `request/prepared` fact records that a call was prepared, which messages it was shown and a
/// digest of their bodies. The bodies themselves are **not** repeated: they are already facts of
/// their own (`message/user`, `message/assistant`, …), and repeating them made this event the
/// single largest payload of a session — 66% of a 20-turn store, four megabytes of a seven
/// megabyte journal. No read path consumes the body; recovery uses `state/checkpoint` plus
/// `model/dispatch`. A host that needs provider-level forensics can ask for the full body back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordingPolicy {
    /// Journal a `request/prepared` fact before dispatching a request.
    pub record_model_requests: bool,
    /// Inline the full `messages` + `tools` in that fact instead of `messageIds` + digests.
    ///
    /// Off by default: the bodies are already journalled once, per message.
    pub record_model_request_bodies: bool,
    /// Replay a call the journal already finished instead of asking the provider again.
    ///
    /// Off by default: a resumed turn is expected to re-ask the model, so the decision
    /// reflects the environment it resumes in (the Java parity contract). A host that owns
    /// the model call queue turns it on.
    pub replay_recorded_calls: bool,
}

impl Default for RecordingPolicy {
    fn default() -> Self {
        Self {
            record_model_requests: true,
            record_model_request_bodies: false,
            replay_recorded_calls: false,
        }
    }
}

impl RecordingPolicy {
    /// The policy a host gets when it says nothing: a call is recorded, its bodies are referenced.
    pub fn journaling_requests() -> Self {
        Self::default()
    }

    /// Records checkpoints and call boundaries, but not the call facts at all.
    pub fn without_request_payloads() -> Self {
        Self {
            record_model_requests: false,
            ..Self::default()
        }
    }

    /// Records the full request body as well: the pre-2026 behaviour, for forensics hosts.
    pub fn with_request_bodies() -> Self {
        Self {
            record_model_requests: true,
            record_model_request_bodies: true,
            replay_recorded_calls: false,
        }
    }
}

/// One reserved batch whose commit is in flight (or awaiting a retry).
///
/// Sequence numbers are reserved when the batch is drained from `pending`, so events appended
/// while storage is awaiting must continue after it instead of reusing its slots.
#[derive(Clone)]
struct InflightBatch {
    batch_id: String,
    /// Shared so a flush never copies the batch payload (a `state/checkpoint` event can be
    /// megabytes). Callers that need to mutate it take a copy explicitly.
    events: Arc<Vec<JournalEvent>>,
    bytes: usize,
}

/// Mutable recording state guarded by one mutex.
#[derive(Default)]
struct RecorderState {
    pending: Vec<JournalEvent>,
    pending_bytes: usize,
    /// Journal payload bytes accepted since the last full `state/checkpoint`.
    bytes_since_checkpoint: u64,
    /// Events handed to an in-flight commit but not acknowledged yet.
    inflight: Option<InflightBatch>,
    durable_seq: u64,
    /// Sequence number of the latest published view snapshot.
    snapshot_seq: u64,
    /// Wall-clock millis of the last snapshot attempt (successful or not).
    snapshot_at_ms: i64,
    failure: Option<String>,
    closed: bool,
    result_status: Option<String>,
    result_reason: Option<String>,
    result_json: Option<String>,
    step_id: Option<String>,
    /// The iteration a resumed acting step was opened for; `None` for a reasoning step.
    resumed_step: Option<usize>,
    action_ids: HashMap<String, String>,
    /// `action/end` results, frozen when the fact is accepted. A parallel batch publishes a
    /// completed action before its result reaches the canonical context, so a later checkpoint
    /// can hide it; the cancellation snapshot restores these (Java `completedToolResults`).
    completed_tool_results: BTreeMap<String, ToolResultBlock>,
    previous_state: Option<u64>,
    previous_sections: CheckpointFields,
    previous_messages: Vec<MessageFingerprint>,
    /// Committed message facts by id, with the fingerprint of the content that was committed.
    ///
    /// Keyed by id alone, a message rewritten under the same id (a turn end stamps the reply's
    /// generate reason, a middleware finalises its text) looked "already recorded" and kept its
    /// stale fact — while the next prefix checkpoint hashed the *live* conversation, which the
    /// journal could then no longer rebuild.
    recorded_messages: HashMap<String, MessageFingerprint>,
    input_messages: HashSet<String>,
}

/// Per-execution ordered acceptance and acknowledged checkpoints.
pub struct InvocationRecorder {
    log: Arc<dyn ThreadJournal>,
    writer: Writer,
    run_id: String,
    turn_id: String,
    resumed_turn: bool,
    initial: JournalProjection,
    /// The serialized state the journal was opened with. The caller takes it once through
    /// [`InvocationRecorder::restore_initial`]; keeping it after that would hold a second copy of
    /// the whole conversation for the life of the turn.
    initial_state: Mutex<Option<String>>,
    /// Whether the journal already carried a state baseline when this recorder opened.
    had_baseline: bool,
    /// What this recorder persists for each model call.
    policy: RecordingPolicy,
    state: Mutex<RecorderState>,
    exporter: Option<Arc<JournalExporter>>,
    /// The lease duration this recorder acquires and renews with.
    lease: Duration,
    /// Background lease renewal; `None` when no Tokio runtime was available at open time.
    heartbeat: Mutex<Option<LeaseHeartbeat>>,
    /// Serializes flush: a second flush must not commit the same reserved prefix.
    flush_lock: tokio::sync::Mutex<()>,
    /// How long the replay took when this recorder opened.
    replay_ms: u64,
    /// Per-purpose ordinal for stable model call ids across a resume.
    model_call_seq: Mutex<HashMap<String, u64>>,
    /// Finished model calls indexed once per recorder.
    ///
    /// A resumed turn asks for every call it is about to make; folding the journal once and
    /// reusing the result keeps the replay from being quadratic in the size of the journal.
    recorded_index: tokio::sync::OnceCell<HashMap<String, crate::model::ChatResponse>>,
}

impl Drop for InvocationRecorder {
    fn drop(&mut self) {
        // A recorder that is dropped without `close()` means its run unwound abnormally (a
        // panic in the agent loop, a future dropped mid-run). The writer lease must not be left
        // to expire on its own: the session would stay owned by a dead run for the whole lease
        // duration, and the next turn would wait for it.
        let already_closed = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .closed;
        if already_closed {
            return;
        }
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .closed = true;
        // Stop renewing first so a tick cannot reclaim the lease after the release.
        if let Some(mut heartbeat) = self
            .heartbeat
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            heartbeat.stop();
        }
        // `release` is async and `Drop` is not, so hand it to the runtime. Without one the
        // process is going away and the lease dies with it.
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let log = Arc::clone(&self.log);
            let writer = self.writer.clone();
            handle.spawn(async move {
                let _ = log.release(&writer).await;
            });
        }
    }
}

/// Releases the writer lease if the recorder-open future is dropped before it finishes.
///
/// `InvocationRecorder::open_with_*` acquired the lease and relied on its error returns to
/// release it; a future dropped mid-open (a cancelled run, a panic in the caller) never
/// reached those returns, so the session stayed owned by a dead run for the whole lease and
/// the next turn failed to acquire it. It also covers the error returns themselves: the
/// explicit `release().await` is only disarmed once it lands, so a drop during it still
/// leaves a live guard.
struct WriterLeaseGuard {
    log: Arc<dyn ThreadJournal>,
    writer: Option<Writer>,
}

impl WriterLeaseGuard {
    fn new(log: Arc<dyn ThreadJournal>, writer: Writer) -> Self {
        Self {
            log,
            writer: Some(writer),
        }
    }

    /// Hands the lease to the caller (the recorder itself or an explicit error release).
    fn disarm(&mut self) {
        self.writer = None;
    }
}

impl Drop for WriterLeaseGuard {
    fn drop(&mut self) {
        let Some(writer) = self.writer.take() else {
            return;
        };
        // `release` is async and `Drop` is not, so hand it to the runtime. Without one the
        // process is going away and the lease dies with it.
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let log = Arc::clone(&self.log);
            handle.spawn(async move {
                let _ = log.release(&writer).await;
            });
        }
    }
}

/// Renews the execution writer lease while the recorder is open.
///
/// Mirrors the renewal half of Java's `InvocationRecorder` heartbeat thread. It deliberately does
/// **not** flush: a background commit would race the agent loop's own flush on the same pending
/// buffer. Renewal alone is what keeps a long model stream or a slow tool from losing ownership.
struct LeaseHeartbeat {
    stop: Arc<AtomicBool>,
    handle: Option<tokio::task::JoinHandle<()>>,
    /// Wall-clock millis of the last successful renewal (or of the start).
    last_renew_ms: Arc<std::sync::atomic::AtomicI64>,
}

/// A point-in-time snapshot of one recorder's health.
///
/// A stalled session used to be invisible until it failed: there was no way to tell a healthy
/// run from one whose lease heartbeat had died, or to see how much a cold start had to replay.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionMetrics {
    /// The last durably committed sequence number.
    pub durable_seq: u64,
    /// Facts buffered but not committed yet.
    pub pending_events: usize,
    /// Bytes those buffered facts occupy.
    pub pending_bytes: usize,
    /// How long the last replay took when this recorder opened.
    pub replay_ms: u64,
    /// Sequence number of the latest published view snapshot (0 when none).
    pub snapshot_seq: u64,
    /// Milliseconds since the last snapshot attempt, `None` when none was made.
    pub snapshot_age_ms: Option<u64>,
    /// Milliseconds since the lease heartbeat last renewed, `None` when there is no heartbeat.
    pub heartbeat_age_ms: Option<u64>,
    /// The lease duration the heartbeat renews.
    pub lease_ms: u64,
}

impl LeaseHeartbeat {
    /// Starts the renewal tick, or reports that it could not.
    ///
    /// Without a Tokio runtime there is nothing to tick from. That is not fatal — every flush
    /// renews inline before committing, so a run that keeps writing keeps its lease — but a long
    /// silent stretch (one slow tool, one long model stream) would then be uncovered, so it is
    /// reported instead of silently pretending the lease is guarded.
    fn start(log: Arc<dyn ThreadJournal>, writer: Writer, lease: Duration) -> Option<Self> {
        let runtime = match tokio::runtime::Handle::try_current() {
            Ok(runtime) => runtime,
            Err(_) => {
                tracing::warn!(
                    run = %writer.owner,
                    epoch = writer.epoch,
                    "no tokio runtime for the session lease heartbeat; renewal falls back to each flush"
                );
                return None;
            }
        };
        let stop = Arc::new(AtomicBool::new(false));
        let task_stop = Arc::clone(&stop);
        let last_renew_ms = Arc::new(std::sync::atomic::AtomicI64::new(now_ms()));
        let task_renew = Arc::clone(&last_renew_ms);
        let interval = renew_interval(lease);
        let handle = runtime.spawn(async move {
            let mut transient_failures = 0u32;
            loop {
                tokio::time::sleep(interval).await;
                if task_stop.load(Ordering::SeqCst) {
                    return;
                }
                match log.renew(&writer, lease).await {
                    Ok(()) => {
                        transient_failures = 0;
                        task_renew.store(now_ms(), Ordering::SeqCst);
                    }
                    Err(error) => {
                        let message = error.to_string();
                        // A fenced/sealed writer has genuinely lost ownership: stop renewing
                        // instead of writing against a journal another writer may own.
                        if !is_retryable_session_error(&message) {
                            tracing::warn!(
                                run = %writer.owner,
                                epoch = writer.epoch,
                                %error,
                                "session writer lease renewal stopped: ownership lost or journal unusable"
                            );
                            return;
                        }
                        // A transient storage failure must not silently kill the heartbeat:
                        // retry until the lease would expire, then surface the real failure on
                        // the next flush.
                        transient_failures = transient_failures.saturating_add(1);
                        let backoff = interval
                            .min(Duration::from_millis(100) * 2u32.saturating_pow(transient_failures.min(5)))
                            .max(Duration::from_millis(50));
                        tracing::warn!(
                            run = %writer.owner,
                            epoch = writer.epoch,
                            attempt = transient_failures,
                            backoff_ms = backoff.as_millis() as u64,
                            %error,
                            "session writer lease renewal failed transiently; retrying"
                        );
                        tokio::time::sleep(backoff).await;
                    }
                }
            }
        });
        Some(Self {
            stop,
            handle: Some(handle),
            last_renew_ms,
        })
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }

    /// Aborts the task and waits until it is really gone.
    ///
    /// `abort` alone is not enough before releasing the lease: a renewal that is already
    /// awaiting storage could still land afterwards and reclaim ownership.
    async fn shutdown(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            handle.abort();
            let _ = handle.await;
        }
    }
}

impl Drop for LeaseHeartbeat {
    fn drop(&mut self) {
        self.stop();
    }
}

impl std::fmt::Debug for InvocationRecorder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InvocationRecorder")
            .field("run_id", &self.run_id)
            .field("turn_id", &self.turn_id)
            .field("resumed_turn", &self.resumed_turn)
            .finish_non_exhaustive()
    }
}

/// A recovery baseline supplied by a caller that already holds the committed state.
///
/// Opening a recorder normally replays the whole journal to recover the state, the
/// uncertain tool calls and the transcript. A caller that already has an `AgentState`
/// for the current head can pass it here instead, which avoids the replay entirely.
#[derive(Debug, Clone)]
pub struct RecorderBaseline {
    /// Committed head sequence the state was restored from.
    pub seq: u64,
    /// Commit id at `seq`, used to reject a baseline that raced a writer.
    pub commit_id: Option<String>,
    /// Serialized `AgentState` at that head.
    pub state_json: String,
    /// Tool calls whose outcome is not known. Empty only when the caller knows the
    /// previous run settled cleanly.
    pub uncertain_tool_calls: BTreeSet<String>,
    /// Runs that were still active at `seq`.
    pub active_runs: BTreeSet<String>,
    /// Whether this run continues an existing turn (`resume`/`respond`) rather than
    /// opening a new one (`submit`).
    pub resumed_turn: bool,
}

/// Acquires the execution writer lease, waiting briefly for a lease that is still finishing.
///
/// Opening a recorder is the one write path that had no retry, so a run that was cancelled or
/// timed out and is releasing its lease from `Drop` (asynchronously) made the next turn fail
/// with `Session already has an active writer`. A lease that is genuinely held stays renewed
/// by its heartbeat; the wait below is bounded and then returns the original error.
async fn acquire_writer(
    log: &Arc<dyn ThreadJournal>,
    run_id: &str,
    lease: Duration,
) -> crate::error::Result<Writer> {
    let mut last: Option<crate::error::Error> = None;
    for _ in 0..ACQUIRE_ATTEMPTS {
        match log.acquire(run_id, lease).await {
            Ok(writer) => return Ok(writer),
            Err(error) => {
                // A busy session is the expected case here; anything else is fatal.
                if !error.to_string().contains("active writer") {
                    return Err(error);
                }
                last = Some(error);
                tokio::time::sleep(ACQUIRE_RETRY_DELAY).await;
            }
        }
    }
    Err(last.unwrap_or_else(|| journal_error("Session writer is still busy")))
}

impl InvocationRecorder {
    /// Opens a recorder for `turn_id`, allocating a fresh run id.
    pub async fn open(
        log: Arc<dyn ThreadJournal>,
        turn_id: Option<&str>,
    ) -> crate::error::Result<Self> {
        Self::open_with_exporter(log, turn_id, None).await
    }

    /// Opens a recorder for `turn_id` with an optional committed-event exporter in one call.
    ///
    /// Equivalent to [`InvocationRecorder::open`] when `exporter` is `None`. This is the seam
    /// used by the agent loop: the run id stays internal while the exporter is supplied.
    pub async fn open_with_exporter(
        log: Arc<dyn ThreadJournal>,
        turn_id: Option<&str>,
        exporter: Option<Arc<JournalExporter>>,
    ) -> crate::error::Result<Self> {
        Self::open_with(log, turn_id, &uuid::Uuid::new_v4().to_string(), exporter).await
    }

    /// Opens a recorder with an explicit run id, optionally exporting committed events.
    pub async fn open_with(
        log: Arc<dyn ThreadJournal>,
        turn_id: Option<&str>,
        run_id: &str,
        exporter: Option<Arc<JournalExporter>>,
    ) -> crate::error::Result<Self> {
        Self::open_with_lease(log, turn_id, run_id, exporter, LEASE).await
    }

    /// Opens a recorder with an explicit run id and a caller-supplied recovery baseline.
    ///
    /// The baseline is accepted only when its `seq`/`commit_id` still match the head acquired
    /// under the writer lease; otherwise the recorder falls back to the full replay.
    pub async fn open_with_run_and_baseline(
        log: Arc<dyn ThreadJournal>,
        turn_id: Option<&str>,
        run_id: &str,
        exporter: Option<Arc<JournalExporter>>,
        baseline: RecorderBaseline,
    ) -> crate::error::Result<Self> {
        Self::open_with_lease_and_baseline(
            log,
            turn_id,
            run_id,
            exporter,
            LEASE,
            Some(baseline),
            RecordingPolicy::default(),
        )
        .await
    }

    /// Opens a recorder using a caller-supplied recovery baseline.
    ///
    /// The baseline is accepted only when its `seq`/`commit_id` still match the head
    /// acquired under the writer lease; otherwise the recorder falls back to the full
    /// journal replay. This is the fast path for a long-lived session whose in-memory
    /// state already is the committed history.
    pub async fn open_with_baseline(
        log: Arc<dyn ThreadJournal>,
        turn_id: Option<&str>,
        exporter: Option<Arc<JournalExporter>>,
        baseline: RecorderBaseline,
    ) -> crate::error::Result<Self> {
        Self::open_with_baseline_and_policy(
            log,
            turn_id,
            exporter,
            baseline,
            RecordingPolicy::default(),
        )
        .await
    }

    /// Opens a recorder with a caller-supplied baseline under an explicit recording policy.
    pub async fn open_with_baseline_and_policy(
        log: Arc<dyn ThreadJournal>,
        turn_id: Option<&str>,
        exporter: Option<Arc<JournalExporter>>,
        baseline: RecorderBaseline,
        policy: RecordingPolicy,
    ) -> crate::error::Result<Self> {
        Self::open_with_lease_and_baseline(
            log,
            turn_id,
            &uuid::Uuid::new_v4().to_string(),
            exporter,
            LEASE,
            Some(baseline),
            policy,
        )
        .await
    }

    /// Opens a recorder without a baseline under an explicit recording policy.
    pub async fn open_with_exporter_and_policy(
        log: Arc<dyn ThreadJournal>,
        turn_id: Option<&str>,
        exporter: Option<Arc<JournalExporter>>,
        policy: RecordingPolicy,
    ) -> crate::error::Result<Self> {
        Self::open_with_lease_policy(
            log,
            turn_id,
            &uuid::Uuid::new_v4().to_string(),
            exporter,
            LEASE,
            policy,
        )
        .await
    }

    /// Opens a recorder whose writer lease (and renewal cadence) is explicit.
    ///
    /// Production callers use [`InvocationRecorder::open_with`]; the shorter lease exists so a test
    /// can observe renewal without waiting two minutes.
    pub(crate) async fn open_with_lease(
        log: Arc<dyn ThreadJournal>,
        turn_id: Option<&str>,
        run_id: &str,
        exporter: Option<Arc<JournalExporter>>,
        lease: Duration,
    ) -> crate::error::Result<Self> {
        Self::open_with_lease_and_baseline(
            log,
            turn_id,
            run_id,
            exporter,
            lease,
            None,
            RecordingPolicy::default(),
        )
        .await
    }

    /// Lease-explicit open under an explicit recording policy.
    pub(crate) async fn open_with_lease_policy(
        log: Arc<dyn ThreadJournal>,
        turn_id: Option<&str>,
        run_id: &str,
        exporter: Option<Arc<JournalExporter>>,
        lease: Duration,
        policy: RecordingPolicy,
    ) -> crate::error::Result<Self> {
        Self::open_with_lease_and_baseline(log, turn_id, run_id, exporter, lease, None, policy)
            .await
    }

    async fn open_with_lease_and_baseline(
        log: Arc<dyn ThreadJournal>,
        turn_id: Option<&str>,
        run_id: &str,
        exporter: Option<Arc<JournalExporter>>,
        lease: Duration,
        baseline: Option<RecorderBaseline>,
        policy: RecordingPolicy,
    ) -> crate::error::Result<Self> {
        let turn_id = match turn_id {
            Some(id) if id.trim().is_empty() => {
                return Err(journal_error("Run and turn IDs must not be blank"));
            }
            Some(id) => id.to_string(),
            None => uuid::Uuid::new_v4().to_string(),
        };
        if run_id.trim().is_empty() {
            return Err(journal_error("Run and turn IDs must not be blank"));
        }

        let writer = acquire_writer(&log, run_id, lease).await?;
        // From here on the lease is held by an async function: if the future is dropped (a
        // cancelled run, a panic in the caller) before the recorder exists, nothing would ever
        // release it and the session stays owned for the whole lease, so the next turn fails to
        // acquire. The guard releases on drop unless the normal path disarms it.
        let mut lease_guard = WriterLeaseGuard::new(Arc::clone(&log), writer.clone());
        // Renew from the moment the lease is held: the replay below can take longer than the
        // lease on a large journal, and starting the heartbeat only after the recorder is
        // constructed lets the writer expire during recovery.
        let heartbeat = LeaseHeartbeat::start(Arc::clone(&log), writer.clone(), lease);
        let head = match log.head().await {
            Ok(head) => head,
            Err(error) => {
                if let Some(heartbeat) = heartbeat {
                    heartbeat.shutdown().await;
                }
                let _ = log.release(&writer).await;
                // Disarm only after the release landed: a drop during `release().await` must
                // still have the guard release the lease.
                lease_guard.disarm();
                return Err(error);
            }
        };
        let mut replay_ms = 0u64;
        let prepared = async {
            if let Some(baseline) = baseline.filter(|baseline| {
                baseline.seq == head.seq
                    && baseline.commit_id.as_deref() == head.commit_id.as_deref()
            }) {
                tracing::debug!(
                    seq = baseline.seq,
                    "session recorder opened from a caller-supplied baseline"
                );
                let initial = JournalProjection {
                    as_of_seq: baseline.seq,
                    state_json: Some(baseline.state_json),
                    uncertain_tool_calls: baseline.uncertain_tool_calls,
                    active_runs: baseline.active_runs,
                    verifications: Vec::new(),
                    synthetic_message_ids: BTreeSet::new(),
                };
                if !initial.uncertain_tool_calls.is_empty() {
                    return Err(journal_error(format!(
                        "Explicit reconciliation required for unknown tool outcomes: {:?}",
                        initial.uncertain_tool_calls
                    )));
                }
                let durable_seq = initial.as_of_seq;
                let previous_state = initial.state_json.clone();
                let restored = initial.restore()?;
                let previous_messages = match &restored {
                    Some(state) => message_json(state)?,
                    None => Vec::new(),
                };
                let recorded_messages: HashMap<String, MessageFingerprint> = match &restored {
                    Some(state) => message_json(state)?
                        .into_iter()
                        .zip(state.context.iter())
                        .map(|(fingerprint, message)| (message.id.clone(), fingerprint))
                        .collect(),
                    None => HashMap::new(),
                };
                return Ok((
                    initial,
                    durable_seq,
                    baseline.resumed_turn,
                    previous_state,
                    previous_messages,
                    recorded_messages,
                ));
            }
            let started = std::time::Instant::now();
            let mut seen_turn = false;
            // One replay feeds the projection, the transcript and the duplicate run/turn check.
            // Opening a recorder used to walk the whole prefix three times, which is the cold
            // start a long session pays for on every new turn.
            let mut inspect = |event: &JournalEvent| -> crate::error::Result<()> {
                if event.execution_run_id.as_deref() == Some(run_id) {
                    return Err(journal_error(
                        "Run ID already used; prepare a new execution to resume",
                    ));
                }
                if event.turn_id.as_deref() != Some(turn_id.as_str()) {
                    return Ok(());
                }
                seen_turn = true;
                let completed = event.event_type == "turn/completed"
                    || (event.event_type == "turn/end"
                        && event
                            .data()
                            .ok()
                            .and_then(|d| {
                                d.get("status").and_then(|s| s.as_str()).map(str::to_string)
                            })
                            .as_deref()
                            == Some("completed"));
                if completed {
                    return Err(journal_error("Turn already completed; use a new turn ID"));
                }
                Ok(())
            };
            // The replay below starts from the published snapshot, so events older than it are
            // not visited. Guard the same two mistakes against the snapshot's own record,
            // otherwise a reused run/turn id would be accepted just because it is old.
            if let Ok(Some(snapshot)) = super::snapshot::load_verified(&*log).await {
                if snapshot.as_of_seq <= head.seq
                    && log
                        .commit_at(snapshot.as_of_seq)
                        .await
                        .ok()
                        .flatten()
                        .as_deref()
                        == Some(snapshot.as_of_commit_id.as_str())
                {
                    if snapshot.runs.iter().any(|run| run == run_id) {
                        return Err(journal_error(
                            "Run ID already used; prepare a new execution to resume",
                        ));
                    }
                    if snapshot
                        .turns
                        .turns
                        .iter()
                        .any(|turn| turn.turn_id == turn_id && turn.status == "completed")
                    {
                        return Err(journal_error("Turn already completed; use a new turn ID"));
                    }
                }
            }

            let (initial, transcript) = super::views::open_views(&*log, &mut inspect).await?;
            let durable_seq = initial.as_of_seq;
            if !initial.uncertain_tool_calls.is_empty() {
                return Err(journal_error(format!(
                    "Explicit reconciliation required for unknown tool outcomes: {:?}",
                    initial.uncertain_tool_calls
                )));
            }
            let previous_state = initial.state_json.clone();
            let previous_messages = match initial.restore()? {
                Some(state) => message_json(&state)?,
                None => Vec::new(),
            };
            let mut recorded_messages = HashMap::new();
            for message in transcript.messages {
                let fingerprint = message_fingerprint(&message)?;
                recorded_messages.insert(message.id, fingerprint);
            }
            replay_ms = started.elapsed().as_millis() as u64;
            tracing::info!(
                seq = durable_seq,
                elapsed_ms = replay_ms,
                "session recorder replayed the journal"
            );
            Ok((
                initial,
                durable_seq,
                seen_turn,
                previous_state,
                previous_messages,
                recorded_messages,
            ))
        }
        .await;

        let (initial, durable_seq, resumed_turn, previous_state, previous_messages, recorded) =
            match prepared {
                Ok(values) => values,
                Err(error) => {
                    if let Some(heartbeat) = heartbeat {
                        heartbeat.shutdown().await;
                    }
                    let _ = log.release(&writer).await;
                    lease_guard.disarm();
                    return Err(error);
                }
            };

        // Keep exactly one serialized copy of the state the journal was opened with: the
        // restore source. Everything that compares states uses a fingerprint instead.
        let mut initial = initial;
        let initial_state = initial.state_json.take().or(previous_state);
        let had_baseline = initial_state.is_some();
        let previous_state = initial_state
            .as_deref()
            .map(|json| fingerprint(json.as_bytes()));
        let previous_sections = match initial_state.as_deref() {
            Some(json) => serde_json::from_str(json)?,
            None => CheckpointFields::default(),
        };

        let recorder = Self {
            replay_ms,
            heartbeat: Mutex::new(heartbeat),
            lease,
            log,
            writer,
            run_id: run_id.to_string(),
            turn_id,
            resumed_turn,
            initial,
            initial_state: Mutex::new(initial_state),
            had_baseline,
            policy,
            state: Mutex::new(RecorderState {
                durable_seq,
                snapshot_seq: durable_seq,
                snapshot_at_ms: now_ms(),
                previous_state,
                previous_sections,
                previous_messages,
                recorded_messages: recorded,
                ..RecorderState::default()
            }),
            exporter,
            model_call_seq: Mutex::new(HashMap::new()),
            recorded_index: tokio::sync::OnceCell::new(),
            flush_lock: tokio::sync::Mutex::new(()),
        };
        // The recorder now owns the lease and releases it from its own `Drop`;
        // the guard must not release it as well.
        lease_guard.disarm();
        Ok(recorder)
    }

    /// Returns the recorder carried by a runtime context, if any.
    pub fn from_context(context: &RuntimeContext) -> Option<Arc<InvocationRecorder>> {
        context.extension::<InvocationRecorder>(RECORDER_CONTEXT_KEY)
    }

    /// The execution run id.
    pub fn run_id(&self) -> &str {
        &self.run_id
    }

    /// The logical turn id.
    pub fn turn_id(&self) -> &str {
        &self.turn_id
    }

    /// A call id that survives a resume.
    ///
    /// The same logical call in the same turn and step asks for the same id, so an already
    /// recorded response can be replayed instead of requesting it from the provider again. The
    /// ordinal is per `(purpose, step)`: a retry in one step must not shift the ids of the calls
    /// in a later one.
    pub fn next_model_call_id(&self, purpose: &str, step: i32) -> String {
        let mut sequence = self
            .model_call_seq
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let ordinal = sequence.entry(format!("{purpose}@{step}")).or_insert(0);
        *ordinal += 1;
        format!("{}-{}-{}-{}", self.turn_id, purpose, step, ordinal)
    }

    /// The journal this recorder writes to, for replaying a fact it already recorded.
    pub fn journal(&self) -> &dyn ThreadJournal {
        self.log.as_ref()
    }

    /// Whether this run resumed an existing turn rather than starting a new one.
    pub fn resumed_turn(&self) -> bool {
        self.resumed_turn
    }

    /// Whether a finished call may be replayed instead of re-asked.
    pub fn replay_recorded_calls(&self) -> bool {
        self.policy.replay_recorded_calls
    }

    /// The finished response of a recorded call, read from an index built once.
    ///
    /// The first ask folds the committed journal; every later ask is a map lookup. The index
    /// describes the journal as it was when the recorder opened, which is exactly the set of
    /// calls a resumed turn may replay.
    pub async fn recorded_response(
        &self,
        call_id: &str,
    ) -> crate::error::Result<Option<crate::model::ChatResponse>> {
        let index = self
            .recorded_index
            .get_or_try_init(|| async {
                crate::journal::models::index_recorded_responses(self.log.as_ref()).await
            })
            .await?;
        Ok(index.get(call_id).cloned())
    }

    /// The committed prefix the recorder started from.
    pub fn initial(&self) -> &JournalProjection {
        &self.initial
    }

    /// Restores the state the journal was opened with, releasing the serialized copy.
    ///
    /// Callers restore once, right after opening; afterwards only the running state is kept.
    pub fn restore_initial(&self) -> crate::error::Result<Option<AgentState>> {
        let json = self
            .initial_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        match json {
            Some(json) => Ok(Some(
                AgentState::from_json_str(&json).map_err(crate::error::Error::from)?,
            )),
            None => Ok(None),
        }
    }

    /// The last durably committed sequence number.
    pub fn durable_seq(&self) -> u64 {
        self.lock().durable_seq
    }

    /// Message ids already present in the committed transcript.
    pub fn accepted_message_ids(&self) -> HashSet<String> {
        self.lock().recorded_messages.keys().cloned().collect()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, RecorderState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn check(state: &RecorderState) -> crate::error::Result<()> {
        if state.closed {
            return Err(journal_error("Session recorder closed"));
        }
        if let Some(failure) = &state.failure {
            return Err(journal_error(format!(
                "Session persistence failed: {failure}"
            )));
        }
        Ok(())
    }

    /// Buffers a fact, returning its assigned sequence number.
    pub fn append<T: serde::Serialize>(
        &self,
        event_type: &str,
        payload: &T,
    ) -> crate::error::Result<u64> {
        self.append_required(event_type, payload, true)
    }

    /// Buffers a fact; `required` facts stop recovery when an extension type is unknown.
    pub fn append_required<T: serde::Serialize>(
        &self,
        event_type: &str,
        payload: &T,
        required: bool,
    ) -> crate::error::Result<u64> {
        self.append_serialized_required(event_type, serde_json::to_string(payload)?, required)
    }

    /// Buffers a fact whose payload is already serialized JSON.
    ///
    /// Checkpoints build their payload by streaming the state into it (see
    /// [`checkpoint_payload`]); going through a `serde_json::Value` would materialize the whole
    /// conversation a second time.
    fn append_serialized_required(
        &self,
        event_type: &str,
        payload_json: impl Into<std::sync::Arc<String>>,
        required: bool,
    ) -> crate::error::Result<u64> {
        let payload_json: std::sync::Arc<String> = payload_json.into();
        let mut guard = self.lock();
        Self::check(&guard)?;
        let bytes = payload_json.len();
        let inflight_bytes = guard
            .inflight
            .as_ref()
            .map(|inflight| inflight.bytes)
            .unwrap_or(0);
        let buffered = guard.pending_bytes.saturating_add(inflight_bytes);
        if !admits_bytes(guard.pending_bytes, inflight_bytes, bytes) {
            tracing::warn!(
                run = %self.run_id,
                turn = %self.turn_id,
                buffered,
                bytes,
                ceiling = MAX_PENDING_BYTES,
                event_type,
                "refusing to buffer a session fact: the pending batch is already at its ceiling"
            );
            return Err(journal_error("Session pending buffer exhausted"));
        }
        let inflight_events = guard
            .inflight
            .as_ref()
            .map(|inflight| inflight.events.len() as u64)
            .unwrap_or(0);
        let seq = guard.durable_seq + inflight_events + guard.pending.len() as u64 + 1;
        // Freeze a completed tool result when the fact is accepted: a parallel batch's
        // canonical context may only receive it after a checkpoint captured a state that
        // lacks it.
        let completed = if event_type == "action/end" {
            completed_action_result(payload_json.as_str())
        } else {
            None
        };
        let event = JournalEvent::new(
            uuid::Uuid::new_v4().to_string(),
            seq,
            chrono::Utc::now().timestamp_millis(),
            event_type,
            Some(self.run_id.clone()),
            Some(self.turn_id.clone()),
            required,
            payload_json,
        )?;
        super::JournalEventTypes::validate(&event)?;
        if let Some((id, result)) = completed {
            guard.completed_tool_results.insert(id, result);
        }
        guard.pending.push(event);
        guard.pending_bytes += bytes;
        guard.bytes_since_checkpoint = guard.bytes_since_checkpoint.saturating_add(bytes as u64);
        Ok(seq)
    }

    /// Re-bases the uncommitted buffer onto the journal's current head.
    ///
    /// Another writer advanced the committed prefix while this batch was in flight. The events
    /// are still unpublished, so they are renumbered to follow the new head and published under
    /// a **new** batch id: the old id is bound to the old sequence numbers, and replaying it
    /// would be rejected as a reused id. Only the current owner may re-base — a fenced writer
    /// must stop rather than append to a prefix it no longer owns, which is why the lease is
    /// renewed first.
    async fn rebase_onto_head(&self) -> crate::error::Result<(String, u64)> {
        self.log.renew(&self.writer, self.lease).await?;
        let head = self.log.head().await?;
        let batch_id = uuid::Uuid::new_v4().to_string();
        let mut guard = self.lock();
        let mut seq = head.seq;
        if let Some(inflight) = guard.inflight.as_mut() {
            inflight.batch_id = batch_id.clone();
            for event in Arc::make_mut(&mut inflight.events).iter_mut() {
                seq += 1;
                event.seq = seq;
            }
        }
        for event in guard.pending.iter_mut() {
            seq += 1;
            event.seq = seq;
        }
        guard.durable_seq = head.seq;
        Ok((batch_id, head.seq))
    }

    /// Publishes the pending buffer as one commit.
    ///
    /// Only one flush may be in flight. Events appended while a commit is awaiting storage are
    /// kept in `pending` and their sequence numbers follow the reserved in-flight batch; a
    /// successful commit acknowledges exactly the reserved events instead of clearing whatever
    /// happens to be pending at that moment.
    pub async fn flush(&self) -> crate::error::Result<()> {
        // Serializes commits on this recorder. `append` remains synchronous and lock-scoped.
        crate::diag::mark("flush:enter");
        let _flush_guard = self.flush_lock.lock().await;
        let (batch, expected) = {
            let mut guard = self.lock();
            Self::check(&guard)?;
            // A flush that reached the fatal path restores its events and clears `inflight`, so
            // a leftover in-flight batch only exists if a caller dropped the future mid-commit.
            // Recover it before admitting new events.
            if guard.inflight.is_some() {
                let inflight = guard.inflight.take().expect("inflight checked");
                let mut restored = Arc::unwrap_or_clone(inflight.events);
                restored.extend(guard.pending.drain(..));
                guard.pending = restored;
                guard.pending_bytes += inflight.bytes;
            }
            if guard.pending.is_empty() {
                return Ok(());
            }
            let batch_id = uuid::Uuid::new_v4().to_string();
            let events: Vec<JournalEvent> = guard.pending.drain(..).collect();
            let bytes = guard.pending_bytes;
            guard.pending_bytes = 0;
            let expected = guard.durable_seq;
            guard.inflight = Some(InflightBatch {
                batch_id: batch_id.clone(),
                events: Arc::new(events),
                bytes,
            });
            (batch_id, expected)
        };

        let mut attempt = 0usize;
        let mut rebases = 0usize;
        crate::diag::mark("flush:batch");
        // The batch id and the expected prefix change when the batch is re-based onto a head
        // that moved under it, so both are loop-local rather than fixed for the whole flush.
        let (mut batch, mut expected) = (batch, expected);
        loop {
            attempt += 1;
            let (events, bytes) = {
                let guard = self.lock();
                let inflight = guard
                    .inflight
                    .as_ref()
                    .filter(|inflight| inflight.batch_id == batch)
                    .ok_or_else(|| journal_error("Session commit batch disappeared"))?;
                (Arc::clone(&inflight.events), inflight.bytes)
            };
            let commit = match self.log.renew(&self.writer, self.lease).await {
                Ok(()) => {
                    self.log
                        .commit(&self.writer, &batch, expected, events.as_slice())
                        .await
                }
                Err(error) => Err(error),
            };
            match commit {
                Ok(head) => {
                    crate::diag::mark("flush:committed");
                    {
                        let mut guard = self.lock();
                        guard.durable_seq = head.seq;
                        guard.inflight = None;
                    }
                    if let Some(exporter) = &self.exporter {
                        // Export is best effort: a failed drain is retried by the next flush and
                        // never fails the execution that produced the facts. It is not silent,
                        // though: a sink that keeps failing must be visible (#4139).
                        if let Err(error) = exporter.drain().await {
                            tracing::warn!(
                                %error,
                                "journal export failed; the next flush retries from the same cursor"
                            );
                        }
                    }
                    // Keep the read path short: a cold start folds the tail after the snapshot
                    // instead of the whole chain.
                    self.publish_snapshot_if_due().await;
                    crate::diag::mark("flush:done");
                    return Ok(());
                }
                Err(error) => {
                    let message = error.to_string();
                    // The committed prefix moved under this recorder: another writer (a second
                    // process, or a run this process already forgot) committed while this batch
                    // was in flight. The facts are still unpublished, so renumber them onto the
                    // new head and publish again instead of failing the whole run.
                    if is_stale_prefix(&message) && rebases < FLUSH_REBASES {
                        rebases += 1;
                        match self.rebase_onto_head().await {
                            Ok((rebased, head_seq)) => {
                                tracing::warn!(
                                    run = %self.run_id,
                                    head_seq,
                                    attempt,
                                    "the committed prefix advanced; re-basing the pending batch"
                                );
                                batch = rebased;
                                expected = head_seq;
                                continue;
                            }
                            Err(error) => tracing::warn!(
                                run = %self.run_id,
                                %error,
                                "re-basing the pending batch failed"
                            ),
                        }
                    }
                    // A transient storage/CAS failure must not poison the whole run. Retry the
                    // identical batch: the journal resolves a replayed batch id idempotently.
                    if is_retryable_session_error(&message) && attempt < FLUSH_ATTEMPTS {
                        let backoff = FLUSH_RETRY_BASE
                            .saturating_mul(1u32 << (attempt - 1).min(4))
                            .min(Duration::from_secs(2));
                        tracing::warn!(
                            run = %self.run_id,
                            attempt,
                            backoff_ms = backoff.as_millis() as u64,
                            %error,
                            "session commit failed transiently; retrying the same batch"
                        );
                        tokio::time::sleep(backoff).await;
                        continue;
                    }
                    // Fatal (or retries exhausted): keep the events for diagnostics and make
                    // the failure sticky, so no later write can pretend to have persisted.
                    {
                        let mut guard = self.lock();
                        let mut restored = match guard.inflight.take() {
                            Some(inflight) if inflight.batch_id == batch => {
                                Arc::unwrap_or_clone(inflight.events)
                            }
                            // Defensive: the in-flight slot is ours (flush is serialized), so
                            // this only happens if the state was reset underneath us. Restore
                            // the batch we committed instead of dropping its events.
                            _ => Arc::unwrap_or_clone(events),
                        };
                        restored.extend(guard.pending.drain(..));
                        guard.pending = restored;
                        guard.pending_bytes += bytes;
                        if guard.failure.is_none() {
                            guard.failure = Some(message.clone());
                        }
                    }
                    tracing::error!(
                        run = %self.run_id,
                        turn = %self.turn_id,
                        epoch = self.writer.epoch,
                        owner = %self.writer.owner,
                        lease_ms = self.lease.as_millis() as u64,
                        attempt,
                        %error,
                        "session commit failed permanently; the run cannot make progress"
                    );
                    return Err(journal_error(format!(
                        "Failed to commit session prefix: {message}"
                    )));
                }
            }
        }
    }

    /// Publishes a snapshot when enough new facts have been committed since the last one.
    ///
    /// Snapshots are the only thing that keeps a long session's *cold start* bounded, but they
    /// are pure housekeeping: a failure here is logged and retried by a later flush, never
    /// propagated to the run that produced the facts.
    async fn publish_snapshot_if_due(&self) {
        let due = {
            let state = self.lock();
            let behind = state.durable_seq.saturating_sub(state.snapshot_seq);
            let elapsed = now_ms().saturating_sub(state.snapshot_at_ms);
            behind > 0
                && (behind >= SNAPSHOT_EVERY_EVENTS || elapsed >= SNAPSHOT_EVERY.as_millis() as i64)
        };
        if !due {
            return;
        }
        let outcome = self
            .log
            .publish_snapshot(&self.writer, JournalRetention::from_env())
            .await;
        let mut state = self.lock();
        state.snapshot_at_ms = now_ms();
        match outcome {
            Ok(Some(seq)) => state.snapshot_seq = seq,
            Ok(None) => {}
            Err(error) => tracing::warn!(
                run = %self.run_id,
                turn = %self.turn_id,
                %error,
                "publishing a session snapshot failed; the journal is still correct"
            ),
        }
    }

    /// A point-in-time health snapshot of this recorder.
    ///
    /// Lets a host alert on a lease whose heartbeat stopped (the run would otherwise lose
    /// ownership only when the lease finally expires) and on a cold start whose replay is
    /// growing with the journal.
    pub fn metrics(&self) -> SessionMetrics {
        let state = self.lock();
        let heartbeat_age_ms = self
            .heartbeat
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .map(|heartbeat| {
                let last = heartbeat.last_renew_ms.load(Ordering::SeqCst);
                (now_ms().saturating_sub(last)).max(0) as u64
            });
        SessionMetrics {
            durable_seq: state.durable_seq,
            pending_events: state.pending.len(),
            pending_bytes: state.pending_bytes,
            replay_ms: self.replay_ms,
            snapshot_seq: state.snapshot_seq,
            snapshot_age_ms: (state.snapshot_at_ms > 0)
                .then(|| (now_ms().saturating_sub(state.snapshot_at_ms)).max(0) as u64),
            heartbeat_age_ms,
            lease_ms: self.lease.as_millis() as u64,
        }
    }

    /// Buffers a fact and immediately commits it: an acknowledged boundary.
    pub async fn record<T: serde::Serialize>(
        &self,
        event_type: &str,
        payload: &T,
    ) -> crate::error::Result<u64> {
        let seq = self.append(event_type, payload)?;
        self.flush().await?;
        Ok(seq)
    }

    /// Buffers a fact only while the recorder is still open.
    pub fn record_if_open<T: serde::Serialize>(
        &self,
        event_type: &str,
        payload: &T,
    ) -> crate::error::Result<Option<u64>> {
        if self.lock().closed {
            return Ok(None);
        }
        Ok(Some(self.append(event_type, payload)?))
    }

    /// Records an action id for a tool call, so action and tool facts can be correlated.
    pub fn action_started(&self, tool_call_id: &str, action_id: &str) {
        self.lock()
            .action_ids
            .insert(tool_call_id.to_string(), action_id.to_string());
    }

    /// The action id recorded for a tool call (`""` when unknown).
    pub fn action_id(&self, tool_call_id: &str) -> String {
        self.lock()
            .action_ids
            .get(tool_call_id)
            .cloned()
            .unwrap_or_default()
    }

    /// Records the run/turn start facts and the first input.
    pub async fn start(&self, input: &[Msg], state: &AgentState) -> crate::error::Result<()> {
        if !self.had_baseline {
            self.append(
                "migration/baseline",
                &serde_json::json!({ "stateJson": state.to_json()?, "coverage": "baseline_only" }),
            )?;
        }
        if !self.initial.active_runs.is_empty() {
            self.append(
                "recovery/applied",
                &serde_json::json!({
                    "interruptedRuns": self.initial.active_runs,
                    "sourceSeq": self.initial.as_of_seq,
                }),
            )?;
        }
        self.append(
            "run/start",
            &serde_json::json!({ "executionRunId": self.run_id, "coverage": "adapter_chunks" }),
        )?;
        self.append(
            if self.resumed_turn {
                "turn/resumed"
            } else {
                "turn/start"
            },
            &serde_json::json!({ "turnId": self.turn_id }),
        )?;
        {
            let mut guard = self.lock();
            for message in input {
                guard.input_messages.insert(message.id.clone());
            }
        }
        self.append("input/received", &serde_json::json!({ "messages": input }))?;
        self.flush().await
    }

    /// Marks a reasoning iteration boundary.
    pub fn step(&self, iteration: usize) -> crate::error::Result<()> {
        self.end_open_step()?;
        let step_id = uuid::Uuid::new_v4().to_string();
        self.append(
            "step/start",
            &serde_json::json!({ "stepId": step_id, "iteration": iteration }),
        )?;
        let mut guard = self.lock();
        guard.step_id = Some(step_id);
        guard.resumed_step = None;
        Ok(())
    }

    /// Opens a step for an acting continuation: iteration `iteration` runs its acting phase
    /// again without another model decision (Java `InvocationRecorder.resumeStep`). Idempotent:
    /// repeating the call for the step already open writes nothing more.
    pub fn resume_step(&self, iteration: usize) -> crate::error::Result<()> {
        if {
            let guard = self.lock();
            guard.step_id.is_some() && guard.resumed_step == Some(iteration)
        } {
            return Ok(());
        }
        self.end_open_step()?;
        let step_id = uuid::Uuid::new_v4().to_string();
        // A dedicated type, not `step/start`: readers rebuild the reasoning position from
        // `step/start`'s `iteration`, and this step is an acting pass at that same iteration.
        // `required: false` leaves it optional for readers that do not know it.
        self.append_required(
            "step/resumed",
            &serde_json::json!({ "stepId": step_id, "iteration": iteration, "phase": "ACTING" }),
            false,
        )?;
        let mut guard = self.lock();
        guard.step_id = Some(step_id);
        guard.resumed_step = Some(iteration);
        Ok(())
    }

    /// Closes the open step as `continued`, if there is one.
    fn end_open_step(&self) -> crate::error::Result<()> {
        let previous = self.lock().step_id.take();
        if let Some(step_id) = previous {
            self.append(
                "step/end",
                &serde_json::json!({ "stepId": step_id, "status": "continued" }),
            )?;
        }
        Ok(())
    }

    /// Records the turn's final message and its logical outcome.
    pub fn result(&self, result: Option<&Msg>) -> crate::error::Result<()> {
        let mut guard = self.lock();
        if let Some(message) = result {
            guard.result_json = Some(serde_json::to_string(message)?);
            guard.result_reason = Some(format!("{:?}", message.generate_reason()).to_uppercase());
            guard.result_status = Some(outcome(message.generate_reason()).to_string());
        }
        Ok(())
    }

    /// Snapshots the working state as durable facts plus a checkpoint.
    pub fn capture_state(&self, state: &AgentState, reason: &str) -> crate::error::Result<()> {
        crate::diag::mark("checkpoint:capture");
        // A message id must be unique in the context: the reader folds journal facts by id, so a
        // repeated id can never be rebuilt (nor have its digest verified) from the journal.
        let mut seen = HashSet::new();
        if let Some(duplicate) = state.context.iter().find(|m| !seen.insert(m.id.as_str())) {
            return Err(journal_error(format!(
                "Agent state context holds duplicate message id `{}`",
                duplicate.id
            )));
        }
        let messages = message_json(state)?;
        let (state_fingerprint, state_escaped_len) = state_fingerprint(state)?;
        crate::diag::mark("checkpoint:fingerprint");

        // Decide what changed under the lock, then append with the lock released:
        // `append` takes the same (non-reentrant) mutex.
        let (replaced, durable_seq, fresh, changed, checkpoint_due, full_checkpoint) = {
            let mut guard = self.lock();
            Self::check(&guard)?;
            // Only an I-frame carries the conversation. Everything else is a prefix frame: the
            // messages are already facts of their own (`message/*`), and recovery splices them
            // back into the checkpointed state, so repeating them here would store the
            // conversation once per checkpoint.
            // A checkpoint is due on the interval, at a turn boundary, or right before a model
            // call; only the interval frames (and the first one) are full. When prefix frames are
            // disabled every due checkpoint is full, which is the durable layer's requirement.
            let interval_due = guard.previous_state.is_none()
                || guard.bytes_since_checkpoint >= CHECKPOINT_INTERVAL_BYTES;
            let checkpoint_due = interval_due
                // A turn boundary is the one point recovery starts from: the host reads the
                // newest checkpoint, so deferring it would resume the turn from a stale
                // conversation. Model calls inside a turn stay on the byte interval.
                || reason.starts_with("run_")
                || reason == "durable_boundary";
            let full_checkpoint = !CHECKPOINT_PREFIX_FRAMES || interval_due;
            let unchanged = guard.previous_state == Some(state_fingerprint)
                && state
                    .context
                    .iter()
                    .zip(messages.iter())
                    .all(|(message, fingerprint)| {
                        guard.recorded_messages.get(&message.id) == Some(fingerprint)
                    });
            // An unchanged state still needs a checkpoint when one is due: a capture that
            // updated `previous_state` while deferring the checkpoint left the durable one
            // stale, so skipping here would keep the stale one forever.
            if unchanged && !checkpoint_due {
                crate::diag::mark("checkpoint:skipped");
                return Ok(());
            }
            crate::diag::mark("checkpoint:unchanged");
            let mut prefix = 0;
            while prefix < guard.previous_messages.len()
                && prefix < messages.len()
                && guard.previous_messages[prefix] == messages[prefix]
            {
                prefix += 1;
            }
            let replaced = prefix < guard.previous_messages.len();
            crate::diag::mark("checkpoint:prefix");
            let durable_seq = guard.durable_seq;
            let mut fresh = Vec::new();
            for (index, message) in state.context.iter().enumerate() {
                // Compare fingerprints, not ids: a message rewritten under the same id has to
                // re-commit its fact, or the transcript keeps the old content.
                let fingerprint = messages[index];
                let previous = guard
                    .recorded_messages
                    .insert(message.id.clone(), fingerprint);
                if previous != Some(fingerprint) {
                    let applied = guard.input_messages.contains(&message.id);
                    // A rewrite carries the original event type's pitfalls: re-emitting a
                    // tool-result message as `tool/result` would derive a second durable
                    // outcome for an execution that already has one (or none). It is recorded
                    // as an update instead.
                    let rewritten = previous.is_some();
                    // Record the index, not a clone: a tool result can be tens of kilobytes, and
                    // `state` is borrowed for the whole capture, so the message can be read after
                    // the lock is released (which `append` needs).
                    fresh.push((index, applied, rewritten));
                }
            }
            let current = checkpoint_fields(state)?;
            crate::diag::mark("checkpoint:fields");
            let mut changed: Vec<(&'static str, serde_json::Value)> = Vec::new();
            let before = &guard.previous_sections;
            for (event_type, now, previous) in [
                (
                    "task/changed",
                    &current.tasks_context,
                    &before.tasks_context,
                ),
                (
                    "plan/changed",
                    &current.plan_mode_context,
                    &before.plan_mode_context,
                ),
                (
                    "permission/changed",
                    &current.permission_context,
                    &before.permission_context,
                ),
            ] {
                if let Some(value) = now {
                    if Some(value) != previous.as_ref() {
                        changed.push((event_type, value.clone()));
                    }
                }
            }
            guard.previous_sections = current;
            (
                replaced,
                durable_seq,
                fresh,
                changed,
                checkpoint_due,
                full_checkpoint,
            )
        };
        crate::diag::mark("checkpoint:plan");

        if replaced {
            crate::diag::mark("checkpoint:replaced");
            self.append(
                "context/replaced",
                &ContextReplaced {
                    reason,
                    messages: state.context.as_slice(),
                    previous_as_of_seq: durable_seq,
                },
            )?;
        }

        for (index, applied, rewritten) in fresh {
            let message = &state.context[index];
            if applied {
                self.append(
                    "input/applied",
                    &InputApplied {
                        input_id: &message.id,
                    },
                )?;
            }
            if rewritten {
                // Same id, new content (a middleware evicting a tool result, a turn end
                // stamping a reply): a presentation update, not a new result or a new tool
                // request. Optional, so a reader that does not know the type skips it.
                self.append_required(
                    "x.rust.message.updated",
                    &MessageAppended { message: &message },
                    false,
                )?;
                continue;
            }
            self.append(
                message_event_type(&message),
                &MessageAppended { message: &message },
            )?;
            for call in message.tool_use_blocks() {
                self.append(
                    "tool/requested",
                    &ToolRequested {
                        message_id: &message.id,
                        tool_call_id: &call.id,
                        call,
                    },
                )?;
            }
        }

        for (event_type, value) in changed {
            self.append(event_type, &StateChanged { state: &value })?;
        }
        crate::diag::mark("checkpoint:fresh");
        crate::diag::mark("checkpoint:payload");
        if checkpoint_due {
            self.append_serialized_required(
                "state/checkpoint",
                checkpoint_payload(state, reason, state_escaped_len, full_checkpoint)?,
                true,
            )?;
        } else {
            crate::diag::mark("checkpoint:deferred");
        }
        crate::diag::mark("checkpoint:appended");
        {
            let mut guard = self.lock();
            guard.previous_state = Some(state_fingerprint);
            guard.previous_messages = messages;
            // Only a full frame restarts the interval: a prefix frame does not carry the
            // conversation, so the bytes it skipped still count towards the next I-frame.
            if full_checkpoint {
                guard.bytes_since_checkpoint = 0;
            }
        }
        crate::diag::mark("checkpoint:done");
        Ok(())
    }

    /// Acknowledged checkpoint for callers already inside this execution.
    pub async fn checkpoint_now(
        &self,
        state: &AgentState,
        reason: &str,
    ) -> crate::error::Result<()> {
        self.capture_checkpoint(state, reason).await?;
        self.flush().await?;
        self.reclaim_superseded().await;
        Ok(())
    }

    /// Buffers a checkpoint without publishing it, so the caller's next `flush` commits it
    /// together with the facts it belongs to.
    ///
    /// A `before_model` checkpoint only has to be durable before the provider is called, and the
    /// request facts are published by the same batch: committing the checkpoint on its own split
    /// one model call into two transactions, paying a second digest, a second read and a second
    /// rewrite of the scope for the sake of a buffered `step/start`.
    ///
    /// Only a batch that cannot hold both is split: there the facts behind the checkpoint have
    /// to be published first so the checkpoint is not refused for their sake. `capture_state`
    /// validates before it appends anything, so a refused attempt leaves no trace to undo.
    async fn capture_checkpoint(
        &self,
        state: &AgentState,
        reason: &str,
    ) -> crate::error::Result<()> {
        if self.capture_state(state, reason).is_err() {
            self.flush().await?;
            self.capture_state(state, reason)?;
        }
        Ok(())
    }

    /// Drops the payloads of checkpoints this turn has superseded.
    ///
    /// Recovery always resumes from the newest checkpoint, so every earlier checkpoint of this
    /// turn is unreadable-by-design: a full `AgentState` (megabytes) per iteration that nothing
    /// consumes. Reclaiming their payloads keeps the journal at one checkpoint per turn without
    /// weakening the durability of what the turn actually did.
    async fn reclaim_superseded(&self) {
        let keep_seq = self.durable_seq();
        if let Err(error) = self
            .log
            .reclaim_superseded_checkpoints(&self.turn_id, keep_seq)
            .await
        {
            tracing::warn!(
                turn = %self.turn_id,
                %error,
                "superseded checkpoint payloads kept for a later sweep"
            );
        }
    }

    /// Records a prepared model request and its dispatch, mirroring Java `prepareModel`.
    ///
    /// The `before_model` checkpoint runs first, so recovery never replays a model call whose
    /// input the journal does not have. `request/prepared` and `model/dispatch` are published
    /// by one commit: a request that reached the provider must be discoverable as dispatched.
    pub async fn prepare_model(
        &self,
        input: &crate::middleware::ModelCallInput,
        call_id: &str,
        purpose: &str,
        state: Option<&AgentState>,
    ) -> crate::error::Result<()> {
        if let Some(state) = state {
            // The checkpoint rides the batch that publishes the request: one model call is one
            // transaction, and the checkpoint is still durable before the provider is called.
            self.capture_checkpoint(state, "before_model").await?;
        }
        // `request/prepared` is the only event that used to carry the full request payload, and
        // no read path consumes it: recovery uses the checkpoint plus `model/dispatch`, and the
        // projection drops it as a builtin. The bodies are already facts of their own, so the
        // default records the ids and a digest instead of the conversation a second time; a host
        // without provider-level forensics needs can turn the fact off entirely.
        if self.policy.record_model_requests {
            // A borrowed projection: serializing the request straight from the input avoids
            // building a `serde_json::Value` tree of the whole conversation first.
            #[derive(serde::Serialize)]
            #[serde(rename_all = "camelCase")]
            struct PreparedRequest<'a> {
                model_call_id: &'a str,
                purpose: &'a str,
                model: &'a str,
                /// Ids of the messages the call was shown, in order.
                #[serde(skip_serializing_if = "Option::is_none")]
                message_ids: Option<Vec<&'a str>>,
                /// SHA-256 over the message bodies those ids name.
                #[serde(skip_serializing_if = "Option::is_none")]
                messages_digest: Option<String>,
                /// SHA-256 over the tool schemas: they are static, so the digest proves which
                /// tool set a call was given without repeating the schemas every time.
                #[serde(skip_serializing_if = "Option::is_none")]
                tools_digest: Option<String>,
                /// Present only when `record_model_request_bodies` inlines the request again.
                #[serde(skip_serializing_if = "Option::is_none")]
                messages: Option<&'a [Msg]>,
                #[serde(skip_serializing_if = "Option::is_none")]
                tools: Option<&'a [crate::model::ToolSchema]>,
                options: serde_json::Value,
            }
            let body = self.policy.record_model_request_bodies;
            let (message_ids, messages_digest, tools_digest) = if body {
                (None, None, None)
            } else {
                (
                    Some(
                        input
                            .messages
                            .iter()
                            .map(|message| message.id.as_str())
                            .collect::<Vec<_>>(),
                    ),
                    Some(digest_json(&input.messages)?),
                    Some(digest_json(&input.tools)?),
                )
            };
            self.append(
                "request/prepared",
                &PreparedRequest {
                    model_call_id: call_id,
                    purpose,
                    model: input.model.model_name(),
                    message_ids,
                    messages_digest,
                    tools_digest,
                    messages: body.then_some(&input.messages),
                    tools: body.then_some(&input.tools),
                    options: options_payload(&input.options),
                },
            )?;
        }
        self.append(
            "model/dispatch",
            &serde_json::json!({ "modelCallId": call_id, "attemptId": call_id }),
        )?;
        crate::diag::mark("request:prepared");
        self.flush().await?;
        // Only now is a checkpoint captured above durable, so only now can its superseded
        // predecessors be swept.
        self.reclaim_superseded().await;
        Ok(())
    }

    /// Records the terminal turn/run facts and releases the writer lease.
    pub async fn finish(&self, state: &AgentState, status: &str) -> crate::error::Result<()> {
        self.finish_with_error(state, status, None).await
    }

    /// Records the terminal turn/run facts and releases the writer lease.
    ///
    /// `error` is persisted on `turn/*` and `run/end`, so a failed run can report the
    /// provider/tool failure message instead of a generic "run failed" later on.
    pub async fn finish_with_error(
        &self,
        state: &AgentState,
        status: &str,
        error: Option<&str>,
    ) -> crate::error::Result<()> {
        crate::diag::mark("commit:finish");
        let result = self.finish_inner(state, status, error).await;
        self.close().await;
        result
    }

    async fn finish_inner(
        &self,
        state: &AgentState,
        status: &str,
        error: Option<&str>,
    ) -> crate::error::Result<()> {
        // A parallel batch publishes completed actions before adding their results to the
        // context. Only the cancellation snapshot is supplemented: the live state, the batch's
        // own (possibly rewritten) results and settled calls stay untouched.
        let snapshot = if status == "cancelled" {
            self.cancellation_state(state)
        } else {
            None
        };
        self.capture_state(snapshot.as_ref().unwrap_or(state), &format!("run_{status}"))?;
        let (result_json, result_reason, result_status, step_id) = {
            let mut guard = self.lock();
            (
                guard.result_json.clone(),
                guard.result_reason.clone(),
                guard.result_status.clone(),
                guard.step_id.take(),
            )
        };
        let terminal = if status == "completed" {
            result_status.unwrap_or_else(|| status.to_string())
        } else {
            status.to_string()
        };
        if let Some(json) = result_json {
            if terminal != "suspended" {
                self.append(
                    "turn/output",
                    &serde_json::json!({
                        "message": serde_json::from_str::<serde_json::Value>(&json)?,
                        "status": if terminal == "completed" { "completed" } else { "incomplete" },
                    }),
                )?;
            }
        }
        let outcome_payload = {
            let mut payload = serde_json::json!({ "status": terminal, "reason": result_reason });
            if let Some(error) = error.filter(|error| !error.is_empty()) {
                payload["error"] = serde_json::Value::String(error.to_string());
            }
            payload
        };
        if let Some(step_id) = step_id {
            self.append(
                "step/end",
                &serde_json::json!({ "stepId": step_id, "status": terminal }),
            )?;
        }
        self.append(&format!("turn/{terminal}"), &outcome_payload)?;
        self.append("run/end", &outcome_payload)?;
        self.flush().await
    }

    /// Builds the cancellation snapshot: completed `action/end` results whose call is still
    /// unpaired in the live context, added on top of the current state.
    ///
    /// Only a `cancelled` finish does this. A checkpoint that ran after a completed action but
    /// before the batch published its result would otherwise leave an assistant `tool_use` with
    /// no result, so a resume re-executes a tool that already succeeded.
    fn cancellation_state(&self, state: &AgentState) -> Option<AgentState> {
        let pending = pending_tool_use_ids(state);
        let completed: Vec<ToolResultBlock> = {
            let guard = self.lock();
            guard
                .completed_tool_results
                .values()
                .filter(|result| {
                    result
                        .id
                        .as_deref()
                        .map(|id| pending.contains(id))
                        .unwrap_or(false)
                        && !result.is_suspended()
                })
                .cloned()
                .collect()
        };
        if completed.is_empty() {
            return None;
        }
        let mut snapshot = state.clone();
        for block in completed {
            let id = block.id.clone().unwrap_or_default();
            snapshot.context_mut().push(
                crate::message::MsgBuilder::new()
                    .id(format!("recovered_{id}"))
                    .role(MsgRole::Tool)
                    .content(vec![ContentBlock::ToolResult(block)])
                    .build(),
            );
        }
        Some(snapshot)
    }

    /// Releases the writer lease. Idempotent.
    pub async fn close(&self) {
        {
            let mut guard = self.lock();
            if guard.closed {
                return;
            }
            guard.closed = true;
        }
        // Stop renewing *before* releasing: a tick that lands after the release would claim the
        // lease again and leave the session owned by a recorder nobody will ever close.
        self.stop_heartbeat().await;
        let _ = self.log.release(&self.writer).await;
    }

    /// Stops the background lease renewal and waits for its task to end.
    async fn stop_heartbeat(&self) {
        let heartbeat = self
            .heartbeat
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(heartbeat) = heartbeat {
            heartbeat.shutdown().await;
        }
    }

    /// Records the runtime facts not already captured at a model/tool boundary.
    ///
    /// Interaction requests and resolutions are the highest-value facts here: they are what
    /// `respond` and `resume` resolve against.
    pub fn observe(&self, event: &crate::event::AgentEvent) -> crate::error::Result<()> {
        use crate::event::AgentEvent;
        match event {
            AgentEvent::RequireUserConfirm(data) => {
                for call in tool_calls_of(data) {
                    self.append(
                        "interaction/requested",
                        &serde_json::json!({
                            "requestId": call.id,
                            "kind": "confirmation",
                            "call": call,
                        }),
                    )?;
                }
            }
            AgentEvent::RequireExternalExecution(data) => {
                for call in tool_calls_of(data) {
                    self.append(
                        "interaction/requested",
                        &serde_json::json!({
                            "requestId": call.id,
                            "kind": "external_execution",
                            "call": call,
                        }),
                    )?;
                }
            }
            AgentEvent::ExternalExecutionResult(data) => {
                for result in tool_results_of(data) {
                    self.append(
                        "interaction/resolved",
                        &serde_json::json!({
                            "requestId": result.id,
                            "kind": "external_execution",
                            "result": result,
                        }),
                    )?;
                }
            }
            AgentEvent::UserConfirmResult(data) => {
                for result in tool_results_of(data) {
                    self.append(
                        "interaction/resolved",
                        &serde_json::json!({
                            "requestId": result.id,
                            "kind": "confirmation",
                            "result": result,
                        }),
                    )?;
                }
            }
            AgentEvent::RequestStop(_) => {
                self.append(
                    "run/stop_requested",
                    &serde_json::json!({ "event": "REQUEST_STOP" }),
                )?;
            }
            AgentEvent::Custom(data) => {
                // In-band markers: mirror Java's `InvocationRecorder.observe`, which routes a
                // `CustomEvent` by its name. A harness marker keyed by `kind` (compaction, …)
                // carries no `name` and stays unobserved here.
                let name = data
                    .fields
                    .get("name")
                    .and_then(|value| value.as_str())
                    .unwrap_or_default();
                match name {
                    "" | "action_observation" => {}
                    "context_build" => {
                        self.append("context/build", &serde_json::json!({ "event": event }))?;
                    }
                    "task_verification" => {
                        self.append(
                            "verification/result",
                            &serde_json::json!({ "event": event }),
                        )?;
                    }
                    other => {
                        self.append_required(
                            &format!("extension/{other}"),
                            &serde_json::json!({ "event": event }),
                            false,
                        )?;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
}

fn message_event_type(message: &Msg) -> &'static str {
    if message
        .content
        .iter()
        .any(|b| matches!(b, ContentBlock::ToolResult(_)))
    {
        "tool/result"
    } else if message.role == MsgRole::Assistant {
        "message/assistant"
    } else if message.role == MsgRole::System {
        "message/system"
    } else {
        "message/user"
    }
}

/// The frozen `action/end` result, tolerating the polymorphic discriminator that early
/// writers omitted.
fn completed_action_result(payload_json: &str) -> Option<(String, ToolResultBlock)> {
    let payload: serde_json::Value = serde_json::from_str(payload_json).ok()?;
    let id = payload.get("toolCallId")?.as_str()?.to_string();
    let mut result = payload.get("result").filter(|v| !v.is_null())?.clone();
    if let Some(object) = result.as_object_mut() {
        object
            .entry("type")
            .or_insert_with(|| serde_json::json!("tool_result"));
    }
    let block: ToolResultBlock = serde_json::from_value(result).ok()?;
    Some((id, block))
}

/// Ids of tool calls whose `tool_use` carries no matching `tool_result` in the context.
fn pending_tool_use_ids(state: &AgentState) -> BTreeSet<String> {
    let mut used = BTreeSet::new();
    let mut answered = BTreeSet::new();
    for message in state.context.iter() {
        used.extend(message.tool_use_blocks().map(|call| call.id.clone()));
        answered.extend(
            message
                .tool_result_blocks()
                .filter_map(|result| result.id.clone()),
        );
    }
    used.difference(&answered).cloned().collect()
}

fn message_json(state: &AgentState) -> crate::error::Result<Vec<MessageFingerprint>> {
    state.context.iter().map(message_fingerprint).collect()
}

/// Fingerprint of one message, for "is this still the same message?" comparisons.
fn message_fingerprint(message: &Msg) -> crate::error::Result<MessageFingerprint> {
    let mut sink = HashingSink::default();
    serde_json::to_writer(&mut sink, message).map_err(crate::error::Error::from)?;
    Ok(sink.finish())
}

/// The hash a checkpoint records for its state.
///
/// A prefix checkpoint leaves the conversation out, so a replay rebuilds it from the `message/*`
/// facts. Recording the hash of the **conversation** turns that rebuild into a checked claim: a
/// projection that splices a different conversation back in fails instead of resuming from a
/// state nobody ever held.
///
/// Only the messages are hashed. The rest of the state is read back from the frame verbatim, and
/// its `HashMap` fields (`permission_context.*_rules`, ...) serialize in an order a re-parse need
/// not reproduce, so hashing them would reject a correct rebuild.
pub(crate) fn state_digest(state: &AgentState) -> crate::error::Result<u64> {
    context_digest(state.context())
}

/// Hash of a conversation, in message order.
///
/// `Msg` serialization is stable across a JSON round trip (unlike the state's `HashMap`s), so
/// this is deterministic between the writer's live state and a reader that re-parsed the facts.
pub(crate) fn context_digest(messages: &[Msg]) -> crate::error::Result<u64> {
    let mut sink = HashingSink::default();
    serde_json::to_writer(&mut sink, messages).map_err(crate::error::Error::from)?;
    Ok(sink.finish().hash)
}

/// Serializes the state once into a hashing sink to fingerprint it without its JSON text,
/// also reporting the escaped length the checkpoint payload will need.
fn state_fingerprint(state: &AgentState) -> crate::error::Result<(u64, usize)> {
    let mut sink = HashingSink::default();
    serde_json::to_writer(&mut sink, state).map_err(crate::error::Error::from)?;
    let escaped_len = sink.escaped_len;
    Ok((sink.finish().hash, escaped_len))
}

/// The changed-worthy sections of a state, compared against the previous capture.
fn checkpoint_fields(state: &AgentState) -> crate::error::Result<CheckpointFields> {
    Ok(CheckpointFields {
        tasks_context: Some(serde_json::to_value(&state.tasks_context)?),
        plan_mode_context: Some(serde_json::to_value(&state.plan_mode_context)?),
        permission_context: Some(serde_json::to_value(&state.permission_context)?),
    })
}

/// Payload of `context/replaced`, serialized straight from borrowed fields.
///
/// Materializing the whole conversation as a `serde_json::Value` tree first would push the
/// live heap to several times the conversation size; `append` serializes any `Serialize`
/// directly, so borrow instead.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct ContextReplaced<'a> {
    reason: &'a str,
    messages: &'a [Msg],
    previous_as_of_seq: u64,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct MessageAppended<'a> {
    message: &'a Msg,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct ToolRequested<'a> {
    message_id: &'a str,
    tool_call_id: &'a str,
    call: &'a crate::message::ToolUseBlock,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct InputApplied<'a> {
    input_id: &'a str,
}

#[derive(serde::Serialize)]
struct StateChanged<'a> {
    state: &'a serde_json::Value,
}

/// Builds the `state/checkpoint` payload with the state embedded as an escaped JSON string.
///
/// The state is streamed into the payload buffer, so a checkpoint of a multi-megabyte
/// conversation never exists as a second `String` (let alone as a `serde_json::Value`).
///
/// `full` chooses the frame kind. An I-frame carries the whole state; a P-frame carries only
/// what a replay cannot derive and leaves `context` to the `message/*` facts, flagged by
/// `contextFromEvents` so the reader splices the conversation back in.
fn checkpoint_payload(
    state: &AgentState,
    reason: &str,
    escaped_len: usize,
    full: bool,
) -> crate::error::Result<String> {
    let mut out: Vec<u8> = Vec::with_capacity(escaped_len + reason.len() + 112);
    if full {
        out.extend_from_slice(b"{\"projectorVersion\":1,\"stateJson\":\"");
    } else {
        // `stateDigest` names the conversation the frame leaves out: a replay that splices a
        // different one back in must fail, not resume. It covers only the messages, the part a
        // replay rebuilds (see `state_digest`).
        let digest = state_digest(state)?;
        out.extend_from_slice(b"{\"projectorVersion\":1,\"contextFromEvents\":true,");
        out.extend_from_slice(
            format!("\"stateDigest\":\"{digest:016x}\",\"stateJson\":\"").as_bytes(),
        );
    }
    {
        let mut sink = JsonStringSink { out: &mut out };
        if full {
            serde_json::to_writer(&mut sink, state).map_err(crate::error::Error::from)?;
        } else {
            serde_json::to_writer(&mut sink, &SansContext(state))
                .map_err(crate::error::Error::from)?;
        }
    }
    out.extend_from_slice(b"\",\"reason\":\"");
    escape_json_into(&mut out, reason.as_bytes());
    out.extend_from_slice(b"\"}");
    String::from_utf8(out).map_err(|error| journal_error(format!("checkpoint payload: {error}")))
}

/// SHA-256 over a value's JSON encoding, streamed into the hasher.
///
/// Used by `request/prepared` to name the bytes a call was shown without repeating them: the
/// conversation is serialized straight into the hash, so the digest costs no allocation of its
/// own even when the request carries megabytes of history.
fn digest_json<T: serde::Serialize>(value: &T) -> crate::error::Result<String> {
    use sha2::{Digest, Sha256};

    struct Sink(Sha256);
    impl std::io::Write for Sink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.update(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let mut sink = Sink(Sha256::new());
    serde_json::to_writer(&mut sink, value).map_err(crate::error::Error::from)?;
    Ok(format!("{:x}", sink.0.finalize()))
}

/// Extracts tool calls from an event payload (`toolCalls` / `tool_calls`).
fn tool_calls_of(data: &crate::event::EventData) -> Vec<crate::message::ToolUseBlock> {
    for key in ["toolCalls", "tool_calls"] {
        if let Some(values) = data.fields.get(key).and_then(|v| v.as_array()) {
            return values
                .iter()
                .filter_map(|v| serde_json::from_value(v.clone()).ok())
                .collect();
        }
    }
    Vec::new()
}

/// Extracts tool results from an event payload (`toolResults` / `tool_results`).
fn tool_results_of(data: &crate::event::EventData) -> Vec<crate::message::ToolResultBlock> {
    for key in ["toolResults", "tool_results"] {
        if let Some(values) = data.fields.get(key).and_then(|v| v.as_array()) {
            return values
                .iter()
                .filter_map(|v| serde_json::from_value(v.clone()).ok())
                .collect();
        }
    }
    Vec::new()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use async_trait::async_trait;

    use super::*;
    use crate::journal::{
        AtomicJournalStorage, AtomicThreadJournal, MemoryJournalStorage, StorageValue,
    };

    #[test]
    fn a_fact_is_admitted_unless_it_would_push_the_batch_past_the_ceiling() {
        // A single fact is admitted however large it is: a checkpoint of a long conversation is
        // one fact, and the journal spills it to a blob at commit.
        assert!(admits_bytes(0, 0, MAX_PENDING_BYTES + 1));
        // A batch that repeats the conversation (`context/replaced` and then the
        // `state/checkpoint` carrying it again) must still be admitted, and so must one that
        // carries an oversized tool result plus the terminal facts of the turn.
        let state = MAX_PENDING_BYTES / 2;
        assert!(admits_bytes(state, 0, state));
        assert!(admits_bytes(state / 2, 0, state));
        // Only growth past the ceiling is refused.
        assert!(!admits_bytes(state, 0, state + 1));
        assert!(!admits_bytes(0, state * 2, 1));
    }

    /// C4: `stateDigest` covers only the conversation (which a prefix checkpoint leaves out and
    /// a replay rebuilds). The pending final-answer retry transcript is execution state carried
    /// verbatim in the checkpoint's `stateJson`, so it must not move the digest while a
    /// conversation change still does.
    #[test]
    fn state_digest_ignores_the_pending_final_answer_retry_but_covers_the_conversation() {
        let mut state = crate::state::AgentState::builder()
            .context(vec![Msg::user("hi"), Msg::assistant("draft")])
            .build();
        let base = state_digest(&state).expect("digest");
        state.set_final_answer_retry(Some(vec![Msg::assistant("rejected"), Msg::user("fix it")]));
        assert_eq!(state_digest(&state).expect("digest"), base);

        let payload = checkpoint_payload(&state, "run_completed", 0, false).expect("payload");
        let value: serde_json::Value = serde_json::from_str(&payload).expect("payload json");
        let state_json = value
            .get("stateJson")
            .and_then(|value| value.as_str())
            .expect("the prefix frame carries its stateJson");
        assert!(
            state_json.contains("final_answer_retry"),
            "the checkpoint state keeps the pending transcript: {state_json}"
        );
        let restored =
            crate::state::AgentState::from_json_str(state_json).expect("restore the state");
        assert_eq!(
            restored.final_answer_retry(),
            state.final_answer_retry(),
            "the pending transcript survives a checkpoint round trip"
        );

        state.context_mut().push(Msg::user("more"));
        assert_ne!(state_digest(&state).expect("digest"), base);
    }

    /// The event payloads that used to be built with `json!` are written by structs now.
    ///
    /// Their text must stay byte-for-byte what the macro produced: a payload is stored in the
    /// journal, read back by every projection and hashed into the commit, so a field order (or a
    /// `serde_json` feature) that drifted would change the bytes of a session — and the `sbytes`
    /// baseline — without any visible breakage.
    #[test]
    fn the_structured_payloads_serialize_exactly_as_the_json_macro_did() {
        let message = Msg::builder()
            .name("assistant")
            .role(MsgRole::Assistant)
            .block(ContentBlock::ToolUse(crate::message::ToolUseBlock::new(
                "call-1",
                "shell",
                crate::message::JsonMap::new(),
            )))
            .build();
        let call = message.tool_use_blocks().next().expect("the tool call");
        let messages = vec![message.clone()];
        let state = serde_json::json!({ "sessionId": "s1", "context": [] });
        let reason = "compaction";
        let durable_seq = 7;

        assert_eq!(
            serde_json::to_string(&ContextReplaced {
                reason,
                messages: messages.as_slice(),
                previous_as_of_seq: durable_seq,
            })
            .expect("context/replaced"),
            serde_json::json!({
                "reason": reason,
                "messages": &messages,
                "previousAsOfSeq": durable_seq,
            })
            .to_string(),
            "context/replaced must keep the bytes the macro wrote"
        );
        assert_eq!(
            serde_json::to_string(&MessageAppended { message: &message }).expect("message event"),
            serde_json::json!({ "message": &message }).to_string(),
            "a message event must keep the bytes the macro wrote"
        );
        assert_eq!(
            serde_json::to_string(&ToolRequested {
                message_id: &message.id,
                tool_call_id: &call.id,
                call,
            })
            .expect("tool/requested"),
            serde_json::json!({
                "messageId": &message.id,
                "toolCallId": &call.id,
                "call": call,
            })
            .to_string(),
            "tool/requested must keep the bytes the macro wrote"
        );
        assert_eq!(
            serde_json::to_string(&InputApplied {
                input_id: &message.id,
            })
            .expect("input/applied"),
            serde_json::json!({ "inputId": &message.id }).to_string(),
            "input/applied must keep the bytes the macro wrote"
        );
        assert_eq!(
            serde_json::to_string(&StateChanged { state: &state }).expect("state/changed"),
            serde_json::json!({ "state": &state }).to_string(),
            "state/changed must keep the bytes the macro wrote"
        );
    }

    #[tokio::test]
    async fn a_huge_tool_result_and_the_checkpoint_after_it_share_one_batch() {
        // Regression: an uncapped shell result buffered an oversized `tool/result`, and the
        // required `state/checkpoint` that followed it repeated the same conversation, so the
        // batch outgrew the buffer and the turn failed with "Session pending buffer exhausted"
        // — every buffered fact was lost and the session could not continue.
        let (log, _storage) = journal().await;
        let recorder = InvocationRecorder::open(Arc::clone(&log), Some("t1"))
            .await
            .unwrap();

        let huge = format!("\"{}\"", "x".repeat(MAX_PENDING_BYTES / 4));
        recorder
            .append_serialized_required("tool/result", huge.clone(), true)
            .expect("the oversized result is admitted");
        recorder
            .append_serialized_required("state/checkpoint", huge, true)
            .expect("the checkpoint repeating the state must still be admitted");

        recorder.flush().await.unwrap();
        assert_eq!(recorder.metrics().durable_seq, 2);
        assert_eq!(
            event_types(&*log).await,
            vec!["tool/result".to_string(), "state/checkpoint".to_string()]
        );
        recorder.close().await;
    }

    #[tokio::test]
    async fn a_batch_larger_than_the_previous_ceiling_still_accepts_the_rest_of_the_turn() {
        // Regression: `capture_state` buffers a conversation twice (`tool/result` or
        // `context/replaced`, then the `state/checkpoint` repeating it) and `finish` adds the
        // terminal facts. Once such a batch crossed the ceiling from below, every further append
        // was refused: the turn failed with "Session pending buffer exhausted" and the session
        // could not continue.
        let (log, _storage) = journal().await;
        let recorder = InvocationRecorder::open(Arc::clone(&log), Some("t1"))
            .await
            .unwrap();

        // 8 MiB each: an 8 MiB conversation checkpointed twice, i.e. 16 MiB of facts in one
        // batch — past the old ceiling, well inside the current one.
        let huge = format!("\"{}\"", "x".repeat(8 * 1024 * 1024));
        recorder
            .append_serialized_required("tool/result", huge.clone(), true)
            .expect("the oversized result is admitted");
        recorder
            .append_serialized_required("state/checkpoint", huge, true)
            .expect("the checkpoint repeating the state must still be admitted");
        for event_type in ["turn/output", "step/end", "turn/completed", "run/end"] {
            recorder
                .append(event_type, &serde_json::json!({ "status": "completed" }))
                .unwrap_or_else(|error| panic!("{event_type} must still fit: {error}"));
        }

        recorder.flush().await.unwrap();
        assert_eq!(recorder.metrics().durable_seq, 6);
        recorder.close().await;
    }

    /// Storage that can be told to fail commit writes, to exercise sticky failures.
    struct FailingStorage {
        inner: MemoryJournalStorage,
        fail_commits: AtomicBool,
    }

    impl FailingStorage {
        fn new() -> Self {
            Self {
                inner: MemoryJournalStorage::new(),
                fail_commits: AtomicBool::new(false),
            }
        }
    }

    #[async_trait]
    impl AtomicJournalStorage for FailingStorage {
        async fn read(&self, path: &str) -> crate::error::Result<Option<StorageValue>> {
            self.inner.read(path).await
        }

        async fn compare_and_set(
            &self,
            path: &str,
            expected_version: u64,
            bytes: &[u8],
        ) -> crate::error::Result<bool> {
            if self.fail_commits.load(Ordering::SeqCst) && path.contains("/commits/") {
                return Err(crate::error::Error::Other("storage down".into()));
            }
            self.inner
                .compare_and_set(path, expected_version, bytes)
                .await
        }
    }

    /// Storage whose head reads can be made to fail, to exercise the open failure path.
    struct HeadFailingStorage {
        inner: MemoryJournalStorage,
        /// Head reads still allowed before every further one fails.
        head_reads_left: AtomicUsize,
    }

    #[async_trait]
    impl AtomicJournalStorage for HeadFailingStorage {
        async fn read(&self, path: &str) -> crate::error::Result<Option<StorageValue>> {
            if path.ends_with("head.json") {
                let left = self.head_reads_left.load(Ordering::SeqCst);
                if left == 0 {
                    // Fail exactly once, then behave: the test needs the session usable again
                    // to prove the failed open gave the lease back.
                    self.head_reads_left.store(usize::MAX, Ordering::SeqCst);
                    return Err(crate::error::Error::Other("head read failed".into()));
                }
                if left != usize::MAX {
                    self.head_reads_left.store(left - 1, Ordering::SeqCst);
                }
            }
            self.inner.read(path).await
        }

        async fn compare_and_set(
            &self,
            path: &str,
            expected_version: u64,
            bytes: &[u8],
        ) -> crate::error::Result<bool> {
            self.inner
                .compare_and_set(path, expected_version, bytes)
                .await
        }
    }

    /// Storage whose head reads can be paused once, to drop an open mid-replay.
    struct HeadGatedStorage {
        inner: MemoryJournalStorage,
        /// Head reads still allowed before the next one parks the caller.
        head_reads_left: AtomicUsize,
        entered: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }

    #[async_trait]
    impl AtomicJournalStorage for HeadGatedStorage {
        async fn read(&self, path: &str) -> crate::error::Result<Option<StorageValue>> {
            if path.ends_with("head.json") {
                let left = self.head_reads_left.load(Ordering::SeqCst);
                if left == 0 {
                    // Park once; the test aborts the open task here and never resumes it.
                    self.head_reads_left.store(usize::MAX, Ordering::SeqCst);
                    self.entered.notify_one();
                    self.release.notified().await;
                } else if left != usize::MAX {
                    self.head_reads_left.store(left - 1, Ordering::SeqCst);
                }
            }
            self.inner.read(path).await
        }

        async fn compare_and_set(
            &self,
            path: &str,
            expected_version: u64,
            bytes: &[u8],
        ) -> crate::error::Result<bool> {
            self.inner
                .compare_and_set(path, expected_version, bytes)
                .await
        }
    }

    /// A journal whose lease renewals can be made to fail on demand.
    ///
    /// The heartbeat has to tell two failures apart: a store that is temporarily unavailable
    /// (retry, the lease is still ours) and a journal that fenced the writer (stop, the slot
    /// belongs to somebody else). Both halves are exercised through this wrapper.
    struct FlakyRenewals {
        inner: Arc<dyn ThreadJournal>,
        /// Renewals still to reject; `usize::MAX` rejects every one of them.
        failures_left: AtomicUsize,
        /// How many renewals were attempted, including the rejected ones.
        attempts: AtomicUsize,
        /// The failure every rejected renewal answers with.
        message: String,
    }

    #[async_trait]
    impl ThreadJournal for FlakyRenewals {
        async fn head(&self) -> crate::error::Result<crate::journal::Head> {
            self.inner.head().await
        }

        async fn acquire(&self, owner: &str, lease: Duration) -> crate::error::Result<Writer> {
            self.inner.acquire(owner, lease).await
        }

        async fn renew(&self, writer: &Writer, lease: Duration) -> crate::error::Result<()> {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            let left = self.failures_left.load(Ordering::SeqCst);
            if left > 0 {
                if left != usize::MAX {
                    self.failures_left.store(left - 1, Ordering::SeqCst);
                }
                return Err(journal_error(self.message.clone()));
            }
            self.inner.renew(writer, lease).await
        }

        async fn release(&self, writer: &Writer) -> crate::error::Result<()> {
            self.inner.release(writer).await
        }

        async fn commit(
            &self,
            writer: &Writer,
            batch_id: &str,
            expected_seq: u64,
            events: &[JournalEvent],
        ) -> crate::error::Result<crate::journal::Head> {
            self.inner
                .commit(writer, batch_id, expected_seq, events)
                .await
        }

        async fn read_after(
            &self,
            after: u64,
            limit: usize,
        ) -> crate::error::Result<Vec<JournalEvent>> {
            self.inner.read_after(after, limit).await
        }
    }

    async fn journal() -> (Arc<dyn ThreadJournal>, Arc<dyn AtomicJournalStorage>) {
        let storage: Arc<dyn AtomicJournalStorage> = Arc::new(MemoryJournalStorage::new());
        let log: Arc<dyn ThreadJournal> =
            Arc::new(AtomicThreadJournal::new(Arc::clone(&storage), "s1"));
        (log, storage)
    }

    async fn seed(log: &dyn ThreadJournal, owner: &str, events: Vec<JournalEvent>) {
        let writer = log.acquire(owner, LEASE).await.unwrap();
        log.commit(&writer, "seed", 0, &events).await.unwrap();
        log.release(&writer).await.unwrap();
    }

    fn raw(
        seq: u64,
        kind: &str,
        run: Option<&str>,
        turn: Option<&str>,
        payload: &str,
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

    fn state_with(message: Msg) -> AgentState {
        crate::state::AgentState::builder()
            .session_id("s1")
            .add_message(message)
            .build()
    }

    async fn event_types(log: &dyn ThreadJournal) -> Vec<String> {
        let head = log.head().await.unwrap();
        log.scan(0, head.seq)
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.event_type)
            .collect()
    }

    #[tokio::test]
    async fn a_repeated_resume_step_writes_one_step() {
        // Java `resumeStep` opens a step per call; repeating it for the step already open must
        // not split the acting pass into two.
        let (log, _storage) = journal().await;
        let recorder = InvocationRecorder::open(Arc::clone(&log), Some("t1"))
            .await
            .unwrap();
        recorder.resume_step(2).unwrap();
        recorder.resume_step(2).unwrap();
        recorder.flush().await.unwrap();

        let events = {
            let head = log.head().await.unwrap();
            log.scan(0, head.seq).await.unwrap()
        };
        let resumed: Vec<&JournalEvent> = events
            .iter()
            .filter(|event| event.event_type == "step/resumed")
            .collect();
        assert_eq!(resumed.len(), 1, "one acting step, got {events:?}");
        assert_eq!(resumed[0].data().unwrap()["iteration"], 2);
        assert!(
            !events.iter().any(|event| event.event_type == "step/end"),
            "the repeated call must not close the open step: {events:?}"
        );
        recorder.close().await;
    }

    #[tokio::test]
    async fn a_resumed_acting_step_is_closed_by_the_next_reasoning_step() {
        let (log, _storage) = journal().await;
        let recorder = InvocationRecorder::open(Arc::clone(&log), Some("t1"))
            .await
            .unwrap();
        recorder.resume_step(2).unwrap();
        recorder.step(3).unwrap();
        recorder.flush().await.unwrap();

        let events = {
            let head = log.head().await.unwrap();
            log.scan(0, head.seq).await.unwrap()
        };
        let types: Vec<&str> = events
            .iter()
            .map(|event| event.event_type.as_str())
            .collect();
        assert_eq!(
            types,
            vec!["step/resumed", "step/end", "step/start"],
            "the acting step is continued into the reasoning step"
        );
        recorder.close().await;
    }

    #[test]
    fn outcome_maps_generate_reasons_like_java() {
        assert_eq!(outcome(GenerateReason::ModelStop), "completed");
        assert_eq!(outcome(GenerateReason::ToolCalls), "completed");
        assert_eq!(outcome(GenerateReason::ToolSuspended), "suspended");
        assert_eq!(outcome(GenerateReason::PermissionAsking), "suspended");
        assert_eq!(outcome(GenerateReason::Interrupted), "interrupted");
        assert_eq!(outcome(GenerateReason::MaxIterations), "failed");
        assert_eq!(outcome(GenerateReason::AllToolsDenied), "failed");
    }

    #[tokio::test]
    async fn start_records_baseline_run_and_input() {
        let (log, _storage) = journal().await;
        let recorder = InvocationRecorder::open(Arc::clone(&log), Some("t1"))
            .await
            .unwrap();
        let input = vec![Msg::user("hello")];
        let state = crate::state::AgentState::builder().session_id("s1").build();
        recorder.start(&input, &state).await.unwrap();

        let types = event_types(&*log).await;
        assert_eq!(
            types,
            vec![
                "migration/baseline",
                "run/start",
                "turn/start",
                "input/received"
            ]
        );
        assert!(recorder.durable_seq() >= 4);
        // The input message id is remembered so `capture_state` records it as applied.
        assert!(recorder.accepted_message_ids().is_empty());
        recorder.close().await;
    }

    /// `prepare_model` only reads the model name; streaming is never reached.
    struct NamedModel(&'static str);

    impl crate::model::Model for NamedModel {
        fn stream(
            &self,
            _messages: Vec<Msg>,
            _tools: Vec<crate::model::ToolSchema>,
            _options: crate::model::GenerateOptions,
        ) -> futures::stream::BoxStream<'_, crate::error::Result<crate::model::ChatResponse>>
        {
            unimplemented!("prepare_model never streams")
        }

        fn model_name(&self) -> &str {
            self.0
        }
    }

    #[tokio::test]
    async fn the_recording_policy_decides_whether_the_request_body_is_journalled() {
        for (policy, expected) in [
            (RecordingPolicy::default(), true),
            (RecordingPolicy::without_request_payloads(), false),
        ] {
            let (log, _storage) = journal().await;
            let recorder = InvocationRecorder::open_with_exporter_and_policy(
                Arc::clone(&log),
                Some("t1"),
                None,
                policy,
            )
            .await
            .unwrap();
            let state = crate::state::AgentState::builder().session_id("s1").build();
            let input = crate::middleware::ModelCallInput::new(
                vec![Msg::user("hello")],
                Vec::new(),
                crate::model::GenerateOptions::default(),
                Arc::new(NamedModel("m")),
            );
            recorder
                .prepare_model(&input, "c1", "chat", Some(&state))
                .await
                .unwrap();

            let types = event_types(&*log).await;
            assert_eq!(
                types.iter().any(|t| t == "request/prepared"),
                expected,
                "{types:?}"
            );
            assert!(
                types.iter().any(|t| t == "model/dispatch"),
                "the call stays discoverable without the payload: {types:?}"
            );
            recorder.close().await;
        }
    }

    #[tokio::test]
    async fn restoring_the_initial_state_releases_it() {
        // The journal hands the recorder one serialized state; the launcher restores it once
        // and the recorder must not keep it afterwards: it is a second copy of the whole
        // conversation alive for the rest of the turn.
        let (log, _storage) = journal().await;
        let state = crate::state::AgentState::builder()
            .session_id("s1")
            .add_message(Msg::user("hello"))
            .build();
        seed(
            &*log,
            "run-0",
            vec![raw(
                1,
                "state/checkpoint",
                Some("run-0"),
                Some("t0"),
                &serde_json::json!({
                    "stateJson": state.to_json().unwrap(),
                    "projectorVersion": 1,
                    "reason": "run_completed",
                })
                .to_string(),
            )],
        )
        .await;

        let recorder = InvocationRecorder::open(Arc::clone(&log), Some("t1"))
            .await
            .unwrap();
        assert!(
            recorder.initial().state_json.is_none(),
            "the projection never carries the serialized state"
        );
        let restored = recorder.restore_initial().unwrap().expect("restored");
        assert_eq!(restored.context.len(), 1);
        assert!(
            recorder.restore_initial().unwrap().is_none(),
            "restoring once must release the serialized copy"
        );
        recorder.close().await;
    }

    #[tokio::test]
    async fn a_turn_keeps_only_its_newest_checkpoint_payload() {
        let (log, storage) = journal().await;
        let recorder = InvocationRecorder::open(Arc::clone(&log), Some("t1"))
            .await
            .unwrap();
        let state = crate::state::AgentState::builder().session_id("s1").build();
        recorder.start(&[], &state).await.unwrap();

        let mut messages: Vec<Msg> = Vec::new();
        for index in 0..3 {
            // Small enough that only the checkpoint payload spills: the messages themselves stay
            // inline, so every reclaimed blob is a superseded state.
            messages.push(Msg::user(format!("{index}-{}", "x".repeat(40_000))));
            let mut builder = crate::state::AgentState::builder().session_id("s1");
            for message in &messages {
                builder = builder.add_message(message.clone());
            }
            // The reclaim behavior is what this test covers: force the interval so every
            // capture writes a full checkpoint, then assert the turn keeps the newest.
            recorder.state.lock().unwrap().bytes_since_checkpoint = CHECKPOINT_INTERVAL_BYTES;
            recorder
                .checkpoint_now(&builder.build(), "before_acting")
                .await
                .unwrap();
        }

        let blobs = storage.list_paths("s1/blobs").await.unwrap();
        assert_eq!(
            blobs.len(),
            1,
            "each checkpoint supersedes the previous one of the same turn"
        );
        let projection = crate::journal::JournalProjection::read(&*log)
            .await
            .unwrap();
        let restored = projection
            .state_json
            .expect("the newest checkpoint restores");
        assert!(restored.contains("2-"), "{restored}");
        recorder.close().await;
    }

    /// A prefix checkpoint omits the conversation and records a hash of that conversation.
    /// Recovery rebuilds the transcript from the `message/*` facts and must arrive at exactly
    /// the transcript the writer held — the digest rejects a rebuild of a different one.
    #[tokio::test]
    async fn a_prefix_checkpoint_rebuilds_the_conversation_from_the_facts() {
        let (log, _storage) = journal().await;
        let mut state = crate::state::AgentState::builder().session_id("s1").build();
        let first = Msg::user("first question");
        state.context_mut().push(first.clone());
        state.set_summary("round-1");
        let initial = serde_json::json!({
            "stateJson": state.to_json().unwrap(),
            "projectorVersion": 1,
            "reason": "run_started",
        })
        .to_string();

        let second = Msg::assistant("first answer");
        state.context_mut().push(second.clone());
        state.set_summary("round-2");
        let prefix = checkpoint_payload(&state, "run_completed", 0, false).unwrap();
        assert!(
            !prefix.contains("\"context\""),
            "a prefix checkpoint must not repeat the conversation: {prefix}"
        );

        seed(
            &*log,
            "run-0",
            vec![
                raw(1, "state/checkpoint", Some("run-0"), Some("t0"), &initial),
                raw(
                    2,
                    "message/assistant",
                    Some("run-0"),
                    Some("t0"),
                    &serde_json::json!({ "message": &second }).to_string(),
                ),
                raw(3, "state/checkpoint", Some("run-0"), Some("t0"), &prefix),
            ],
        )
        .await;

        let projection = crate::journal::JournalProjection::read(&*log)
            .await
            .unwrap();
        let restored = projection.restore().unwrap().expect("state");
        assert_eq!(restored.summary(), "round-2");
        let ids: Vec<&str> = restored
            .context()
            .iter()
            .map(|item| item.id.as_str())
            .collect();
        assert_eq!(ids, vec![first.id.as_str(), second.id.as_str()]);
    }

    /// A real session's state carries a populated `permission_context`, whose rule tables are
    /// `std::collections::HashMap`s. Their iteration order differs between two instances, so a
    /// digest over the whole state rejected a correct rebuild (the writer hashed its live map,
    /// the reader a freshly parsed one). The digest must cover only the conversation.
    #[tokio::test]
    async fn a_prefix_checkpoint_digest_survives_a_populated_permission_context() {
        use crate::permission::{
            PermissionBehavior, PermissionContextBuilder, PermissionMode, PermissionRule,
        };

        let (log, _storage) = journal().await;
        let state = crate::state::AgentState::builder()
            .session_id("s1")
            .permission_context(
                PermissionContextBuilder::default()
                    .mode(PermissionMode::AcceptEdits)
                    .add_allow_rule(
                        "todo_write",
                        PermissionRule::new(
                            "todo_write",
                            None,
                            PermissionBehavior::Allow,
                            "accept_edits-default",
                        ),
                    )
                    .add_allow_rule(
                        "edit_file",
                        PermissionRule::new(
                            "edit_file",
                            None,
                            PermissionBehavior::Allow,
                            "accept_edits-default",
                        ),
                    )
                    .add_allow_rule(
                        "compact_context",
                        PermissionRule::new(
                            "compact_context",
                            None,
                            PermissionBehavior::Allow,
                            "accept_edits-default",
                        ),
                    )
                    .add_allow_rule(
                        "write_file",
                        PermissionRule::new(
                            "write_file",
                            None,
                            PermissionBehavior::Allow,
                            "accept_edits-default",
                        ),
                    )
                    .build(),
            )
            .add_message(Msg::user("first question"))
            .add_message(Msg::assistant("first answer"))
            .build();
        let prefix = checkpoint_payload(&state, "run_completed", 0, false).unwrap();

        seed(
            &*log,
            "run-0",
            vec![
                raw(
                    1,
                    "message/user",
                    Some("run-0"),
                    Some("t0"),
                    &serde_json::json!({ "message": &state.context()[0] }).to_string(),
                ),
                raw(
                    2,
                    "message/assistant",
                    Some("run-0"),
                    Some("t0"),
                    &serde_json::json!({ "message": &state.context()[1] }).to_string(),
                ),
                raw(3, "state/checkpoint", Some("run-0"), Some("t0"), &prefix),
            ],
        )
        .await;

        let projection = crate::journal::JournalProjection::read(&*log)
            .await
            .expect("a populated permission context must not break the digest");
        let restored = projection.restore().unwrap().expect("state");
        assert_eq!(restored.context().len(), 2);
    }

    /// A middleware that offloads a call answers it with a placeholder of its own and only
    /// records that the outcome is deferred; the message such a fact names never enters the
    /// state's context. Folding it into the transcript handed the projection a message the
    /// state never held, so the next prefix checkpoint's digest rejected every resume of that
    /// session (`checkpoint state digest ... does not match the state rebuilt from the
    /// journal`). A deferred outcome settles the dispatch and nothing else.
    #[tokio::test]
    async fn a_deferred_tool_outcome_does_not_join_the_conversation() {
        let (log, _storage) = journal().await;
        let mut state = crate::state::AgentState::builder()
            .session_id("s1")
            .add_message(Msg::user("run the slow tool"))
            .build();
        state.context_mut().push(
            Msg::builder()
                .role(MsgRole::Assistant)
                .block(ContentBlock::ToolUse(crate::message::ToolUseBlock::new(
                    "c1",
                    "slow_tool",
                    crate::message::JsonMap::new(),
                )))
                .build(),
        );
        let recorder = InvocationRecorder::open(Arc::clone(&log), Some("t1"))
            .await
            .unwrap();
        recorder.start(&[], &state).await.unwrap();
        recorder
            .checkpoint_now(&state, "before_model")
            .await
            .unwrap();
        recorder
            .record("tool/dispatch", &serde_json::json!({ "toolCallId": "c1" }))
            .await
            .unwrap();
        let placeholder = Msg::builder()
            .role(MsgRole::Tool)
            .content(vec![ContentBlock::ToolResult(
                ToolResultBlock::new(
                    "c1",
                    "slow_tool",
                    vec![ContentBlock::Text(crate::message::TextBlock::new(
                        "running in the background",
                    ))],
                )
                .with_state(crate::message::ToolResultState::Suspended),
            )])
            .build();
        recorder
            .record(
                "tool/deferred",
                &serde_json::json!({ "message": placeholder }),
            )
            .await
            .unwrap();
        // A durable boundary writes a prefix frame: it names the conversation it left out.
        recorder
            .checkpoint_now(&state, "durable_boundary")
            .await
            .unwrap();
        recorder.close().await;

        let projection = crate::journal::JournalProjection::read(&*log)
            .await
            .expect("a deferred outcome must not change the conversation");
        assert!(
            projection.uncertain_tool_calls.is_empty(),
            "the deferral settles the dispatch: {:?}",
            projection.uncertain_tool_calls
        );
        let restored = projection.restore().unwrap().expect("state");
        assert_eq!(restored.context().len(), 2);
    }

    /// The next turn opens from a journal whose newest checkpoint is a prefix frame: the writer
    /// never stored the conversation inside it, so the opener has to rebuild it from the facts
    /// before it can resume.
    #[tokio::test]
    async fn a_second_turn_opens_from_a_prefix_checkpoint() {
        let (log, _storage) = journal().await;
        let mut state = crate::state::AgentState::builder().session_id("s1").build();
        let first = Msg::user("first question");
        state.context_mut().push(first.clone());
        let initial = serde_json::json!({
            "stateJson": state.to_json().unwrap(),
            "projectorVersion": 1,
            "reason": "run_started",
        })
        .to_string();
        let second = Msg::assistant("first answer");
        state.context_mut().push(second.clone());
        let prefix = checkpoint_payload(&state, "run_completed", 0, false).unwrap();

        seed(
            &*log,
            "run-0",
            vec![
                raw(1, "state/checkpoint", Some("run-0"), Some("t0"), &initial),
                raw(
                    2,
                    "message/assistant",
                    Some("run-0"),
                    Some("t0"),
                    &serde_json::json!({ "message": &second }).to_string(),
                ),
                raw(3, "state/checkpoint", Some("run-0"), Some("t0"), &prefix),
            ],
        )
        .await;

        let recorder = InvocationRecorder::open(Arc::clone(&log), Some("t1"))
            .await
            .expect("a prefix checkpoint must be readable by the next turn");
        let restored = recorder.restore_initial().unwrap().expect("state");
        let ids: Vec<&str> = restored
            .context()
            .iter()
            .map(|item| item.id.as_str())
            .collect();
        assert_eq!(ids, vec![first.id.as_str(), second.id.as_str()]);
        recorder.close().await;
    }

    /// A `turn/output` rewrites the message the turn ended with (same id, final text). The
    /// transcript view already folded it, so `recorded_messages` counted the rewritten message
    /// as journalled; the projection ignored the fact and kept the older text, so the next
    /// prefix checkpoint's `stateDigest` (computed over the live state) disagreed with the
    /// rebuild and every later resume failed with "checkpoint state digest ... does not match
    /// the state rebuilt from the journal".
    #[tokio::test]
    async fn a_turn_output_rewrite_is_folded_for_the_prefix_digest() {
        let (log, _storage) = journal().await;
        let first = Msg::user("question");
        let mut state = crate::state::AgentState::builder().session_id("s1").build();
        state.context_mut().push(first.clone());
        let initial = serde_json::json!({
            "stateJson": state.to_json().unwrap(),
            "projectorVersion": 1,
            "reason": "run_started",
        })
        .to_string();

        let answer = Msg::assistant("draft answer");
        state.context_mut().push(answer.clone());
        let mut final_answer = answer.clone();
        *final_answer.content_mut() = vec![ContentBlock::Text(crate::message::TextBlock::new(
            "final answer",
        ))];
        state.context_mut()[1] = final_answer.clone();

        let prefix = checkpoint_payload(&state, "run_completed", 0, false).unwrap();
        seed(
            &*log,
            "run-0",
            vec![
                raw(1, "state/checkpoint", Some("run-0"), Some("t0"), &initial),
                raw(
                    2,
                    "message/assistant",
                    Some("run-0"),
                    Some("t0"),
                    &serde_json::json!({ "message": &answer }).to_string(),
                ),
                raw(
                    3,
                    "turn/output",
                    Some("run-0"),
                    Some("t0"),
                    &serde_json::json!({ "message": &final_answer, "status": "completed" })
                        .to_string(),
                ),
                raw(4, "state/checkpoint", Some("run-0"), Some("t0"), &prefix),
            ],
        )
        .await;

        let recorder = InvocationRecorder::open(Arc::clone(&log), Some("t1"))
            .await
            .expect("a turn output rewrite must not break the prefix digest");
        let restored = recorder.restore_initial().unwrap().expect("state");
        assert_eq!(restored.context().len(), 2);
        assert_eq!(
            restored.context()[1].text_content(),
            "final answer",
            "the rewritten text is the conversation"
        );
        recorder.close().await;
    }

    #[tokio::test]
    async fn reusing_a_turn_marks_the_run_as_resumed() {
        let (log, _storage) = journal().await;
        seed(
            &*log,
            "run-0",
            vec![raw(1, "run/start", Some("run-0"), Some("t1"), "{}")],
        )
        .await;
        let recorder = InvocationRecorder::open(Arc::clone(&log), Some("t1"))
            .await
            .unwrap();
        let state = crate::state::AgentState::builder().session_id("s1").build();
        recorder.start(&[], &state).await.unwrap();
        let types = event_types(&*log).await;
        assert!(types.contains(&"turn/resumed".to_string()), "{types:?}");
        assert!(!types.contains(&"turn/start".to_string()));
        recorder.close().await;
    }

    #[tokio::test]
    async fn completed_turns_and_reused_runs_are_rejected() {
        let (log, _storage) = journal().await;
        seed(
            &*log,
            "run-0",
            vec![
                raw(1, "run/start", Some("run-0"), Some("t1"), "{}"),
                raw(2, "turn/completed", Some("run-0"), Some("t1"), "{}"),
            ],
        )
        .await;
        let err = InvocationRecorder::open(Arc::clone(&log), Some("t1"))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Turn already completed"), "{err}");

        let err = InvocationRecorder::open_with(Arc::clone(&log), Some("t2"), "run-0", None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Run ID already used"), "{err}");
    }

    #[tokio::test]
    async fn open_refuses_unreconciled_tool_outcomes() {
        let (log, _storage) = journal().await;
        let state = crate::state::AgentState::builder().session_id("s1").build();
        seed(
            &*log,
            "run-0",
            vec![
                raw(
                    1,
                    "state/checkpoint",
                    Some("run-0"),
                    Some("t1"),
                    &format!(
                        "{{\"stateJson\":{}}}",
                        serde_json::to_string(&state.to_json().unwrap()).unwrap()
                    ),
                ),
                raw(
                    2,
                    "tool/dispatch",
                    Some("run-0"),
                    Some("t1"),
                    "{\"toolCallId\":\"call-1\"}",
                ),
            ],
        )
        .await;
        let err = InvocationRecorder::open(Arc::clone(&log), Some("t2"))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("reconciliation required"), "{err}");
    }

    #[tokio::test]
    async fn a_checkpoint_payload_round_trips_every_character_class() {
        // The checkpoint embeds the state as an escaped JSON *string*. Escaping is now streamed
        // as the state is serialized, so the payload must still decode back to the exact same
        // state — this is the crash-recovery path.
        let (log, _storage) = journal().await;
        let recorder = InvocationRecorder::open(Arc::clone(&log), Some("t1"))
            .await
            .unwrap();
        let control = char::from_u32(1).unwrap();
        let tricky = format!(
            "quote \" backslash \\ newline \n tab \t cr \r control {control} unicode 中文 火箭 🚀 slash /"
        );
        let state = crate::state::AgentState::builder()
            .session_id("s1")
            .add_message(Msg::user(tricky))
            .build();
        recorder.capture_state(&state, "before_model").unwrap();
        recorder.flush().await.unwrap();

        let head = log.head().await.unwrap();
        let events = log.scan(0, head.seq).await.unwrap();
        let checkpoint = events
            .iter()
            .find(|e| e.event_type == "state/checkpoint")
            .expect("checkpoint recorded");
        let payload = checkpoint.data().unwrap();
        let state_json = payload["stateJson"]
            .as_str()
            .expect("stateJson must stay a string");
        assert_eq!(
            crate::state::AgentState::from_json_str(state_json).unwrap(),
            state
        );

        // The fold through the journal must reach the same state, escaped payload and all.
        let projection = JournalProjection::read(&*log).await.unwrap();
        assert_eq!(projection.restore().unwrap().expect("restored"), state);
        recorder.close().await;
    }

    #[tokio::test]
    async fn a_prefix_checkpoint_survives_a_message_rewritten_under_the_same_id() {
        // Regression: "already recorded" was decided by message id alone, so a reply rewritten
        // under the same id (a turn end stamps its generate reason) kept its stale fact. The
        // next prefix checkpoint then hashed the *live* conversation, which the journal could
        // no longer rebuild — every later open failed with
        // "checkpoint state digest ... does not match the state rebuilt from the journal".
        let (log, _storage) = journal().await;
        let recorder = InvocationRecorder::open(Arc::clone(&log), Some("t1"))
            .await
            .unwrap();
        let user = Msg::user("question");
        let reply = Msg::assistant("draft");
        let reply_id = reply.id.clone();
        let mut state = crate::state::AgentState::builder()
            .session_id("s1")
            .add_message(user.clone())
            .add_message(reply)
            .build();
        recorder.capture_state(&state, "run_completed").unwrap();
        recorder.flush().await.unwrap();

        // Same id, new content: exactly what a turn end does to the final reply.
        let mut rewritten = Msg::assistant("final");
        rewritten.id = reply_id;
        state.context = vec![user, rewritten].into();
        recorder.capture_state(&state, "run_completed").unwrap();
        recorder.flush().await.unwrap();

        let types = event_types(&*log).await;
        assert_eq!(
            types.iter().filter(|t| *t == "message/assistant").count(),
            1,
            "a rewritten message keeps its one append fact: {types:?}"
        );
        assert_eq!(
            types
                .iter()
                .filter(|t| *t == "x.rust.message.updated")
                .count(),
            1,
            "a rewritten message is recorded as an update: {types:?}"
        );

        let projection = JournalProjection::read(&*log)
            .await
            .expect("a rewritten message must not break the checkpoint digest");
        let restored = projection.restore().unwrap().expect("state");
        assert_eq!(
            restored.context().last().map(Msg::text_content).as_deref(),
            Some("final")
        );
        recorder.close().await;
    }

    /// The reader folds journal facts by id, so a context holding the same message id twice can
    /// never be rebuilt — and a checkpoint of it would carry a digest no reader can verify,
    /// poisoning every later read of the thread. Capture refuses it before writing anything.
    #[tokio::test]
    async fn a_context_with_a_duplicate_message_id_is_refused_before_anything_is_written() {
        let (log, _storage) = journal().await;
        let recorder = InvocationRecorder::open(Arc::clone(&log), Some("t1"))
            .await
            .unwrap();
        let input = Msg::user("question");
        let state = crate::state::AgentState::builder()
            .session_id("s1")
            .context(vec![input.clone(), input])
            .build();
        let error = recorder
            .capture_state(&state, "durable_boundary")
            .unwrap_err();
        assert!(
            error.to_string().contains("duplicate message id"),
            "unexpected error: {error}"
        );
        recorder.flush().await.unwrap();
        assert!(
            event_types(&*log).await.is_empty(),
            "a refused capture must not write a fact"
        );
        recorder.close().await;
    }

    /// Rewriting a committed tool result (eviction replaces its output with a placeholder) is a
    /// presentation update, not a new outcome.
    ///
    /// Regression: re-emitting it as `tool/result` made the durable bridge derive a second
    /// outcome for the same execution, which a settled turn rejected with
    /// `CONFLICT: Frozen result changed`; in a later turn the same message named an execution
    /// that turn never dispatched, `NOT_FOUND: Execution does not exist`.
    #[tokio::test]
    async fn a_rewritten_tool_result_is_an_update_never_a_second_outcome() {
        let (log, _storage) = journal().await;
        let recorder = InvocationRecorder::open(Arc::clone(&log), Some("t1"))
            .await
            .unwrap();
        let user = Msg::user("run it");
        let reply = Msg::assistant("running");
        let result = crate::message::ToolResultBlock::new(
            "call-1",
            "shell",
            vec![ContentBlock::Text(crate::message::TextBlock::new("ok"))],
        );
        let tool_message = Msg::builder()
            .role(MsgRole::Tool)
            .content(vec![ContentBlock::ToolResult(result)])
            .build();
        let mut state = crate::state::AgentState::builder()
            .session_id("s1")
            .add_message(user)
            .add_message(reply)
            .add_message(tool_message)
            .build();
        recorder.capture_state(&state, "before_model").unwrap();
        recorder.flush().await.unwrap();

        // Eviction: same message id and call id, placeholder output and metadata.
        let context = state.context_mut();
        if let ContentBlock::ToolResult(result) = &mut context[2].content_mut()[0] {
            result.output = vec![ContentBlock::Text(crate::message::TextBlock::new(
                "[evicted]",
            ))];
            result.metadata.insert(
                "agentscope.tool_result_evicted".to_string(),
                serde_json::json!(true),
            );
        }
        recorder.capture_state(&state, "before_model").unwrap();
        recorder.flush().await.unwrap();
        // The next boundary writes a prefix frame whose digest must match the exercise above.
        recorder.capture_state(&state, "durable_boundary").unwrap();
        recorder.flush().await.unwrap();

        let types = event_types(&*log).await;
        assert_eq!(
            types.iter().filter(|t| *t == "tool/result").count(),
            1,
            "the eviction must not emit a second tool result fact: {types:?}"
        );
        assert_eq!(
            types
                .iter()
                .filter(|t| *t == "x.rust.message.updated")
                .count(),
            1,
            "the eviction is recorded as a message update: {types:?}"
        );

        let projection = JournalProjection::read(&*log)
            .await
            .expect("the rewritten result must not break the checkpoint digest");
        let restored = projection.restore().unwrap().expect("state");
        let restored_result = restored
            .context()
            .iter()
            .flat_map(Msg::tool_result_blocks)
            .next()
            .expect("tool result");
        assert_eq!(
            restored_result.text_content(),
            "[evicted]",
            "the live conversation is rebuilt with the rewritten content"
        );
        recorder.close().await;
    }

    /// A prefix frame names the conversation it was written from, not the one the journal holds
    /// at head. Facts appended after the frame (`message/*` of the next turn) must not be folded
    /// into the rebuild the frame's digest checks against, or any resume taken before the next
    /// checkpoint fails with "checkpoint state digest ... does not match the state rebuilt from
    /// the journal".
    #[tokio::test]
    async fn a_prefix_checkpoint_is_not_judged_against_later_facts() {
        let (log, _storage) = journal().await;
        let recorder = InvocationRecorder::open(Arc::clone(&log), Some("t1"))
            .await
            .unwrap();
        let mut state = crate::state::AgentState::builder()
            .session_id("s1")
            .add_message(Msg::user("question"))
            .build();
        recorder.capture_state(&state, "run_started").unwrap();
        recorder.flush().await.unwrap();
        // A turn boundary writes a prefix frame: it leaves the conversation to the facts above
        // and records the hash of the conversation it did carry.
        recorder.capture_state(&state, "durable_boundary").unwrap();
        recorder.flush().await.unwrap();
        // The next turn appends its first message before writing a checkpoint of its own, so the
        // newest frame is still the prefix one.
        state.context_mut().push(Msg::assistant("answer"));
        recorder.capture_state(&state, "before_model").unwrap();
        recorder.flush().await.unwrap();

        let projection = JournalProjection::read(&*log)
            .await
            .expect("facts committed after a prefix frame must not invalidate it");
        let restored = projection.restore().unwrap().expect("state");
        assert_eq!(restored.context().len(), 2);
        assert_eq!(
            restored.context().last().map(Msg::text_content).as_deref(),
            Some("answer")
        );
        recorder.close().await;
    }

    #[tokio::test]
    async fn stats_are_recorded_once_per_message() {
        let (log, _storage) = journal().await;
        let recorder = InvocationRecorder::open(Arc::clone(&log), Some("t1"))
            .await
            .unwrap();
        let user = Msg::user("hello");
        let state = state_with(user.clone());

        recorder.capture_state(&state, "before_model").unwrap();
        recorder.flush().await.unwrap();
        // A second capture at the same revision is a no-op.
        recorder.capture_state(&state, "before_model").unwrap();
        recorder.flush().await.unwrap();

        let types = event_types(&*log).await;
        assert_eq!(
            types.iter().filter(|t| *t == "message/user").count(),
            1,
            "{types:?}"
        );
        assert_eq!(
            types.iter().filter(|t| *t == "state/checkpoint").count(),
            1,
            "{types:?}"
        );
        recorder.close().await;
    }

    #[tokio::test]
    async fn a_shrinking_history_records_context_replacement() {
        let (log, _storage) = journal().await;
        let recorder = InvocationRecorder::open(Arc::clone(&log), Some("t1"))
            .await
            .unwrap();
        let first = Msg::user("first");
        let second = Msg::assistant("second");
        let mut state = crate::state::AgentState::builder()
            .session_id("s1")
            .add_message(first.clone())
            .add_message(second)
            .build();
        recorder.capture_state(&state, "grow").unwrap();
        recorder.flush().await.unwrap();

        // Compaction drops the assistant message; the prefix shrinks.
        state.context = vec![first].into();
        recorder.capture_state(&state, "compaction").unwrap();
        recorder.flush().await.unwrap();

        let head = log.head().await.unwrap();
        let events = log.scan(0, head.seq).await.unwrap();
        let replaced = events
            .iter()
            .find(|e| e.event_type == "context/replaced")
            .expect("context/replaced recorded");
        let data = replaced.data().unwrap();
        assert_eq!(data["reason"], "compaction");
        assert!(data["previousAsOfSeq"].as_u64().unwrap() >= 1);
        recorder.close().await;
    }

    #[tokio::test]
    async fn finish_writes_terminal_facts_and_releases_the_lease() {
        let (log, _storage) = journal().await;
        let recorder = InvocationRecorder::open(Arc::clone(&log), Some("t1"))
            .await
            .unwrap();
        let state = state_with(Msg::user("hello"));
        recorder.start(&[], &state).await.unwrap();
        recorder.step(0).unwrap();
        recorder.result(Some(&Msg::assistant("done"))).unwrap();
        recorder.finish(&state, "completed").await.unwrap();

        let types = event_types(&*log).await;
        assert!(types.contains(&"step/end".to_string()), "{types:?}");
        assert!(types.contains(&"turn/output".to_string()), "{types:?}");
        assert!(types.contains(&"turn/completed".to_string()), "{types:?}");
        assert_eq!(types.last().map(String::as_str), Some("run/end"));

        // The writer lease is released, so a new run can take it.
        let next = log.acquire("run-next", LEASE).await.unwrap();
        log.release(&next).await.unwrap();
    }

    #[tokio::test]
    async fn a_cancelled_finish_keeps_a_completed_tool_result_beside_an_unknown_sibling() {
        // A parallel batch publishes `action/end` before its result reaches the canonical
        // context, so the checkpoint taken at cancellation would carry an assistant `tool_use`
        // with no result and a resume would re-execute the tool that already succeeded.
        let (log, _storage) = journal().await;
        let recorder = InvocationRecorder::open(Arc::clone(&log), Some("t1"))
            .await
            .unwrap();
        let mut state = state_with(
            Msg::builder()
                .role(MsgRole::Assistant)
                .content(vec![
                    ContentBlock::ToolUse(crate::message::ToolUseBlock::new(
                        "fast",
                        "fast",
                        Default::default(),
                    )),
                    ContentBlock::ToolUse(crate::message::ToolUseBlock::new(
                        "slow",
                        "slow",
                        Default::default(),
                    )),
                ])
                .build(),
        );
        recorder.capture_state(&state, "before_tool").unwrap();
        recorder.flush().await.unwrap();

        let result = ToolResultBlock::new(
            "fast",
            "fast",
            vec![ContentBlock::Text(crate::message::TextBlock::new(
                "committed-receipt",
            ))],
        );
        recorder
            .append(
                "action/end",
                &serde_json::json!({
                    "toolCallId": "fast",
                    "result": serde_json::to_value(&result).unwrap(),
                }),
            )
            .unwrap();
        // A later checkpoint still does not contain the batch-local result.
        state.summary = "after dispatch".into();
        recorder.capture_state(&state, "before_tool").unwrap();
        // The sibling was only dispatched: its outcome stays unknown.
        recorder
            .append(
                "tool/dispatch",
                &serde_json::json!({ "toolCallId": "slow" }),
            )
            .unwrap();
        recorder.flush().await.unwrap();
        let live = state.to_json().unwrap();

        recorder.finish(&state, "cancelled").await.unwrap();

        assert_eq!(
            state.to_json().unwrap(),
            live,
            "only the snapshot is supplemented"
        );
        let projection = JournalProjection::read(&*log).await.unwrap();
        assert_eq!(
            projection
                .uncertain_tool_calls
                .iter()
                .cloned()
                .collect::<Vec<_>>(),
            vec!["slow".to_string()]
        );
        let restored = projection.restore().unwrap().unwrap();
        let recovered: Vec<&ToolResultBlock> = restored
            .context
            .iter()
            .flat_map(|m| m.tool_result_blocks())
            .collect();
        assert_eq!(recovered.len(), 1, "{:?}", restored.context);
        assert_eq!(recovered[0].id.as_deref(), Some("fast"));
        assert!(serde_json::to_string(&recovered[0])
            .unwrap()
            .contains("committed-receipt"));
    }

    #[tokio::test]
    async fn interruption_finishes_the_turn_as_interrupted() {
        let (log, _storage) = journal().await;
        let recorder = InvocationRecorder::open(Arc::clone(&log), Some("t1"))
            .await
            .unwrap();
        let state = state_with(Msg::user("hello"));
        recorder.finish(&state, "interrupted").await.unwrap();
        let types = event_types(&*log).await;
        assert!(types.contains(&"turn/interrupted".to_string()), "{types:?}");
    }

    #[tokio::test]
    async fn a_failed_commit_is_sticky_and_never_reports_success() {
        let storage = Arc::new(FailingStorage::new());
        let log: Arc<dyn ThreadJournal> = Arc::new(AtomicThreadJournal::new(
            Arc::clone(&storage) as Arc<dyn AtomicJournalStorage>,
            "s1",
        ));
        let recorder = InvocationRecorder::open(Arc::clone(&log), Some("t1"))
            .await
            .unwrap();
        storage.fail_commits.store(true, Ordering::SeqCst);

        let err = recorder
            .record("run/start", &serde_json::json!({}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Failed to commit"), "{err}");

        // The pending buffer is retained and every later write reports the failure.
        let err = recorder
            .append("turn/start", &serde_json::json!({}))
            .unwrap_err();
        assert!(err.to_string().contains("persistence failed"), "{err}");
        recorder.close().await;
    }

    /// P1-15: a batch whose prefix moved under it is re-based, not failed.
    #[tokio::test]
    async fn a_batch_is_rebased_when_the_committed_prefix_moved() {
        let (log, _storage) = journal().await;
        let recorder = InvocationRecorder::open(Arc::clone(&log), Some("t1"))
            .await
            .unwrap();
        recorder
            .record("run/start", &serde_json::json!({}))
            .await
            .unwrap();
        let before = log.head().await.unwrap();

        // A commit that landed but whose acknowledgement never reached the recorder (the flush
        // future was dropped mid-commit): the head moves on while the recorder still believes
        // the old prefix is durable.
        let lost = raw(
            before.seq + 1,
            "presentation/hint",
            Some("run-1"),
            None,
            "{}",
        );
        log.commit(&recorder.writer, "lost-ack", before.seq, &[lost])
            .await
            .unwrap();
        assert_eq!(recorder.durable_seq(), before.seq);

        recorder
            .record("turn/start", &serde_json::json!({}))
            .await
            .expect("a batch whose prefix moved must be re-based, not failed");

        let head = log.head().await.unwrap();
        assert_eq!(head.seq, before.seq + 2);
        assert_eq!(recorder.durable_seq(), head.seq);
        // The chain stays contiguous: every sequence number is committed exactly once.
        let events = log.scan(0, head.seq).await.unwrap();
        assert_eq!(events.len() as u64, head.seq);
        assert_eq!(events.last().unwrap().event_type, "turn/start");
        recorder.close().await;
    }

    #[tokio::test]
    async fn a_transient_commit_failure_is_retried_and_does_not_poison_the_recorder() {
        struct FlakyStorage {
            inner: MemoryJournalStorage,
            failures_left: std::sync::atomic::AtomicUsize,
        }

        #[async_trait]
        impl AtomicJournalStorage for FlakyStorage {
            async fn read(&self, path: &str) -> crate::error::Result<Option<StorageValue>> {
                self.inner.read(path).await
            }

            async fn compare_and_set(
                &self,
                path: &str,
                expected_version: u64,
                bytes: &[u8],
            ) -> crate::error::Result<bool> {
                if path.contains("/commits/")
                    && self
                        .failures_left
                        .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
                            remaining.checked_sub(1)
                        })
                        .is_ok()
                {
                    return Err(crate::error::Error::Other(
                        "temporary storage outage".into(),
                    ));
                }
                self.inner
                    .compare_and_set(path, expected_version, bytes)
                    .await
            }
        }

        let storage = Arc::new(FlakyStorage {
            inner: MemoryJournalStorage::new(),
            failures_left: std::sync::atomic::AtomicUsize::new(1),
        });
        let log: Arc<dyn ThreadJournal> = Arc::new(AtomicThreadJournal::new(
            Arc::clone(&storage) as Arc<dyn AtomicJournalStorage>,
            "s1",
        ));
        let recorder = InvocationRecorder::open(Arc::clone(&log), Some("t1"))
            .await
            .unwrap();

        recorder
            .record("run/start", &serde_json::json!({}))
            .await
            .expect("a transient commit failure must be retried");

        // The recorder stays usable: no sticky failure, and the next fact lands too.
        recorder
            .record("turn/start", &serde_json::json!({}))
            .await
            .expect("the recorder must remain usable after a retry");
        assert_eq!(log.head().await.unwrap().seq, 2);
        recorder.close().await;
    }

    #[tokio::test]
    async fn an_expired_lease_can_be_renewed_by_the_same_owner() {
        // Regression for suspend/clock-jump/replay-longer-than-lease: the same owner/epoch
        // must be able to reclaim its own lease instead of being treated as fenced.
        let (log, _storage) = journal().await;
        let lease = Duration::from_millis(100);
        let writer = log.acquire("run-1", lease).await.unwrap();
        tokio::time::sleep(lease * 3).await;
        log.renew(&writer, lease)
            .await
            .expect("the owner must be able to renew after its lease expired");
        log.commit(
            &writer,
            "batch",
            0,
            &[JournalEvent::new(
                "e1",
                1,
                0,
                "run/start",
                Some("run-1".into()),
                None,
                true,
                "{}".to_string(),
            )
            .unwrap()],
        )
        .await
        .expect("the owner must be able to commit after renewing");
        log.release(&writer).await.unwrap();
    }

    #[tokio::test]
    async fn an_event_appended_during_a_flush_is_not_dropped() {
        // Regression for clone-then-clear: the old flush cleared whatever was pending when the
        // commit returned, so an event appended while storage was awaiting was silently lost
        // (its sequence number was also reused by the next append).
        struct GatedStorage {
            inner: MemoryJournalStorage,
            /// Whether the next commit write should pause inside storage.
            gate_next_commit: AtomicBool,
            entered: tokio::sync::Notify,
            release: tokio::sync::Notify,
        }

        #[async_trait]
        impl AtomicJournalStorage for GatedStorage {
            async fn read(&self, path: &str) -> crate::error::Result<Option<StorageValue>> {
                self.inner.read(path).await
            }

            async fn compare_and_set(
                &self,
                path: &str,
                expected_version: u64,
                bytes: &[u8],
            ) -> crate::error::Result<bool> {
                if path.contains("/commits/") && self.gate_next_commit.swap(false, Ordering::SeqCst)
                {
                    self.entered.notify_one();
                    self.release.notified().await;
                }
                self.inner
                    .compare_and_set(path, expected_version, bytes)
                    .await
            }
        }

        let storage = Arc::new(GatedStorage {
            inner: MemoryJournalStorage::new(),
            gate_next_commit: AtomicBool::new(true),
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        });
        let log: Arc<dyn ThreadJournal> = Arc::new(AtomicThreadJournal::new(
            Arc::clone(&storage) as Arc<dyn AtomicJournalStorage>,
            "s1",
        ));
        let recorder = Arc::new(
            InvocationRecorder::open(Arc::clone(&log), Some("t1"))
                .await
                .unwrap(),
        );
        recorder
            .append("run/start", &serde_json::json!({}))
            .unwrap();

        let flushing = tokio::spawn({
            let recorder = Arc::clone(&recorder);
            async move { recorder.flush().await }
        });
        // Wait until the first batch is inside storage, then append a second fact.
        storage.entered.notified().await;
        let appended = recorder
            .append("turn/start", &serde_json::json!({}))
            .expect("appending while a commit is in flight must succeed");
        assert_eq!(
            appended, 2,
            "the in-flight batch must keep its reserved slot"
        );
        storage.release.notify_one();
        flushing.await.unwrap().unwrap();

        // The second fact was not part of the acknowledged batch: the next flush publishes it.
        recorder.flush().await.unwrap();

        let head = log.head().await.unwrap();
        assert_eq!(head.seq, 2, "both facts must be durable");
        let events = log.scan(0, head.seq).await.unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].seq, 1);
        assert_eq!(events[1].seq, 2);
        recorder.close().await;
    }

    #[tokio::test]
    async fn a_lease_held_by_writer_a_still_fences_writer_b() {
        let (log, _storage) = journal().await;
        let writer = log
            .acquire("run-1", Duration::from_millis(100))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        // A new owner can take over an expired lease; after that the old writer is fenced.
        let next = log.acquire("run-2", Duration::from_secs(30)).await.unwrap();
        let err = log
            .commit(
                &writer,
                "b1",
                0,
                &[JournalEvent::new(
                    "e1",
                    1,
                    0,
                    "run/start",
                    Some("run-1".into()),
                    None,
                    true,
                    "{}".to_string(),
                )
                .unwrap()],
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("fenced"), "{err}");
        log.release(&next).await.unwrap();
    }

    #[tokio::test]
    async fn closing_twice_is_idempotent() {
        let (log, _storage) = journal().await;
        let recorder = InvocationRecorder::open(Arc::clone(&log), Some("t1"))
            .await
            .unwrap();
        recorder.close().await;
        recorder.close().await;
    }

    #[tokio::test]
    async fn a_silent_run_keeps_its_writer_lease() {
        // Regression: the lease used to be renewed only by `flush()`. A run that stayed silent
        // past the lease (one long model stream, one slow tool) lost ownership, so the tool's
        // `action/end` fact failed with "Session writer ownership expired or fenced" — fatal,
        // because the tool had already run and must not be replayed.
        let (log, _storage) = journal().await;
        let lease = Duration::from_millis(200);
        let recorder =
            InvocationRecorder::open_with_lease(Arc::clone(&log), Some("t1"), "run-1", None, lease)
                .await
                .unwrap();

        // No flush for several lease lifetimes.
        tokio::time::sleep(lease * 3).await;

        // The next acknowledged fact still succeeds because the heartbeat kept the lease alive.
        recorder
            .record("run/start", &serde_json::json!({}))
            .await
            .unwrap();
        assert_eq!(log.head().await.unwrap().owner.as_deref(), Some("run-1"));
        recorder.close().await;
    }

    #[tokio::test]
    async fn a_closed_recorder_stops_renewing_the_lease() {
        // A heartbeat tick that lands after `close()` would reclaim the lease and leave the
        // session owned by a recorder nobody will ever close again.
        let (log, _storage) = journal().await;
        let lease = Duration::from_millis(200);
        let recorder =
            InvocationRecorder::open_with_lease(Arc::clone(&log), Some("t1"), "run-1", None, lease)
                .await
                .unwrap();
        recorder.close().await;

        tokio::time::sleep(lease * 3).await;

        let head = log.head().await.unwrap();
        assert_eq!(head.owner, None, "released lease must not be reclaimed");
        // Another run can take the session, which is what a closed recorder promises.
        let next = log.acquire("run-2", lease).await.unwrap();
        log.release(&next).await.unwrap();
    }

    #[tokio::test]
    async fn a_transient_renewal_failure_does_not_cost_the_lease() {
        // A renewal answered by a *busy* store is not a lost lease. The heartbeat must retry it
        // and keep the writer owned; treating it as fatal ends a healthy run with "session
        // commit failed permanently" over a single storage hiccup.
        let (log, _storage) = journal().await;
        let flaky = Arc::new(FlakyRenewals {
            inner: Arc::clone(&log),
            failures_left: AtomicUsize::new(2),
            attempts: AtomicUsize::new(0),
            message: "Session storage is busy (i/o timeout)".to_string(),
        });
        let lease = Duration::from_millis(200);
        let recorder = InvocationRecorder::open_with_lease(
            Arc::clone(&flaky) as Arc<dyn ThreadJournal>,
            Some("t1"),
            "run-1",
            None,
            lease,
        )
        .await
        .unwrap();

        // Four lease lifetimes of renewals: the first two fail, the rest go through.
        tokio::time::sleep(lease * 4).await;
        let attempts = flaky.attempts.load(Ordering::SeqCst);
        assert!(
            attempts > 2,
            "the heartbeat gave up instead of retrying a transient failure: {attempts} attempt(s)"
        );
        assert_eq!(log.head().await.unwrap().owner.as_deref(), Some("run-1"));

        // The proof that it still owns the session: a fact recorded now commits.
        recorder
            .append("step/start", &serde_json::json!({}))
            .unwrap();
        recorder.flush().await.unwrap();
        assert_eq!(log.head().await.unwrap().seq, 1);
        recorder.close().await;
    }

    #[tokio::test]
    async fn a_fenced_renewal_stops_the_heartbeat_instead_of_retrying_forever() {
        // The other half of the same rule: a journal that answers FENCED really has handed the
        // writer slot away. Retrying would fight the new owner, so the heartbeat must stop.
        let (log, _storage) = journal().await;
        let flaky = Arc::new(FlakyRenewals {
            inner: Arc::clone(&log),
            failures_left: AtomicUsize::new(usize::MAX),
            attempts: AtomicUsize::new(0),
            message: "journal: FENCED: Execution ownership expired or changed".to_string(),
        });
        let lease = Duration::from_millis(200);
        let recorder = InvocationRecorder::open_with_lease(
            Arc::clone(&flaky) as Arc<dyn ThreadJournal>,
            Some("t1"),
            "run-1",
            None,
            lease,
        )
        .await
        .unwrap();

        tokio::time::sleep(lease * 2).await;
        let after_first = flaky.attempts.load(Ordering::SeqCst);
        assert_eq!(
            after_first, 1,
            "a fenced renewal must not be retried: {after_first} attempt(s)"
        );
        tokio::time::sleep(lease * 2).await;
        assert_eq!(
            flaky.attempts.load(Ordering::SeqCst),
            after_first,
            "the heartbeat kept polling a journal that already fenced it"
        );
        recorder.close().await;
    }

    #[tokio::test]
    async fn a_long_run_publishes_a_snapshot_and_reports_it() {
        // Without a snapshot, every cold start replays the whole chain. The recorder publishes
        // one on its own once enough facts are committed, and reports where it landed.
        let (log, _storage) = journal().await;
        let recorder = InvocationRecorder::open(Arc::clone(&log), Some("t1"))
            .await
            .unwrap();
        assert_eq!(recorder.metrics().snapshot_seq, 0);

        for index in 0..SNAPSHOT_EVERY_EVENTS {
            recorder
                .append("step/start", &serde_json::json!({ "iteration": index }))
                .unwrap();
        }
        recorder.flush().await.unwrap();

        let metrics = recorder.metrics();
        assert_eq!(metrics.durable_seq, SNAPSHOT_EVERY_EVENTS);
        assert_eq!(metrics.snapshot_seq, SNAPSHOT_EVERY_EVENTS);
        assert!(metrics.snapshot_age_ms.is_some());

        let snapshot = log
            .snapshot()
            .await
            .unwrap()
            .expect("a snapshot is published");
        assert_eq!(snapshot.as_of_seq, SNAPSHOT_EVERY_EVENTS);
        assert!(snapshot.turns.turns.is_empty());
        recorder.close().await;
    }

    #[tokio::test]
    async fn a_snapshot_keeps_the_duplicate_run_guard_working() {
        // The replay starts at the snapshot, so a reused run id from before it is only visible
        // in the snapshot's own record.
        let (log, _storage) = journal().await;
        let writer = log.acquire("run-1", LEASE).await.unwrap();
        let events: Vec<JournalEvent> = (1..=2)
            .map(|seq| raw(seq, "run/start", Some("run-1"), Some("t1"), "{}"))
            .collect();
        log.commit(&writer, "seed", 0, &events).await.unwrap();
        log.publish_snapshot(&writer, JournalRetention::OFF)
            .await
            .unwrap();
        // The recorder has to take the lease, so the seeding writer releases it first.
        log.release(&writer).await.unwrap();

        let err =
            InvocationRecorder::open_with_lease(Arc::clone(&log), Some("t1"), "run-1", None, LEASE)
                .await
                .err()
                .expect("a reused run id must still be rejected");
        assert!(err.to_string().contains("Run ID already used"), "{err}");
    }

    #[tokio::test]
    async fn metrics_report_replay_pending_and_heartbeat_age() {
        // A stalled session used to be invisible until it failed: nothing exposed whether the
        // lease heartbeat was still ticking, how much the cold start had to replay, or how
        // much was buffered.
        let (log, _storage) = journal().await;
        seed(
            &*log,
            "seed",
            vec![raw(1, "run/start", Some("run-0"), Some("t0"), "{}")],
        )
        .await;
        let recorder = InvocationRecorder::open(Arc::clone(&log), Some("t1"))
            .await
            .unwrap();

        let metrics = recorder.metrics();
        assert_eq!(metrics.durable_seq, 1);
        assert_eq!(metrics.pending_events, 0);
        assert_eq!(metrics.lease_ms, LEASE.as_millis() as u64);
        assert!(
            metrics.heartbeat_age_ms.is_some(),
            "a recorder opened inside a runtime must report a live heartbeat"
        );

        recorder
            .append("turn/start", &serde_json::json!({}))
            .unwrap();
        let buffered = recorder.metrics();
        assert_eq!(buffered.pending_events, 1);
        assert!(buffered.pending_bytes > 0);
        recorder.close().await;
    }

    #[tokio::test]
    async fn an_open_that_fails_to_read_the_head_releases_the_writer() {
        // Regression: `open` acquired the writer and then returned the `head()` error without
        // releasing it, so the session stayed owned by a run that never existed for a whole
        // lease — every following turn waited for it.
        let storage = Arc::new(HeadFailingStorage {
            inner: MemoryJournalStorage::new(),
            // `acquire` reads the head once; the recorder's own head read then fails.
            head_reads_left: AtomicUsize::new(1),
        });
        let log: Arc<dyn ThreadJournal> = Arc::new(AtomicThreadJournal::new(
            Arc::clone(&storage) as Arc<dyn AtomicJournalStorage>,
            "s1",
        ));

        let error = InvocationRecorder::open(Arc::clone(&log), Some("t1"))
            .await
            .expect_err("the failing head read must fail the open");
        assert!(error.to_string().contains("head read failed"), "{error}");

        // The lease is free again: another run takes the session without waiting for expiry.
        let next = log.acquire("run-2", LEASE).await.unwrap();
        log.release(&next).await.unwrap();
    }

    #[tokio::test]
    async fn an_open_dropped_mid_replay_releases_the_writer() {
        // Regression: an open future dropped (a cancelled run, an aborted task) after
        // `acquire()` and before the recorder exists left the lease to expire on its own, so
        // the next turn waited for the whole lease. The guard must release it on drop.
        let storage = Arc::new(HeadGatedStorage {
            inner: MemoryJournalStorage::new(),
            // `acquire` reads the head once; the recorder's own head read then parks.
            head_reads_left: AtomicUsize::new(1),
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        });
        let log: Arc<dyn ThreadJournal> = Arc::new(AtomicThreadJournal::new(
            Arc::clone(&storage) as Arc<dyn AtomicJournalStorage>,
            "s1",
        ));

        let opening = tokio::spawn(InvocationRecorder::open(Arc::clone(&log), Some("t1")));
        storage.entered.notified().await;
        // The lease is held by the parked open: another run cannot take the session.
        let held = log.acquire("run-0", LEASE).await;
        assert!(held.is_err(), "the parked open still owns the lease");

        opening.abort();
        assert!(opening.await.unwrap_err().is_cancelled());

        // The guard hands the release to the runtime; wait for it to land.
        let mut released = false;
        for _ in 0..100 {
            tokio::task::yield_now().await;
            let head = log.head().await.unwrap();
            if head.owner.is_none() && head.lease_until == 0 {
                released = true;
                break;
            }
        }
        assert!(released, "the dropped open must have released the lease");
        let next = log
            .acquire("run-2", LEASE)
            .await
            .expect("the lease is free again without waiting for expiry");
        log.release(&next).await.unwrap();
    }

    #[tokio::test]
    async fn recorder_is_reachable_through_the_runtime_context() {
        let (log, _storage) = journal().await;
        let recorder = Arc::new(
            InvocationRecorder::open(Arc::clone(&log), Some("t1"))
                .await
                .unwrap(),
        );
        let context = crate::agent::RuntimeContext::new()
            .with_extension_arc(RECORDER_CONTEXT_KEY, Arc::clone(&recorder));
        let found = InvocationRecorder::from_context(&context).expect("recorder attached");
        assert_eq!(found.turn_id(), "t1");
        assert!(InvocationRecorder::from_context(&crate::agent::RuntimeContext::new()).is_none());
        recorder.close().await;
    }

    #[tokio::test]
    async fn observe_records_interaction_requests_and_resolutions() {
        let (log, _storage) = journal().await;
        let recorder = InvocationRecorder::open(Arc::clone(&log), Some("t1"))
            .await
            .unwrap();
        let call = crate::message::ToolUseBlock::new("call-1", "create_order", Default::default());
        let mut data = crate::event::EventData::default();
        data.fields
            .insert("toolCalls".into(), serde_json::json!([call]));
        recorder
            .observe(&crate::event::AgentEvent::RequireExternalExecution(data))
            .unwrap();
        recorder.flush().await.unwrap();

        let pending = super::super::pending_interactions(&*log).await.unwrap();
        assert_eq!(pending.len(), 1);
        assert!(pending.contains_key("call-1"));

        let mut resolved = crate::event::EventData::default();
        resolved.fields.insert(
            "toolResults".into(),
            serde_json::json!([crate::message::ToolResultBlock::new(
                "call-1",
                "create_order",
                vec![]
            )]),
        );
        recorder
            .observe(&crate::event::AgentEvent::ExternalExecutionResult(resolved))
            .unwrap();
        recorder.flush().await.unwrap();
        assert!(super::super::pending_interactions(&*log)
            .await
            .unwrap()
            .is_empty());
        recorder.close().await;
    }
}
