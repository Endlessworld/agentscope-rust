//! Sandbox abstraction layer, mirroring `io.agentscope.harness.agent.sandbox`.
//! The docker backend (via `bollard`) and snapshot persistence are pending; this module
//! provides the spec/result/applier surface so `HarnessAgent` can project a workspace layout.
//!
//! # Architecture
//!
//! - `Sandbox` trait: Active sandbox lifecycle (start/stop/shutdown/exec/persist/hydrate)
//! - `SandboxClient` trait: Factory for creating and resuming sandboxes
//! - `SandboxManager`: Manages sandbox lifecycle for the current call
//! - `SandboxContext`: Immutable configuration for sandbox behavior
//! - `SandboxState`: Serializable state of a sandbox
//! - `SandboxAcquireResult`: Result of acquiring a sandbox from SandboxManager
//! - `SandboxLease`: Guard lease for execution isolation
//! - `SandboxExecutionGuard`: Prevents concurrent execution for isolation keys
//! - `SandboxIsolationKey`: Key for sandbox isolation

mod context;
mod docker;
mod guard;
mod helpers;
mod key;
pub mod layout;
mod lease;
mod manager;
mod session_state_store;
pub mod snapshot;
mod state;
mod workspace_spec;

pub use context::SandboxContext;
pub use docker::{DockerSandbox, DockerSandboxClient};
pub use guard::{SandboxExecutionGuard, SandboxGuard};
pub use helpers::{
    ProjectionPayload, WorkspaceArchiveExtractor, WorkspaceMountSupport, WorkspaceProjectionApplier,
};
pub use key::SandboxIsolationKey;
pub use layout::{
    BindMountEntry, DirEntry, FileEntry, GitRepoEntry, LayoutSpec, LocalDirEntry, LocalFileEntry,
    WorkspaceEntry, WorkspaceProjectionEntry,
};
pub use lease::SandboxLease;
pub use manager::{SandboxAcquireResult, SandboxManager};
pub use session_state_store::{AgentStateStoreSandboxStateStore, SANDBOX_STATE_KEY};
pub use snapshot::{
    KeyedSnapshotSpec, LocalSandboxSnapshot, LocalSnapshotSpec, NoopSandboxSnapshot,
    NoopSnapshotSpec, RemoteSandboxSnapshot, RemoteSnapshotClient, RemoteSnapshotSpec,
    SandboxSnapshot, SandboxSnapshotSpec,
};
pub use state::{
    InMemorySandboxStateStore, LocalSandboxState, RemoteSandboxState, SandboxSnapshotRef,
    SandboxState, SandboxStateStore,
};
pub use workspace_spec::{
    CopySpec, DefaultWorkspaceSpecApplier, ExecResult, WorkspaceSpec, WorkspaceSpecApplier,
};

// Core traits
use agentscope_core::agent::RuntimeContext;
use agentscope_core::error::Result;

/// Policy applied when an acquired sandbox is released.
///
/// Mirrors Java `SandboxReleasePolicy`:
/// - [`Delete`](SandboxReleasePolicy::Delete) (default) stops and destroys the backend
///   resources, so the next call rebuilds the sandbox.
/// - [`Retain`](SandboxReleasePolicy::Retain) stops but keeps the backend resources alive
///   across calls; the next call resumes the same instance. Requires a client that reports
///   [`SandboxClient::supports_retention`] and a stable isolation key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SandboxReleasePolicy {
    /// Stop and destroy the backend resources (default).
    #[default]
    Delete,
    /// Stop but keep the backend resources alive for a later resume.
    Retain,
}

/// An active sandbox with a fully isolated workspace.
///
/// # Lifecycle
///
/// 1. Acquire via `SandboxClient::create` (new) or `SandboxClient::resume` (existing)
/// 2. Call `start()` — initializes or restores the workspace
/// 3. Use `exec` for command execution, `persist_workspace`/`hydrate_workspace` for archive operations
/// 4. Call `stop()` — persists the snapshot (does NOT destroy resources); a no-op when the
///    most recent `start()` failed
/// 5. Call `shutdown()` — destroys backend resources (tmpdir, container)
/// 6. Or use `close()` which calls stop + shutdown in sequence
///
/// The distinction between `stop()` and `shutdown()` is critical:
/// - `stop()`: persist snapshot only — safe for both self-managed and user-managed sandboxes
/// - `shutdown()`: destroy backend resources — only called on self-managed sandboxes
#[async_trait::async_trait]
pub trait Sandbox: Send + Sync + std::fmt::Debug {
    /// Initializes or restores the workspace.
    async fn start(&mut self) -> Result<()>;

