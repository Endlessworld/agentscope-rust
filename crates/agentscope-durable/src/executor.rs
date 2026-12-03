//! External effect execution: the only place a side effect may leave the runtime.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;

use crate::preview::PreviewSink;
use crate::types::{ExecutionRequest, ExecutionResult};
use crate::Result;

/// The name [`ExecutorRegistry::new`] registers the default executor under.
pub const DEFAULT_EXECUTOR: &str = "local";

/// What an executor can promise during recovery.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExecutorCapabilities {
    /// `query` can find an execution that was started by a previous process.
    pub lookup_by_execution_id: bool,
    /// Starting the same `execution_id` twice never produces a second effect.
    pub idempotent_start: bool,
    /// A running execution can be cancelled from another process.
    pub cancellation: bool,
}

/// Executes tool calls. Implementations must be safe to call after a crash.
#[async_trait]
pub trait Executor: Send + Sync {
    fn capabilities(&self) -> ExecutorCapabilities {
        ExecutorCapabilities::default()
    }

    /// Read-only validation before the first dispatch marker. Never starts an effect.
    ///
    /// Called only for a *new* start: an execution that is already recorded bypasses this check,
    /// so a revoked admission cannot block cleaning up something already dispatched.
    fn validate_start(&self, _request: &ExecutionRequest) -> Result<()> {
        Ok(())
    }

    /// Prepares infrastructure before the dispatch is recorded.
    ///
    /// May be retried after a crash, and must never start the tool itself — the marker is what
    /// tells recovery the effect may have happened, so anything started here would be an effect
    /// recovery cannot see. Defaults to [`validate_start`](Self::validate_start).
    fn prepare_start(&self, request: &ExecutionRequest) -> Result<()> {
        self.validate_start(request)
    }

    /// Starts the effect. A failure here may still have produced the effect.
    async fn start(&self, request: &ExecutionRequest) -> Result<ExecutionResult>;

    /// Starts the effect while reporting best-effort previews to `preview`.
    ///
    /// Defaults to [`start`](Self::start): an executor with nothing to preview needs no
    /// implementation. Frames are display-only and may be dropped; the returned result stays the
    /// ledger's only truth, so ignoring the sink never changes what the effect did.
    async fn start_with_preview(
        &self,
        request: &ExecutionRequest,
        _preview: PreviewSink,
    ) -> Result<ExecutionResult> {
        self.start(request).await
    }

    /// Looks up an execution started earlier, without starting anything new.
    async fn query(&self, _request: &ExecutionRequest) -> Result<ExecutionResult> {
        Ok(ExecutionResult::unknown(
            "query is not supported by this executor",
        ))
    }

    async fn cancel(&self, _request: &ExecutionRequest) -> Result<ExecutionResult> {
        Ok(ExecutionResult::unknown(
            "cancel is not supported by this executor",
        ))
    }
}

/// The named executors a host can route a tool call to.
///
/// The default executor is what a call without a binding uses. A named lookup never falls back
/// to it: an unregistered name is `None` and the caller reports `UNAVAILABLE`, because guessing
/// would run the effect somewhere its recovery cannot be found.
pub struct ExecutorRegistry {
    default: RwLock<Arc<dyn Executor>>,
    named: RwLock<HashMap<String, Arc<dyn Executor>>>,
}

impl ExecutorRegistry {
    pub fn new(default: Arc<dyn Executor>) -> Self {
        let registry = Self {
            default: RwLock::new(Arc::clone(&default)),
            named: RwLock::new(HashMap::new()),
        };
        registry.register(DEFAULT_EXECUTOR, default);
        registry
    }

    /// Registers `executor` under `name`; a later registration under the same name wins.
    pub fn register(&self, name: impl Into<String>, executor: Arc<dyn Executor>) {
        if let Ok(mut named) = self.named.write() {
            named.insert(name.into(), executor);
        }
    }

    /// The executor registered under `name`, or `None` if the name was never registered.
    pub fn resolve(&self, name: &str) -> Option<Arc<dyn Executor>> {
        self.named.read().ok()?.get(name).cloned()
    }

    /// The executor a call without a binding uses.
    pub fn default_executor(&self) -> Arc<dyn Executor> {
        match self.default.read() {
            Ok(default) => Arc::clone(&default),
            Err(poisoned) => Arc::clone(&poisoned.into_inner()),
        }
    }

    /// Replaces the default executor; the name it was registered under is unchanged.
    pub fn set_default(&self, executor: Arc<dyn Executor>) {
        if let Ok(mut default) = self.default.write() {
            *default = executor;
        }
    }

    /// Whether any registered executor can be re-queried by execution id.
    ///
    /// When none can, a pending call that is bound to a registered executor has no answer to
    /// collect, and a host can skip walking a thread's tool history.
    pub fn supports_lookup_by_execution_id(&self) -> bool {
        let default = match self.default.read() {
            Ok(default) => default.capabilities().lookup_by_execution_id,
            Err(poisoned) => poisoned.into_inner().capabilities().lookup_by_execution_id,
        };
        if default {
            return true;
        }
        match self.named.read() {
            Ok(named) => named
                .values()
                .any(|executor| executor.capabilities().lookup_by_execution_id),
            Err(poisoned) => poisoned
                .into_inner()
                .values()
                .any(|executor| executor.capabilities().lookup_by_execution_id),
        }
    }
}
