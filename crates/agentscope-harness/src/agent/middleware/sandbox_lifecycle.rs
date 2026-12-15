//! `SandboxLifecycleMiddleware` — orchestrates sandbox session lifecycle around each
//! agent call, mirroring `io.agentscope.harness.agent.middleware.SandboxLifecycleMiddleware`.
//!
//! Pre-call: acquires (or resumes) a sandbox via `SandboxManager` — but **only when the call
//! can actually reach a sandbox**. The acquisition takes an execution-guard lease (fail-closed)
//! and resumes or creates the backend, so paying it for a pure-chat turn is pure cost.
//! Post-call: persists the sandbox state and releases the lease.
//!
//! Filesystem injection (`SandboxBackedFilesystem`) happens at agent build time; this
//! middleware owns the acquire/persist/release orchestration point.
use std::sync::Arc;

use agentscope_core::agent::RuntimeContext;
use agentscope_core::error::Result;
use agentscope_core::middleware::{AgentInput, EventStream, Middleware, Next};
use futures::stream::{self, StreamExt};

use crate::agent::sandbox::{
    SandboxAcquireResult, SandboxContext, SandboxManager, SandboxReleasePolicy,
};
use crate::tool::ShellExecuteTool;

/// Tool names that can only run against an acquired sandbox.
///
/// `execute` is the shell tool bound to the sandbox filesystem; `deliver_artifact` reads the
/// sandbox workspace to export deliverables. A turn with neither of them (pure chat, or only
/// hosted tools) never touches the sandbox and must not pay for one.
const SANDBOX_BOUND_TOOLS: [&str; 2] = [ShellExecuteTool::NAME, "deliver_artifact"];

/// Middleware that acquires before, and persists/releases after, each agent call.
pub struct SandboxLifecycleMiddleware {
    manager: Arc<SandboxManager>,
    context: Arc<SandboxContext>,
    /// Acquire unconditionally, even when no sandbox-bound capability is visible.
    always_acquire: bool,
}

impl SandboxLifecycleMiddleware {
    pub fn new(manager: Arc<SandboxManager>, context: SandboxContext) -> Self {
        Self {
            manager,
            context: Arc::new(context),
            always_acquire: false,
        }
    }

    /// Replaces the sandbox context used for acquisition decisions.
    pub fn with_context(mut self, context: SandboxContext) -> Self {
        self.context = Arc::new(context);
        self
    }

    /// Acquires the sandbox on every call, including turns that expose no sandbox-bound tool.
    ///
    /// For hosts whose sandbox is reached through a channel this middleware cannot see (for
    /// example a host-registered tool that runs commands itself).
    pub fn with_always_acquire(mut self, always: bool) -> Self {
        self.always_acquire = always;
        self
    }

    /// Whether this call can reach a sandbox, i.e. whether acquiring one is worth a guard
    /// lease + resume/create.
    ///
    /// Signals: an explicit `always_acquire`, a sandbox-bound tool registered on the call's
    /// toolkit, or a capability surface that grants one.
    fn needs_sandbox(&self, ctx: &RuntimeContext) -> bool {
        if self.always_acquire {
            return true;
        }
        if let Some(toolkit) = ctx.toolkit.as_ref() {
            if SANDBOX_BOUND_TOOLS
                .iter()
                .any(|name| toolkit.get_tool(name).is_some())
            {
                return true;
            }
        }
        if let Some(surface) = agentscope_core::agent::capability_surface_from_context(ctx) {
            if let Some(tools) = surface.allowed_tools() {
                if SANDBOX_BOUND_TOOLS.iter().any(|name| tools.contains(*name)) {
                    return true;
                }
            }
        }
        false
    }
}

/// Acquires (or resumes) the sandbox and starts it (mirrors Java
/// `SandboxLifecycleMiddleware#acquireForCall`).
///
/// Failure path — a failed `start()` never replaces the original error:
/// 1. `discard` cleans up the allocation this start created for **every** policy (a cleanup
///    failure is only warned about and does not overwrite the start error);
/// 2. under `Retain` the invalidated state is persisted (before another acquire can reload
///    stale ready/projection metadata) and only the guard lease is released — the retained
///    instance is neither stopped nor shut down;
/// 3. under `Delete` the normal release closes the sandbox and frees the lease.
///
/// Success keeps the existing post-call path: `persist_state` then `release`.
async fn acquire_and_start(
    manager: &SandboxManager,
    sctx: &SandboxContext,
    rt: &RuntimeContext,
) -> Result<SandboxAcquireResult> {
    let mut result = manager.acquire(sctx, Some(rt)).await?;
    let start_result = match result.sandbox_mut() {
        Some(sandbox) => sandbox.start().await,
        None => Ok(()),
    };
    if let Err(start_error) = start_result {
        if let Err(cleanup_error) = manager.discard(&mut result).await {
            tracing::warn!(
                "[sandbox-lifecycle] start failed: {start_error}; cleanup failed: {cleanup_error}"
            );
        }
        if result.release_policy() == SandboxReleasePolicy::Retain {
            // Persist invalidation flags before another acquire reloads stale ready/projection
            // metadata from the state store.
            manager.persist_state(&result, sctx, Some(rt)).await;
            manager.release_lease_for(&result).await;
        } else {
            manager.release(result).await;
        }
        return Err(start_error);
    }
    Ok(result)
}