    /// Persists the snapshot (does NOT destroy resources).
    ///
    /// Mirrors Java `AbstractBaseSandbox#stop`: when the most recent
    /// [`start`](Sandbox::start) attempt failed (`is_start_failed()`), returns immediately
    /// without persisting the snapshot or marking the workspace ready, so an uninitialized
    /// workspace never overwrites an existing snapshot.
    async fn stop(&mut self) -> Result<()>;

    /// Returns whether the most recent [`start`](Sandbox::start) attempt failed.
    ///
    /// Mirrors Java `AbstractBaseSandbox#isStartFailed()`: implementations that track startup
    /// failures clear the flag when the next `start()` begins and set it when that attempt
    /// fails, so [`stop`](Sandbox::stop) skips snapshot persistence (commit `9d2a1f6c7`).
    /// Defaults to `false` for implementations without a failure state.
    fn is_start_failed(&self) -> bool {
        false
    }

    /// Destroys backend resources (tmpdir, container).
    async fn shutdown(&mut self) -> Result<()> {
        Ok(())
    }

    /// Maintenance hook called after a `Retain` release stopped the sandbox while keeping its
    /// backend resources alive (for example, pruning snapshots that are no longer referenced).
    ///
    /// Defaults to a no-op; implementations must not destroy the retained instance here.
    async fn on_retained(&mut self) -> Result<()> {
        Ok(())
    }

    /// Cleans up the backend allocations made by a failed [`start`](Sandbox::start).
    ///
    /// Called for **every** release policy before the policy is applied. Implementations must
    /// only destroy resources created by the failed start, never a pre-existing retained
    /// instance. Defaults to a no-op — it must **not** default to [`shutdown`](Sandbox::shutdown),
    /// which would destroy retained instances for backends that do not override it.
    async fn cleanup_after_start_failure(&mut self) -> Result<()> {
        Ok(())
    }

    /// Close = stop + shutdown in sequence.
    async fn close(&mut self) -> Result<()> {
        self.stop().await?;
        self.shutdown().await?;
        Ok(())
    }

    /// Returns true if the sandbox is currently running.
    fn is_running(&self) -> bool;

    /// Returns the current serializable state of this sandbox.
    fn state(&self) -> &SandboxState;

    /// Runs a shell command in the sandbox workspace.
    async fn exec(
        &self,
        runtime_context: Option<&RuntimeContext>,
        command: &str,
        timeout_seconds: Option<u64>,
    ) -> Result<ExecResult>;

    /// Archives the workspace and returns the archive data.
    async fn persist_workspace(&self) -> Result<Vec<u8>>;

    /// Restores the workspace from archive data.
    async fn hydrate_workspace(&self, archive: &[u8]) -> Result<()>;
}

/// Factory for creating and resuming `Sandbox` instances.
#[async_trait::async_trait]
pub trait SandboxClient: Send + Sync {
    /// Creates a new sandbox with the given workspace spec and snapshot spec.
    ///
    /// Returned in a pre-start state; call `Sandbox::start()` before use.
    async fn create(
        &self,
        workspace_spec: &WorkspaceSpec,
        _snapshot_spec: Option<&dyn SandboxSnapshotSpec>,
        _options: Option<&SandboxClientOptions>,
    ) -> Result<Box<dyn Sandbox>>;

    /// Resumes a sandbox from previously serialized `SandboxState`.
    async fn resume(&self, state: &SandboxState) -> Result<Box<dyn Sandbox>>;