impl Middleware for SandboxLifecycleMiddleware {
    fn on_agent(
        &self,
        ctx: &RuntimeContext,
        input: AgentInput,
        next: Next<AgentInput>,
    ) -> EventStream {
        let manager = Arc::clone(&self.manager);
        let sctx = Arc::clone(&self.context);
        let rt = ctx.clone();
        let acquire = self.needs_sandbox(ctx);
        let fut = async move {
            let acquired = if acquire {
                match acquire_and_start(&manager, &sctx, &rt).await {
                    Ok(res) => Some(res),
                    Err(e) => {
                        tracing::warn!("[sandbox-lifecycle] acquire failed: {e}");
                        None
                    }
                }
            } else {
                None
            };
            let stream = next(input);
            let events: Vec<_> = stream.collect().await;
            if let Some(res) = acquired {
                manager.persist_state(&res, &sctx, Some(&rt)).await;
                // By value: `release` owns the result so it can close a self-managed
                // sandbox (stop + shutdown) instead of only releasing the lease.
                manager.release(res).await;
            }
            events
        };
        stream::once(fut).map(stream::iter).flatten().boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::isolation_scope::IsolationScope;
    use crate::agent::sandbox::{
        ExecResult, InMemorySandboxStateStore, LocalSandboxState, Sandbox, SandboxClient,
        SandboxClientOptions, SandboxGuard, SandboxIsolationKey, SandboxLease, SandboxSnapshotSpec,
        SandboxState, SandboxStateStore, WorkspaceSpec,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    #[derive(Debug, Clone, Default)]
    struct Events(Arc<Mutex<Vec<String>>>);

    impl Events {
        fn push(&self, event: &str) {
            self.0.lock().expect("events").push(event.to_string());
        }

        fn snapshot(&self) -> Vec<String> {
            self.0.lock().expect("events").clone()
        }
    }

    fn sandbox_state() -> SandboxState {
        SandboxState::Local(LocalSandboxState {
            session_id: "lifecycle-test".to_string(),
            temp_dir: "/tmp/lifecycle-test".to_string(),
            workspace_root_ready: false,
            workspace_projection_hash: None,
            metadata: std::collections::HashMap::new(),
            snapshot: None,
        })
    }

    #[derive(Debug)]
    struct LifecycleSandbox {
        state: SandboxState,
        events: Events,
        fail_start: bool,
        fail_cleanup: bool,
    }

    #[async_trait::async_trait]
    impl Sandbox for LifecycleSandbox {
        async fn start(&mut self) -> Result<()> {
            self.events.push("start");
            if self.fail_start {
                return Err(agentscope_core::error::Error::Other(
                    "start failed".to_string(),
                ));
            }
            Ok(())
        }

        async fn stop(&mut self) -> Result<()> {
            self.events.push("stop");
            Ok(())
        }

        async fn shutdown(&mut self) -> Result<()> {
            self.events.push("shutdown");
            Ok(())
        }

        async fn on_retained(&mut self) -> Result<()> {
            self.events.push("on_retained");
            Ok(())
        }

        async fn cleanup_after_start_failure(&mut self) -> Result<()> {
            self.events.push("cleanup");
            if self.fail_cleanup {
                return Err(agentscope_core::error::Error::Other(
                    "cleanup failed".to_string(),
                ));
            }
            Ok(())
        }

        fn is_running(&self) -> bool {
            true
        }

        fn state(&self) -> &SandboxState {
            &self.state
        }

        async fn exec(
            &self,
            _runtime_context: Option<&RuntimeContext>,
            _command: &str,
            _timeout_seconds: Option<u64>,
        ) -> Result<ExecResult> {
            unreachable!("the lifecycle tests never execute commands")
        }

        async fn persist_workspace(&self) -> Result<Vec<u8>> {
            Ok(vec![])
        }

        async fn hydrate_workspace(&self, _archive: &[u8]) -> Result<()> {
            Ok(())
        }
    }

    #[derive(Debug)]
    struct LifecycleClient {
        events: Events,
        supports_retention: bool,
        fail_start: bool,
        fail_cleanup: bool,
    }

    #[async_trait::async_trait]
    impl SandboxClient for LifecycleClient {
        async fn create(
            &self,
            _workspace_spec: &WorkspaceSpec,
            _snapshot_spec: Option<&dyn SandboxSnapshotSpec>,
            _options: Option<&SandboxClientOptions>,
        ) -> Result<Box<dyn Sandbox>> {
            Ok(Box::new(LifecycleSandbox {
                state: sandbox_state(),
                events: self.events.clone(),
                fail_start: self.fail_start,
                fail_cleanup: self.fail_cleanup,
            }))
        }

        async fn resume(&self, state: &SandboxState) -> Result<Box<dyn Sandbox>> {
            Ok(Box::new(LifecycleSandbox {
                state: state.clone(),
                events: self.events.clone(),
                fail_start: self.fail_start,
                fail_cleanup: self.fail_cleanup,
            }))
        }

        async fn delete(&self, _sandbox: &dyn Sandbox) -> Result<()> {
            Ok(())
        }

        fn supports_retention(&self) -> bool {
            self.supports_retention
        }

        fn serialize_state(&self, state: &SandboxState) -> Result<String> {
            serde_json::to_string(state)
                .map_err(|e| agentscope_core::error::Error::Other(e.to_string()))
        }

        fn deserialize_state(&self, json: &str) -> Result<SandboxState> {
            serde_json::from_str(json)
                .map_err(|e| agentscope_core::error::Error::Other(e.to_string()))
        }
    }

    #[derive(Debug, Clone, Default)]
    struct GuardCounters {
        releases: Arc<AtomicUsize>,
    }

    #[derive(Debug, Clone, Default)]
    struct CountingGuard {
        counters: GuardCounters,
    }

    #[async_trait::async_trait]
    impl SandboxGuard for CountingGuard {
        async fn try_enter(
            &self,
            key: SandboxIsolationKey,
        ) -> agentscope_core::error::Result<SandboxLease> {
            Ok(SandboxLease::new(key))
        }

        async fn release(&self, _key: &SandboxIsolationKey) {
            self.counters.releases.fetch_add(1, Ordering::SeqCst);
        }

        fn is_held(&self, _key: &SandboxIsolationKey) -> bool {
            false
        }
    }

    #[tokio::test]
    async fn failed_start_cleans_up_new_allocation_for_every_policy() {
        for policy in [SandboxReleasePolicy::Delete, SandboxReleasePolicy::Retain] {
            let events = Events::default();
            let counters = GuardCounters::default();
            let client = Arc::new(LifecycleClient {
                events: events.clone(),
                supports_retention: true,
                fail_start: true,
                fail_cleanup: false,
            });
            let store = Arc::new(InMemorySandboxStateStore::new());
            let manager = SandboxManager::with_guard(
                client,
                store.clone(),
                "lifecycle-agent",
                CountingGuard {
                    counters: counters.clone(),
                },
            );
            let context = SandboxContext::builder()
                .isolation_scope(IsolationScope::Agent)
                .release_policy(policy)
                .build();
            let rt = RuntimeContext::default();

            let error = acquire_and_start(&manager, &context, &rt)
                .await
                .expect_err("a failed start must surface");
            assert!(format!("{error}").contains("start failed"), "{error}");
            assert_eq!(
                counters.releases.load(Ordering::SeqCst),
                1,
                "the guard lease must be released once for {policy:?}"
            );
            let key = SandboxIsolationKey::new("agent", "lifecycle-agent").to_string();
            let persisted = store.load(&key).await.unwrap();
            match policy {
                SandboxReleasePolicy::Delete => {
                    assert_eq!(
                        events.snapshot(),
                        vec!["start", "cleanup", "stop", "shutdown"],
                        "Delete cleans up the new allocation and then releases the sandbox"
                    );
                    assert!(
                        persisted.is_none(),
                        "a failed Delete start must not persist its state"
                    );
                }
                SandboxReleasePolicy::Retain => {
                    assert_eq!(
                        events.snapshot(),
                        vec!["start", "cleanup"],
                        "Retain keeps the instance: no stop, shutdown or on_retained"
                    );
                    assert!(
                        persisted.is_some(),
                        "Retain persists invalidated state before releasing the lease"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn cleanup_failure_does_not_replace_the_start_error() {
        let events = Events::default();
        let counters = GuardCounters::default();
        let client = Arc::new(LifecycleClient {
            events: events.clone(),
            supports_retention: true,
            fail_start: true,
            fail_cleanup: true,
        });
        let manager = SandboxManager::with_guard(
            client,
            Arc::new(InMemorySandboxStateStore::new()),
            "lifecycle-agent",
            CountingGuard {
                counters: counters.clone(),
            },
        );
        let context = SandboxContext::builder()
            .isolation_scope(IsolationScope::Agent)
            .release_policy(SandboxReleasePolicy::Delete)
            .build();
        let rt = RuntimeContext::default();

        let error = acquire_and_start(&manager, &context, &rt)
            .await
            .expect_err("a failed start must surface");
        let message = format!("{error}");
        assert!(message.contains("start failed"), "{message}");
        assert!(
            !message.contains("cleanup failed"),
            "the cleanup failure must not replace the start error: {message}"
        );
        assert_eq!(
            events.snapshot(),
            vec!["start", "cleanup", "stop", "shutdown"],
            "cleanup still runs before the regular Delete release"
        );
        assert_eq!(counters.releases.load(Ordering::SeqCst), 1);
    }
}