    /// Whether this client supports [`SandboxReleasePolicy::Retain`].
    ///
    /// Defaults to `false`: a client that does not implement retention is rejected by
    /// [`SandboxManager::acquire`](super::SandboxManager::acquire) when the policy is `Retain`.
    fn supports_retention(&self) -> bool {
        false
    }

    /// Resumes a sandbox from `state`, applying the current call's `options`.
    ///
    /// Mirrors Java `SandboxClient#resume(state, options)`; defaults to delegating to
    /// [`resume`](SandboxClient::resume) so existing clients keep working unchanged.
    async fn resume_with_options(
        &self,
        state: &SandboxState,
        _options: Option<&SandboxClientOptions>,
    ) -> Result<Box<dyn Sandbox>> {
        self.resume(state).await
    }

    /// Deletes a sandbox and its resources.
    async fn delete(&self, sandbox: &dyn Sandbox) -> Result<()>;

    /// Serializes sandbox state to JSON.
    fn serialize_state(&self, state: &SandboxState) -> Result<String>;

    /// Deserializes sandbox state from JSON.
    fn deserialize_state(&self, json: &str) -> Result<SandboxState>;

    /// Deserializes sandbox state from JSON with snapshot spec.
    fn deserialize_state_with_spec(
        &self,
        json: &str,
        _snapshot_spec: Option<&dyn SandboxSnapshotSpec>,
    ) -> Result<SandboxState> {
        self.deserialize_state(json)
    }
}

/// Options for creating a sandbox client.
#[derive(Debug, Clone, Default)]
pub struct SandboxClientOptions {
    /// Docker image to use (for Docker sandboxes).
    pub docker_image: Option<String>,

    /// Absolute workspace root path inside the sandbox (defaults to `/workspace`).
    pub workspace_root: Option<String>,

    /// Host ports to expose from the container (`host:container`, same port number).
    pub exposed_ports: Vec<u16>,

    /// Additional raw arguments appended to `docker run` before the image name.
    pub additional_run_args: Vec<String>,

    /// Resource limits.
    pub resource_limits: ResourceLimits,

    /// Additional environment variables.
    pub environment: std::collections::HashMap<String, String>,

    /// Network mode.
    pub network_mode: Option<String>,

    /// Volumes to mount.
    pub volumes: Vec<VolumeMount>,
}

/// Resource limits for a sandbox.
#[derive(Debug, Clone, Default)]
pub struct ResourceLimits {
    /// Memory limit in bytes.
    pub memory_limit: Option<u64>,

    /// CPU limit in cores.
    pub cpu_limit: Option<f64>,

    /// Disk limit in bytes.
    pub disk_limit: Option<u64>,
}

/// Volume mount configuration.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct VolumeMount {
    /// Host path.
    pub host_path: String,

    /// Container path.
    pub container_path: String,

    /// Read-only mount.
    pub read_only: bool,
}

/// Errors specific to sandbox operations.
#[derive(Debug, thiserror::Error)]
pub enum SandboxError {
    #[error("Sandbox not running")]
    NotRunning,

    #[error("Sandbox already running")]
    AlreadyRunning,

    #[error("Command execution failed: {0}")]
    ExecutionFailed(String),

    #[error("Workspace operation failed: {0}")]
    WorkspaceOperationFailed(String),

    #[error("State serialization failed: {0}")]
    SerializationFailed(String),

    #[error("Docker error: {0}")]
    DockerError(String),

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Other error: {0}")]
    Other(String),
}

// Convert SandboxError to agentscope_core::error::Error
impl From<SandboxError> for agentscope_core::error::Error {
    fn from(err: SandboxError) -> Self {
        agentscope_core::error::Error::Other(err.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sandbox_error_display() {
        let err = SandboxError::NotRunning;
        assert_eq!(err.to_string(), "Sandbox not running");

        let err = SandboxError::ExecutionFailed("command not found".to_string());
        assert_eq!(
            err.to_string(),
            "Command execution failed: command not found"
        );
    }

    #[test]
    fn test_resource_limits_default() {
        let limits = ResourceLimits::default();
        assert!(limits.memory_limit.is_none());
        assert!(limits.cpu_limit.is_none());
        assert!(limits.disk_limit.is_none());
    }
}
