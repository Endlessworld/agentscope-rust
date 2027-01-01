//! Shared skeleton for the remote (cloud) sandbox backends.
//!
//! Java models each backend as a concrete `AbstractBaseSandbox` subclass plus its own
//! `SandboxClient`/`SandboxState` subclass. Rust's harness contract is narrower: [`Sandbox`]
//! and [`SandboxClient`] are traits, and `SandboxState` is a **closed enum**
//! (`Docker`/`Local`/`Remote`). We therefore adapt every backend onto the harness via a
//! backend-agnostic [`RemoteBackend`] and a [`RemoteSandboxStateData`] carrier that projects
//! into [`SandboxState::Remote`] (backend-specific fields live in `metadata`).
//!
//! The shared pieces are: lifecycle orchestration ([`RemoteSandbox`]), the harness
//! [`SandboxClient`] implementation ([`RemoteSandboxClient`]), tar/base64 workspace
//! persistence executed through the backend's exec channel, and pure helpers that are unit
//! tested without any network access.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use agentscope_core::error::{Error, Result};
use agentscope_harness::agent::sandbox::{
    ExecResult, RemoteSandboxState, Sandbox, SandboxClient, SandboxClientOptions, SandboxSnapshot,
    SandboxSnapshotRef, SandboxSnapshotSpec, SandboxState, WorkspaceSpec,
};

use crate::error::{SandboxErrorCode, SandboxExtensionError, SandboxResult};
use crate::kubernetes_files::SandboxFileTransfer;
use crate::workspace::{build_workspace_setup_script, shell_quote, short_hash};

/// Metadata key holding the backend discriminator (`e2b`, `daytona`, `agentrun`, `kubernetes`).
pub const BACKEND_METADATA_KEY: &str = "agentscope.sandbox.backend";
/// Metadata key holding the remote workspace root.
pub const WORKSPACE_ROOT_METADATA_KEY: &str = "agentscope.sandbox.workspace_root";
/// Metadata key recording whether the SDK owns the remote sandbox lifecycle.
pub const OWNED_METADATA_KEY: &str = "agentscope.sandbox.sandbox_owned";
/// Metadata key holding the JSON-serialized backend-specific extras.
pub const EXTRA_METADATA_KEY: &str = "agentscope.sandbox.extra";
/// Metadata key holding the JSON-serialized [`WorkspaceSpec`].
pub const WORKSPACE_SPEC_METADATA_KEY: &str = "agentscope.sandbox.workspace_spec";
/// Metadata key holding the remote sandbox id, so `resume` reconnects instead of recreating.
pub const SANDBOX_ID_METADATA_KEY: &str = "agentscope.sandbox.sandbox_id";
/// Backend `extra` keys consulted when [`SANDBOX_ID_METADATA_KEY`] is absent (states persisted by
/// older builds only carried the id inside the backend extras).
pub const SANDBOX_ID_FALLBACK_EXTRA_KEYS: [&str; 2] = ["claim_name", "sandbox_id"];

/// Remote path used to stage base64 workspace archives during hydration.
pub const WS_B64_TMP_PATH: &str = "/tmp/agentscope-ws.b64";
/// Number of base64 characters per hydration chunk (mirrors the Java `B64_CHUNK`).
pub const B64_CHUNK: usize = 4000;
/// Default timeout for tar archive operations, in seconds (mirrors Java `TAR_TIMEOUT_SECONDS`).
pub const TAR_TIMEOUT_SECONDS: u64 = 300;
/// Byte budget for a single captured exec stream (mirrors Java `OUTPUT_TRUNCATE_BYTES`,
/// `512 * 1024`, in `AgentRunSandbox`/`DaytonaSandbox`/`E2bEnvdProcessClient`).
pub const OUTPUT_TRUNCATE_BYTES: usize = 512 * 1024;

/// Cuts `bytes` to at most `limit` bytes without splitting a UTF-8 code point.
///
/// Java's `truncateUtf8` decodes the first `limit` bytes and lets a cut code point become a
/// replacement character; Rust `String`s cannot hold a partial code point, so the trailing
/// continuation bytes are dropped instead.
pub fn truncate_utf8_bytes(bytes: &[u8], limit: usize) -> &[u8] {
    if bytes.len() <= limit {
        return bytes;
    }
    let mut end = limit;
    while end > 0 && (bytes[end] & 0xC0) == 0x80 {
        end -= 1;
    }
    &bytes[..end]
}

/// Output of a command executed through a backend's exec channel.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RemoteExecOutput {
    /// Process exit code.
    pub exit_code: i32,
    /// Captured standard output.
    pub stdout: String,
    /// Captured standard error.
    pub stderr: String,
    /// Whether the output was truncated by the backend.
    pub truncated: bool,
}

impl RemoteExecOutput {
    /// Creates an output with the given exit code and captured streams.
    pub fn new(exit_code: i32, stdout: String, stderr: String) -> Self {
        Self {
            exit_code,
            stdout,
            stderr,
            truncated: false,
        }
    }

    /// Applies the Java 512 KiB stdout budget, flagging the output when it was reached.
    ///
    /// Mirrors `AgentRunSandbox#doExec`/`DaytonaSandbox#doExec`: only **stdout** is budgeted
    /// (stderr is forwarded verbatim) and the flag trips as soon as the captured stream reaches
    /// the budget (`>=`, not `>`), so an exactly-512 KiB output is reported as truncated.
    pub fn truncate_stdout(&mut self) {
        if self.stdout.len() < OUTPUT_TRUNCATE_BYTES {
            return;
        }
        let capped = truncate_utf8_bytes(self.stdout.as_bytes(), OUTPUT_TRUNCATE_BYTES);
        self.stdout = String::from_utf8_lossy(capped).into_owned();
        self.truncated = true;
    }

    /// Projects onto the harness [`ExecResult`].
    pub fn to_exec_result(&self) -> ExecResult {
        ExecResult {
            stdout: self.stdout.clone(),
            stderr: self.stderr.clone(),
            exit_code: self.exit_code,
            truncated: self.truncated,
        }
    }
}

/// Opaque handle to a live remote sandbox (id + backend-specific fields).
#[derive(Debug, Clone)]
pub struct RemoteSandboxHandle {
    /// Backend sandbox id.
    pub id: String,
    /// Backend-specific fields learned at create/connect time (domain, tokens, ...).
    pub extra: BTreeMap<String, String>,
}

impl RemoteSandboxHandle {
    /// Creates a handle from an id and backend-specific extras.
    pub fn new(id: impl Into<String>, extra: BTreeMap<String, String>) -> Self {
        Self {
            id: id.into(),
            extra,
        }
    }
}

/// Backend-agnostic, serializable sandbox state.
///
/// Projected into the harness [`SandboxState::Remote`] variant: the harness enum is closed, so
/// backend-specific fields are carried inside `RemoteSandboxState::metadata`.
#[derive(Debug, Clone)]
pub struct RemoteSandboxStateData {
    /// Session id assigned at create time.
    pub session_id: String,
    /// Backend discriminator.
    pub backend: String,
    /// Remote sandbox id (absent until created).
    pub sandbox_id: Option<String>,
    /// Human-readable endpoint / base URL (informational, mirrors `RemoteSandboxState::endpoint`).
    pub endpoint: String,
    /// Access token (mirrors `RemoteSandboxState::token`).
    pub token: Option<String>,
    /// Absolute workspace root inside the remote sandbox.
    pub workspace_root: String,
    /// Whether the SDK owns the sandbox lifecycle (create/stop/delete).
    pub sandbox_owned: bool,
    /// Whether the workspace has been fully initialized at the last stop.
    pub workspace_root_ready: bool,
    /// Hash of the last applied workspace projection.
    pub workspace_projection_hash: Option<String>,
    /// Backend-specific scalars.
    pub extra: BTreeMap<String, String>,
    /// Workspace specification used to (re)build the remote workspace.
    pub workspace_spec: Option<WorkspaceSpec>,
    /// Snapshot the workspace was persisted as (identity only — the client is re-bound by the
    /// snapshot spec on resume, mirroring Java `RemoteSandboxSnapshot`'s `@JsonIgnore` client).
    pub snapshot: Option<SandboxSnapshotRef>,
}

impl RemoteSandboxStateData {
    /// Projects this state into the harness [`SandboxState::Remote`] variant.
    ///
    /// Serialization failures for the optional `extra`/`workspace_spec` blobs are logged and
    /// skipped rather than failing the projection.
    pub fn to_harness_state(&self) -> SandboxState {
        let mut metadata: HashMap<String, String> = HashMap::new();
        metadata.insert(BACKEND_METADATA_KEY.to_string(), self.backend.clone());
        metadata.insert(
            WORKSPACE_ROOT_METADATA_KEY.to_string(),
            self.workspace_root.clone(),
        );
        metadata.insert(
            OWNED_METADATA_KEY.to_string(),
            self.sandbox_owned.to_string(),
        );
        if let Some(sandbox_id) = self
            .sandbox_id
            .as_deref()
            .filter(|id| !id.trim().is_empty())
        {
            // Persisted so `resume` reconnects to the same remote sandbox (Java keeps the id on
            // every `*SandboxState` subclass).
            metadata.insert(SANDBOX_ID_METADATA_KEY.to_string(), sandbox_id.to_string());
        }
        if !self.extra.is_empty() {
            match serde_json::to_string(&self.extra) {
                Ok(json) => {
                    metadata.insert(EXTRA_METADATA_KEY.to_string(), json);
                }
                Err(e) => tracing::warn!("sandbox: failed to serialize extra state: {e}"),
            }
        }
        if let Some(spec) = &self.workspace_spec {
            match serde_json::to_string(spec) {
                Ok(json) => {
                    metadata.insert(WORKSPACE_SPEC_METADATA_KEY.to_string(), json);
                }
                Err(e) => tracing::warn!("sandbox: failed to serialize workspace spec: {e}"),
            }
        }
        // `RemoteSandboxState` is now exported by the harness, so the projection is a direct
        // struct construction (it used to go through a JSON round-trip and could not carry the
        // snapshot identity).
        SandboxState::Remote(RemoteSandboxState {
            session_id: self.session_id.clone(),
            endpoint: self.endpoint.clone(),
            token: self.token.clone(),
            workspace_root_ready: self.workspace_root_ready,
            workspace_projection_hash: self.workspace_projection_hash.clone(),
            metadata,
            snapshot: self.snapshot.clone(),
        })
    }

    /// Reconstructs typed state from a harness [`SandboxState`].
    ///
    /// Only the [`SandboxState::Remote`] variant is accepted; other variants are rejected so a
    /// backend never silently resumes a container/local sandbox.
    pub fn from_harness_state(state: &SandboxState) -> SandboxResult<Self> {
        let remote = match state {
            SandboxState::Remote(remote) => remote,
            other => {
                return Err(SandboxExtensionError::Configuration(format!(
                    "expected a Remote sandbox state, got {other:?}"
                )))
            }
        };
        let backend = remote
            .metadata
            .get(BACKEND_METADATA_KEY)
            .cloned()
            .unwrap_or_default();
        let workspace_root = remote
            .metadata
            .get(WORKSPACE_ROOT_METADATA_KEY)
            .cloned()
            .unwrap_or_else(|| "/workspace".to_string());
        let sandbox_owned = remote
            .metadata
            .get(OWNED_METADATA_KEY)
            .map(|v| v != "false")
            .unwrap_or(true);
        let extra = remote
            .metadata
            .get(EXTRA_METADATA_KEY)
            .and_then(|raw| serde_json::from_str::<BTreeMap<String, String>>(raw).ok())
            .unwrap_or_default();
        let workspace_spec = remote
            .metadata
            .get(WORKSPACE_SPEC_METADATA_KEY)
            .and_then(|raw| serde_json::from_str::<WorkspaceSpec>(raw).ok());
        // Prefer the dedicated metadata key; older persisted states only carry the id inside the
        // backend extras (Kubernetes `claim_name`, E2B `sandbox_id`).
        let sandbox_id = remote
            .metadata
            .get(SANDBOX_ID_METADATA_KEY)
            .map(|id| id.trim().to_string())
            .filter(|id| !id.is_empty())
            .or_else(|| {
                SANDBOX_ID_FALLBACK_EXTRA_KEYS
                    .iter()
                    .find_map(|key| extra.get(*key).cloned())
            });
        Ok(Self {
            session_id: remote.session_id.clone(),
            backend,
            sandbox_id,
            endpoint: remote.endpoint.clone(),
            token: remote.token.clone(),
            workspace_root,
            sandbox_owned,
            workspace_root_ready: remote.workspace_root_ready,
            workspace_projection_hash: remote.workspace_projection_hash.clone(),
            extra,
            workspace_spec,
            snapshot: remote.snapshot.clone(),
        })
    }
}

/// Holds the harness state cache alongside the typed remote data.
#[derive(Debug, Clone)]
pub struct RemoteSandboxCore {
    /// Typed state data.
    pub data: RemoteSandboxStateData,
    /// Whether the sandbox is currently running.
    pub running: bool,
    state_cache: SandboxState,
}

impl RemoteSandboxCore {
    /// Wraps typed data and initializes the harness state cache.
    pub fn new(data: RemoteSandboxStateData) -> Self {
        let state_cache = data.to_harness_state();
        Self {
            data,
            running: false,
            state_cache,
        }
    }

    /// Returns the cached harness state.
    pub fn state(&self) -> &SandboxState {
        &self.state_cache
    }

    /// Rebuilds the cached harness state from the typed data.
    pub fn sync(&mut self) {
        self.state_cache = self.data.to_harness_state();
    }

    /// Returns whether the sandbox is running.
    pub fn is_running(&self) -> bool {
        self.running
    }
}

/// Backend-specific lifecycle + exec contract adapted onto the harness.
#[async_trait::async_trait]
pub trait RemoteBackend: Send + Sync + std::fmt::Debug {
    /// Stable backend discriminator (`e2b`, `daytona`, `agentrun`, `kubernetes`).
    fn backend_name(&self) -> &'static str;

    /// Base URL / endpoint recorded in the serialized state.
    fn endpoint_base(&self) -> String;

    /// Absolute workspace root inside the remote sandbox.
    fn workspace_root(&self) -> &str;

    /// Creates a new remote sandbox and returns its handle.
    async fn create_sandbox(&self, session_id: &str) -> SandboxResult<RemoteSandboxHandle>;

    /// Adopts an already-created remote sandbox for `session_id`, when one exists.
    ///
    /// Backends with a deterministic sandbox id (AgentRun derives it from `session_id`) override
    /// this so a start that was not preceded by an explicit create — for instance the MCP
    /// `initialize` triggered by the first exec — reuses the live instance instead of issuing a
    /// second `CreateSandbox`. The default reports "nothing to reuse".
    async fn reuse_sandbox(&self, _session_id: &str) -> SandboxResult<Option<RemoteSandboxHandle>> {
        Ok(None)
    }

    /// Connects to an existing remote sandbox, verifying it is alive.
    async fn connect_sandbox(&self, sandbox_id: &str) -> SandboxResult<RemoteSandboxHandle>;

    /// Destroys the remote sandbox (best effort; 404 is treated as success).
    async fn kill_sandbox(&self, sandbox_id: &str) -> SandboxResult<()>;

    /// Runs a shell command inside the sandbox.
    async fn exec_in(
        &self,
        handle: &RemoteSandboxHandle,
        command: &str,
        cwd: Option<&str>,
        timeout_seconds: u64,
    ) -> SandboxResult<RemoteExecOutput>;

    /// Archives the workspace root, returning the raw tar bytes (default: `tar | base64`).
    async fn persist_workspace_bytes(
        &self,
        handle: &RemoteSandboxHandle,
        root: &str,
    ) -> SandboxResult<Vec<u8>> {
        persist_tar(self, handle, root).await
    }

    /// Archives the workspace root with the live [`WorkspaceSpec`] available so a backend can
    /// exclude bind-mounted paths from the archive (Java
    /// `KubernetesSandbox#doPersistWorkspace` passes `state.getWorkspaceSpec()` to
    /// `WorkspaceMountSupport.tarExcludeArgsForBindMounts`).
    ///
    /// Defaults to [`Self::persist_workspace_bytes`] for backends that keep no bind mounts.
    async fn persist_workspace_bytes_for_spec(
        &self,
        handle: &RemoteSandboxHandle,
        root: &str,
        _workspace_spec: &WorkspaceSpec,
    ) -> SandboxResult<Vec<u8>> {
        self.persist_workspace_bytes(handle, root).await
    }

    /// Restores the workspace root from tar bytes (default: base64 chunk upload + extract).
    ///
    /// Returns `Some(handle)` when the backend had to recreate the sandbox (e.g. restoring an
    /// E2B native snapshot materializes a new sandbox id); the caller adopts the new handle.
    async fn hydrate_workspace_bytes(
        &self,
        handle: &RemoteSandboxHandle,
        root: &str,
        archive: &[u8],
    ) -> SandboxResult<Option<RemoteSandboxHandle>> {
        // An empty archive is the "persistence is handled elsewhere" no-op marker written by
        // volume/NAS-backed persists (Java `AgentRunSandbox`/`E2bSandbox#doHydrateWorkspace`
        // return early on an empty stream). Extracting nothing must not touch the remote tree.
        if archive.is_empty() {
            return Ok(None);
        }
        hydrate_tar(self, handle, root, archive).await?;
        Ok(None)
    }

    /// Native single-file transfer adapter for a live sandbox, when the backend supports one.
    ///
    /// Mirrors the Java `Sandbox implements SandboxFileTransfer` capability probe: backends that
    /// expose a runtime file API (Kubernetes, E2B's envd `/files`) return an adapter, and the
    /// filesystem adapter prefers it over base64-over-exec for paths it accepts. Backends without
    /// a file API keep the default `None`.
    async fn file_transfer(
        &self,
        _handle: &RemoteSandboxHandle,
    ) -> Option<Arc<dyn SandboxFileTransfer>> {
        None
    }

    /// Extra fields the backend wants carried into the persisted sandbox state.
    ///
    /// Mirrors the `*SandboxState` fields a backend updates while stopping (E2B `snapshotIds`):
    /// they have to survive serialization so a later process can still act on them. The default
    /// is empty — most backends keep no stop-time bookkeeping.
    fn state_extra(&self, _handle: &RemoteSandboxHandle) -> BTreeMap<String, String> {
        BTreeMap::new()
    }

    /// Hook run by [`RemoteSandbox::shutdown`] **after** the remote sandbox was destroyed.
    ///
    /// Mirrors the Java `E2bSandbox#shutdown` ordering: the sandbox is killed first and only then
    /// are snapshot templates cleaned up, because E2B keeps templates locked while a sandbox
    /// restored from them is alive. The default does nothing.
    async fn on_shutdown(&self, _handle: &RemoteSandboxHandle) -> SandboxResult<()> {
        Ok(())
    }

    /// Whether this backend supports [`agentscope_harness::agent::sandbox::SandboxReleasePolicy::Retain`].
    ///
    /// Defaults to `false`; a client wrapping a backend that reports `false` is rejected by the
    /// manager when the policy is `Retain`.
    fn supports_retention(&self) -> bool {
        false
    }

    /// Whether a [`connect_sandbox`](Self::connect_sandbox) failure definitively means the remote
    /// sandbox no longer exists (HTTP 404).
    ///
    /// Only such a failure may rebuild the sandbox; a transport failure keeps (and reports) the
    /// existing instance instead of silently replacing it with a fresh one.
    fn is_not_found(&self, err: &SandboxExtensionError) -> bool {
        matches!(err, SandboxExtensionError::Http { status: 404, .. })
    }

    /// Hook run after a **successful** [`connect_sandbox`](Self::connect_sandbox) of an owned
    /// sandbox (a reconnect on `start()`/`resume()`). Backends whose provider requires a fresh
    /// lifetime window on every acquisition renew it here (Java
    /// `OpenSandbox#ensureSandbox`: `connected.renew(Duration.ofSeconds(state`
    /// `sandboxTimeoutSeconds))`, owned state only).
    ///
    /// Returning an error discards the connected handle (`RemoteSandbox` drops it and reports
    /// the error) — the sandbox itself is never killed and never recreated by this failure.
    /// `create_sandbox` is **not** followed by this hook: a new sandbox already receives its
    /// creation timeout. Defaults to a no-op.
    async fn on_reconnected(
        &self,
        _handle: &RemoteSandboxHandle,
        _data: &RemoteSandboxStateData,
    ) -> SandboxResult<()> {
        Ok(())
    }

    /// Post-stop maintenance under `Retain` (Java `Sandbox#onRetained`), for example pruning
    /// snapshots that dropped out of the retention window. Must not destroy the retained instance.
    /// Defaults to a no-op.
    async fn on_retained(&self, _handle: &RemoteSandboxHandle) -> SandboxResult<()> {
        Ok(())
    }

    /// Returns a backend aligned with coordinates persisted in `state`, for backends that store
    /// durable request coordinates there (AgentRun `data_plane_base_url` / mounts, Java
    /// `AgentRunSandboxClient#applyPersistedCoordinates`). The default keeps the current backend.
    fn for_resumed_state(&self, _state: &RemoteSandboxStateData) -> Option<Arc<dyn RemoteBackend>> {
        None
    }

    /// Applies the current call's client options to a resumed state's data (Java
    /// `SandboxClient#resume(state, options)`). Defaults to ignoring them (legacy resume).
    fn apply_resume_options(
        &self,
        _data: &mut RemoteSandboxStateData,
        _options: &SandboxClientOptions,
    ) {
    }
}

/// Converts an exec output into an error when it exited non-zero.
pub fn ensure_output_success(context: &str, output: &RemoteExecOutput) -> SandboxResult<()> {
    crate::workspace::ensure_success(context, &output.to_exec_result())
}

/// Builds the command that tars the workspace root onto stdout, base64-encoded.
pub fn build_tar_base64_command(root: &str) -> String {
    build_tar_base64_command_with_excludes(root, &[])
}

/// Like [`build_tar_base64_command`], inserting shell-quoted `excludes` (for example
/// `--exclude=./mount`) before `-cf`.
pub fn build_tar_base64_command_with_excludes(root: &str, excludes: &[String]) -> String {
    let mut command = String::from("tar ");
    for exclude in excludes {
        command.push_str(&shell_quote(exclude));
        command.push(' ');
    }
    command.push_str("-cf - -C ");
    command.push_str(&shell_quote(root));
    command.push_str(" . | base64 -w0");
    command
}

/// Builds the command that tars the workspace root onto stdout (binary).
pub fn build_tar_command(root: &str) -> String {
    format!("tar -cf - -C {} .", shell_quote(root))
}

/// Splits a base64 string into fixed-size chunks (mirrors the Java loop).
pub fn chunk_base64(encoded: &str, chunk_size: usize) -> Vec<String> {
    if chunk_size == 0 {
        return vec![encoded.to_string()];
    }
    encoded
        .as_bytes()
        .chunks(chunk_size)
        .map(|c| String::from_utf8_lossy(c).into_owned())
        .collect()
}

/// Builds the python one-liner appending one base64 chunk to `path`.
pub fn build_b64_append_script(path: &str, chunk: &str) -> String {
    let path_lit = serde_json::to_string(path).unwrap_or_else(|_| "\"\"".to_string());
    let chunk_lit = serde_json::to_string(chunk).unwrap_or_else(|_| "\"\"".to_string());
    let py = format!("import pathlib; pathlib.Path({path_lit}).open('a').write({chunk_lit})");
    format!("python3 -c {}", shell_quote(&py))
}

/// Builds the python one-liner that decodes `path` and extracts the tar into `target_dir`.
///
/// `target_dir` is created first: hydration runs before the workspace setup script on a fresh
/// sandbox (Java `AgentRunSandbox#doHydrateWorkspace` ordering), so `tar -C` would otherwise fail
/// with `Cannot open: No such file or directory` on the very first restore.
pub fn build_b64_extract_script(target_dir: &str, path: &str) -> String {
    let dir_lit = serde_json::to_string(target_dir).unwrap_or_else(|_| "\".\"".to_string());
    let path_lit = serde_json::to_string(path).unwrap_or_else(|_| "\"\"".to_string());
    let py = format!(
        "import base64,pathlib,subprocess; pathlib.Path({dir_lit}).mkdir(parents=True,exist_ok=True); raw=base64.standard_b64decode(pathlib.Path({path_lit}).read_text()); subprocess.run(['tar','xf','-','-C',{dir_lit}],input=raw,check=True)"
    );
    format!("python3 -c {}", shell_quote(&py))
}

/// Computes a stable hash of the workspace spec used to detect projection changes.
pub fn workspace_projection_hash(spec: &WorkspaceSpec) -> String {
    let serialized = serde_json::to_string(spec).unwrap_or_default();
    format!("{:016x}", short_hash(&serialized))
}

/// Archives `root` from a backend into raw tar bytes via the default `tar | base64` path.
pub async fn persist_tar<B: RemoteBackend + ?Sized>(
    backend: &B,
    handle: &RemoteSandboxHandle,
    root: &str,
) -> SandboxResult<Vec<u8>> {
    persist_tar_with_excludes(backend, handle, root, &[]).await
}

/// Archives `root` into raw tar bytes, passing shell-quoted `excludes` to `tar` (used to skip
/// bind-mounted paths that must not be copied into the workspace snapshot).
pub async fn persist_tar_with_excludes<B: RemoteBackend + ?Sized>(
    backend: &B,
    handle: &RemoteSandboxHandle,
    root: &str,
    excludes: &[String],
) -> SandboxResult<Vec<u8>> {
    use base64::Engine as _;
    let output = backend
        .exec_in(
            handle,
            &build_tar_base64_command_with_excludes(root, excludes),
            None,
            TAR_TIMEOUT_SECONDS,
        )
        .await?;
    ensure_output_success("workspace archive", &output)?;
    let compact: String = output
        .stdout
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    base64::engine::general_purpose::STANDARD
        .decode(compact.as_bytes())
        .map_err(|e| {
            SandboxExtensionError::Runtime(
                SandboxErrorCode::CommandExecutionError,
                format!("failed to decode workspace archive base64: {e}"),
            )
        })
}

/// Restores raw tar bytes into `root` via the default base64 chunk upload + extract path.
pub async fn hydrate_tar<B: RemoteBackend + ?Sized>(
    backend: &B,
    handle: &RemoteSandboxHandle,
    root: &str,
    archive: &[u8],
) -> SandboxResult<()> {
    use base64::Engine as _;
    let encoded = base64::engine::general_purpose::STANDARD.encode(archive);
    let _ = backend
        .exec_in(handle, &format!("rm -f {WS_B64_TMP_PATH}"), None, 30)
        .await?;
    for chunk in chunk_base64(&encoded, B64_CHUNK) {
        let script = build_b64_append_script(WS_B64_TMP_PATH, &chunk);
        let output = backend.exec_in(handle, &script, None, 120).await?;
        ensure_output_success("workspace hydrate chunk", &output)?;
    }
    let extract = build_b64_extract_script(root, WS_B64_TMP_PATH);
    let output = backend
        .exec_in(handle, &extract, None, TAR_TIMEOUT_SECONDS)
        .await?;
    ensure_output_success("workspace hydrate extract", &output)?;
    let _ = backend
        .exec_in(handle, &format!("rm -f {WS_B64_TMP_PATH}"), None, 30)
        .await;
    Ok(())
}

/// Generic harness [`Sandbox`] driving any [`RemoteBackend`].
#[derive(Debug)]
pub struct RemoteSandbox {
    backend: Arc<dyn RemoteBackend>,
    core: RemoteSandboxCore,
    handle: Option<RemoteSandboxHandle>,
    snapshot: Option<Arc<dyn SandboxSnapshot>>,
    /// Native file-transfer adapter for the current handle, refreshed whenever a handle is
    /// (re)established. `None` when the backend has no file API.
    transfer: Option<Arc<dyn SandboxFileTransfer>>,
    /// Whether the most recent `start()` attempt failed (Java `AbstractBaseSandbox#startFailed`).
    /// While set, `stop()` is a no-op so an uninitialized workspace cannot overwrite an existing
    /// snapshot.
    start_failed: AtomicBool,
    /// Remote sandbox id allocated by *this* start attempt (Java `sandboxCreatedDuringStart`):
    /// only this allocation may be destroyed by [`Sandbox::cleanup_after_start_failure`]; a
    /// pre-existing retained instance is never touched.
    created_during_start: Option<String>,
}

impl RemoteSandbox {
    /// Creates a sandbox bound to `backend` with the given state and optional snapshot.
    pub fn new(
        backend: Arc<dyn RemoteBackend>,
        data: RemoteSandboxStateData,
        snapshot: Option<Arc<dyn SandboxSnapshot>>,
    ) -> Self {
        let handle = data
            .sandbox_id
            .as_ref()
            .map(|id| RemoteSandboxHandle::new(id.clone(), data.extra.clone()));
        Self {
            backend,
            core: RemoteSandboxCore::new(data),
            handle,
            snapshot,
            transfer: None,
            start_failed: AtomicBool::new(false),
            created_during_start: None,
        }
    }

    /// Returns the backend name.
    pub fn backend_name(&self) -> &'static str {
        self.backend.backend_name()
    }

    /// Native file-transfer adapter for the live sandbox, when the backend exposes one.
    ///
    /// Mirrors the Java `Sandbox instanceof SandboxFileTransfer` probe used by
    /// `SandboxBackedFilesystem`: callers pass the result to
    /// [`crate::fs_spec::SandboxFilesystemAdapter::with_file_transfer`] so reads/writes inside the
    /// runtime file API's scope skip base64-over-exec. The adapter is refreshed on every
    /// (re)establish of the sandbox handle, so it always targets the live sandbox.
    pub fn file_transfer(&self) -> Option<Arc<dyn SandboxFileTransfer>> {
        self.transfer.clone()
    }

    fn workspace_spec(&self) -> WorkspaceSpec {
        self.core
            .data
            .workspace_spec
            .clone()
            .unwrap_or_else(|| WorkspaceSpec::new(self.core.data.workspace_root.clone()))
    }

    async fn ensure_handle(&mut self) -> Result<&RemoteSandboxHandle> {
        if self.handle.is_none() {
            // Reuse an already-created instance when the backend can find one, so a start that
            // was not preceded by an explicit create never issues a second `CreateSandbox`
            // (Java `AgentRunSandboxClient#resolveOrCreate`).
            let (handle, created) = match self
                .backend
                .reuse_sandbox(&self.core.data.session_id)
                .await?
            {
                Some(handle) => (handle, false),
                None => (
                    self.backend
                        .create_sandbox(&self.core.data.session_id)
                        .await?,
                    true,
                ),
            };
            let created_id = created.then(|| handle.id.clone());
            self.adopt_handle(handle);
            if let Some(id) = created_id {
                self.created_during_start = Some(id);
            }
            self.core.data.workspace_root_ready = false;
            self.core.data.workspace_projection_hash = None;
        } else {
            let current = self
                .handle
                .as_ref()
                .map(|h| h.id.clone())
                .unwrap_or_default();
            match self.backend.connect_sandbox(&current).await {
                Ok(handle) => {
                    // Keep the pre-connect handle so a failed reconnect hook can restore it: the
                    // sandbox id stays connectable (the next start connects again) instead of
                    // falling through to `create_sandbox`.
                    let previous = self.handle.clone();
                    // Adopt the connected handle's refreshed fields (domain, tokens, mount
                    // flags) like Java `applySandboxFields` after connect.
                    self.adopt_handle(handle);
                    if self.core.data.sandbox_owned {
                        // Java `OpenSandbox#ensureSandbox`: a retained sandbox is reused across
                        // calls, so give it a fresh lifetime window on every acquisition. A
                        // failed renew closes the connected handle and surfaces the error; the
                        // sandbox is neither killed nor recreated (Java wraps `connected.close()`
                        // around the renew failure).
                        if let Err(e) = self
                            .backend
                            .on_reconnected(
                                self.handle.as_ref().expect("handle established"),
                                &self.core.data,
                            )
                            .await
                        {
                            // The connected handle is discarded and the previous id-only handle
                            // restored (Java leaves `handle` unassigned while `state.sandboxId`
                            // stays): the next start reconnects to the same sandbox. The sandbox
                            // itself is neither killed nor recreated by this failure.
                            if let Some(transfer) = self.transfer.take() {
                                transfer.close();
                            }
                            self.handle = previous;
                            self.core.sync();
                            return Err(e.into());
                        }
                    }
                }
                // Only a definite not-found (HTTP 404) proves the instance is gone; a transport
                // failure keeps the existing instance and surfaces the error (Java E2B #3413).
                Err(e) if self.backend.is_not_found(&e) => {
                    tracing::warn!(
                        "sandbox[{}] sandbox {current} is gone ({e}); recreating",
                        self.backend.backend_name()
                    );
                    let handle = self
                        .backend
                        .create_sandbox(&self.core.data.session_id)
                        .await?;
                    self.created_during_start = Some(handle.id.clone());
                    self.adopt_handle(handle);
                    self.core.data.workspace_root_ready = false;
                    self.core.data.workspace_projection_hash = None;
                }
                Err(e) => {
                    tracing::warn!(
                        "sandbox[{}] connect to {current} failed ({e}); keeping the existing instance",
                        self.backend.backend_name()
                    );
                    return Err(e.into());
                }
            }
        }
        self.core.sync();
        self.refresh_file_transfer().await;
        Ok(self.handle.as_ref().expect("handle established"))
    }

    /// Rebuilds the native file-transfer adapter from the current handle.
    async fn refresh_file_transfer(&mut self) {
        self.transfer = match self.handle.as_ref() {
            Some(handle) => self.backend.file_transfer(handle).await,
            None => None,
        };
    }

    /// Error reported when an operation runs against a released sandbox handle.
    ///
    /// Mirrors the Java `KubernetesSandbox#requireActiveConnection` (commit `19fdc9e6d`), which
    /// replaced a generic "not started" failure with a dedicated `SANDBOX_CONNECTION_CLOSED`
    /// code and a message naming the backend (`Kubernetes sandbox connection has been closed`).
    fn connection_closed_error(&self) -> Error {
        let backend = self.backend.backend_name();
        // Capitalize the backend name so the Kubernetes message is byte-identical to the Java
        // `SandboxException.SandboxRuntimeException` text.
        let mut chars = backend.chars();
        let name = match chars.next() {
            Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
            None => String::new(),
        };
        SandboxExtensionError::Runtime(
            SandboxErrorCode::ConnectionClosed,
            format!("{name} sandbox connection has been closed"),
        )
        .into()
    }

    fn adopt_handle(&mut self, handle: RemoteSandboxHandle) {
        self.core.data.sandbox_id = Some(handle.id.clone());
        if !handle.extra.is_empty() {
            for (k, v) in &handle.extra {
                self.core.data.extra.insert(k.clone(), v.clone());
            }
        }
        // Backend coordinates learned while creating/connecting the handle (AgentRun data-plane
        // coordinates/mounts) travel with the state as soon as the handle is adopted.
        let backend_extra = self.backend.state_extra(&handle);
        for (k, v) in backend_extra {
            self.core.data.extra.insert(k, v);
        }
        self.handle = Some(handle);
    }

    /// Runs the start sequence: handle preparation, snapshot restore, workspace setup.
    async fn start_workspace(&mut self) -> Result<()> {
        let handle = self.ensure_handle().await?.clone();
        let root = self.core.data.workspace_root.clone();

        let mut restored = false;
        if let Some(snapshot) = self.snapshot.clone() {
            match snapshot.is_restorable().await {
                Ok(true) => {
                    let archive = snapshot.restore().await?;
                    if let Some(new_handle) = self
                        .backend
                        .hydrate_workspace_bytes(&handle, &root, &archive)
                        .await?
                    {
                        // A native snapshot restore materializes a replacement instance owned by
                        // this start (Java `createFromSnapshot`): record it so a failed start
                        // cleans up only the replacement.
                        self.created_during_start = Some(new_handle.id.clone());
                        self.adopt_handle(new_handle);
                        self.refresh_file_transfer().await;
                    }
                    restored = true;
                }
                Ok(false) => {}
                Err(e) => tracing::warn!("sandbox: snapshot restorability check failed: {e}"),
            }
        }

        if !restored {
            let spec = self.workspace_spec();
            let script = build_workspace_setup_script(&spec);
            let output = self.backend.exec_in(&handle, &script, None, 120).await?;
            ensure_output_success("workspace setup", &output)?;
            self.core.data.workspace_projection_hash = Some(workspace_projection_hash(&spec));
        }

        self.core.data.workspace_root_ready = true;
        self.core.running = true;
        self.core.sync();
        Ok(())
    }

    /// Records a `start()` outcome (Java `AbstractBaseSandbox#start`): a failed attempt flags
    /// the startup, clears `running`, and returns the original error unwrapped; `stop()` then
    /// skips snapshot persistence so an uninitialized workspace cannot overwrite an existing
    /// snapshot.
    fn record_start_outcome(&mut self, outcome: Result<()>) -> Result<()> {
        if outcome.is_err() {
            self.start_failed.store(true, Ordering::SeqCst);
            self.core.running = false;
        }
        outcome
    }
}

#[async_trait::async_trait]
impl Sandbox for RemoteSandbox {
    async fn start(&mut self) -> Result<()> {
        self.start_failed.store(false, Ordering::SeqCst);
        self.created_during_start = None;
        let outcome = self.start_workspace().await;
        self.record_start_outcome(outcome)
    }

    async fn stop(&mut self) -> Result<()> {
        // Java `AbstractBaseSandbox#stop`: a failed `start()` leaves the workspace uninitialized;
        // skip the NAS sync/persist so the existing snapshot is not overwritten.
        if self.start_failed.load(Ordering::SeqCst) {
            return Ok(());
        }
        let handle = self
            .handle
            .clone()
            .ok_or_else(|| self.connection_closed_error())?;
        let root = self.core.data.workspace_root.clone();
        let spec = self.workspace_spec();
        let archive = self
            .backend
            .persist_workspace_bytes_for_spec(&handle, &root, &spec)
            .await?;
        if let Some(snapshot) = self.snapshot.clone() {
            snapshot.persist(&archive).await?;
        }
        // Backend bookkeeping produced by the persist (E2B snapshot ids) must reach the serialized
        // state, otherwise the next process cannot converge its retention window (SANDBOX-11).
        for (key, value) in self.backend.state_extra(&handle) {
            self.core.data.extra.insert(key, value);
        }
        self.core.data.workspace_root_ready = true;
        self.core.running = false;
        self.core.sync();
        Ok(())
    }

    async fn shutdown(&mut self) -> Result<()> {
        // Release the native transfer before the handle disappears: a filesystem adapter still
        // holding it then reports `SANDBOX_CONNECTION_CLOSED` instead of talking to a dead
        // sandbox (Java `KubernetesSandbox#requireActiveConnection`, commit `19fdc9e6d`).
        if let Some(transfer) = self.transfer.take() {
            transfer.close();
        }
        if self.core.data.sandbox_owned {
            if let Some(handle) = self.handle.clone() {
                self.backend.kill_sandbox(&handle.id).await?;
                // Java E2bSandbox#shutdown: the kill unlocks the snapshot templates this sandbox
                // was restored from, so the retention pass runs *after* it. Best effort: a failed
                // cleanup never blocks teardown.
                if let Err(e) = self.backend.on_shutdown(&handle).await {
                    tracing::warn!(
                        "sandbox[{}] shutdown hook failed: {e}",
                        self.backend.backend_name()
                    );
                }
            }
        }
        self.handle = None;
        self.core.data.sandbox_id = None;
        self.core.running = false;
        self.core.data.workspace_root_ready = false;
        self.core.sync();
        Ok(())
    }

    fn is_running(&self) -> bool {
        self.core.is_running()
    }

    fn state(&self) -> &SandboxState {
        self.core.state()
    }

    fn is_start_failed(&self) -> bool {
        self.start_failed.load(Ordering::SeqCst)
    }

    async fn on_retained(&mut self) -> Result<()> {
        // Post-stop maintenance (E2B snapshot pruning) on the retained instance; ownership is
        // checked here so a caller-managed sandbox is never pruned.
        if !self.core.data.sandbox_owned {
            return Ok(());
        }
        let Some(handle) = self.handle.clone() else {
            return Ok(());
        };
        self.backend.on_retained(&handle).await?;
        for (key, value) in self.backend.state_extra(&handle) {
            self.core.data.extra.insert(key, value);
        }
        self.core.sync();
        Ok(())
    }

    async fn cleanup_after_start_failure(&mut self) -> Result<()> {
        // Destroy only the instance allocated by this start; a pre-existing retained instance
        // must survive (Java `E2bSandbox#cleanupAfterStartFailure`).
        let created = match self.created_during_start.clone() {
            Some(id) => id,
            None => return Ok(()),
        };
        if !self.core.data.sandbox_owned {
            return Ok(());
        }
        self.backend.kill_sandbox(&created).await?;
        self.created_during_start = None;
        if self.core.data.sandbox_id.as_deref() == Some(created.as_str()) {
            if let Some(transfer) = self.transfer.take() {
                transfer.close();
            }
            self.handle = None;
            self.core.data.sandbox_id = None;
            self.core.data.workspace_root_ready = false;
            self.core.data.workspace_projection_hash = None;
            self.core.running = false;
            self.core.sync();
        }
        Ok(())
    }

    async fn exec(
        &self,
        _runtime_context: Option<&agentscope_core::agent::RuntimeContext>,
        command: &str,
        timeout_seconds: Option<u64>,
    ) -> Result<ExecResult> {
        let handle = self
            .handle
            .as_ref()
            .ok_or_else(|| self.connection_closed_error())?;
        // Java always runs the command inside the workspace root (`AgentRunSandbox#relativeOrAbsoluteCwd`,
        // `E2bSandbox#doExec`, `KubernetesSandbox#doExec`); each backend maps this absolute root
        // onto its own cwd dialect (Daytona strips the leading `/`).
        let root = self.core.data.workspace_root.clone();
        let mut output = self
            .backend
            .exec_in(
                handle,
                command,
                Some(root.as_str()),
                timeout_seconds.unwrap_or(120),
            )
            .await?;
        output.truncate_stdout();
        Ok(output.to_exec_result())
    }

    async fn persist_workspace(&self) -> Result<Vec<u8>> {
        let handle = self
            .handle
            .as_ref()
            .ok_or_else(|| self.connection_closed_error())?;
        let root = self.core.data.workspace_root.clone();
        let spec = self.workspace_spec();
        Ok(self
            .backend
            .persist_workspace_bytes_for_spec(handle, &root, &spec)
            .await?)
    }

    async fn hydrate_workspace(&self, archive: &[u8]) -> Result<()> {
        let handle = self
            .handle
            .as_ref()
            .ok_or_else(|| self.connection_closed_error())?;
        let root = self.core.data.workspace_root.clone();
        let _ = self
            .backend
            .hydrate_workspace_bytes(handle, &root, archive)
            .await?;
        Ok(())
    }
}

/// Generic harness [`SandboxClient`] factory for any [`RemoteBackend`].
#[derive(Debug)]
pub struct RemoteSandboxClient {
    backend: Arc<dyn RemoteBackend>,
    snapshot_spec: Option<Arc<dyn SandboxSnapshotSpec>>,
}

impl RemoteSandboxClient {
    /// Creates a client for the given backend.
    pub fn new(backend: Arc<dyn RemoteBackend>) -> Self {
        Self {
            backend,
            snapshot_spec: None,
        }
    }

    /// Attaches a default snapshot spec applied when `create` receives none.
    pub fn with_snapshot_spec(mut self, spec: Arc<dyn SandboxSnapshotSpec>) -> Self {
        self.snapshot_spec = Some(spec);
        self
    }

    /// Returns the backend discriminator.
    pub fn backend_name(&self) -> &'static str {
        self.backend.backend_name()
    }

    /// Rebuilds the runtime snapshot handle for a resumed session.
    ///
    /// Mirrors the Java `KubernetesSandboxClient#deserializeState(String,
    /// SandboxSnapshotSpec)`: the persisted state only carries the snapshot *identity*
    /// (Rust `SandboxSnapshotRef` is a pure identity, Java's `RemoteSandboxSnapshot` even
    /// carries a live client), so the client's snapshot spec turns that identity back into a
    /// snapshot bound to this process while keeping the persisted archive id. Without a spec the
    /// identity cannot be rebound, and `start()` falls back to re-projecting the workspace —
    /// exactly what "no snapshot" means.
    fn rebind_snapshot(
        &self,
        data: &RemoteSandboxStateData,
    ) -> Result<Option<Arc<dyn SandboxSnapshot>>> {
        let Some(reference) = data.snapshot.as_ref() else {
            return Ok(None);
        };
        let id = match reference {
            SandboxSnapshotRef::Noop => return Ok(None),
            SandboxSnapshotRef::Local { id } | SandboxSnapshotRef::Remote { id } => id.clone(),
        };
        match self.snapshot_spec.as_deref() {
            Some(spec) => Ok(Some(spec.build(&id)?)),
            None => {
                tracing::warn!(
                    "sandbox: persisted snapshot {} cannot be rebound without a snapshot spec; \
                     the workspace will be re-projected",
                    id
                );
                Ok(None)
            }
        }
    }
}

/// Trims trailing separators while keeping a filesystem root intact (`"/"` stays `"/"`).
pub(crate) fn trim_root(root: &str) -> String {
    let mut trimmed = root.replace('\\', "/");
    while trimmed.len() > 1 && trimmed.ends_with('/') {
        trimmed.pop();
    }
    trimmed
}

/// Resolves the effective in-sandbox workspace root.
///
/// An explicit [`WorkspaceSpec::root`] wins over the backend default, so the shell never runs in
/// a different directory than the one the manifest was materialized into (Java
/// `E2bSandboxClient#resolveWorkspaceRoot`, commits `6ff7590af` / `c8875287f`). An unset root
/// (`""`) keeps the backend root.
fn resolve_workspace_root(workspace_spec: &WorkspaceSpec, fallback: &str) -> String {
    let root = trim_root(&workspace_spec.root.to_string_lossy());
    if root.is_empty() {
        trim_root(fallback)
    } else {
        root
    }
}

#[async_trait::async_trait]
impl SandboxClient for RemoteSandboxClient {
    async fn create(
        &self,
        workspace_spec: &WorkspaceSpec,
        snapshot_spec: Option<&dyn SandboxSnapshotSpec>,
        _options: Option<&SandboxClientOptions>,
    ) -> Result<Box<dyn Sandbox>> {
        let session_id = uuid::Uuid::new_v4().to_string();
        let spec = snapshot_spec.or(self.snapshot_spec.as_deref());
        let snapshot = match spec {
            Some(spec) => Some(spec.build(&session_id)?),
            None => None,
        };
        // Align the manifest with the execution root (a copy: the caller's spec is never mutated).
        let workspace_root = resolve_workspace_root(workspace_spec, self.backend.workspace_root());
        let mut aligned_spec = workspace_spec.clone();
        aligned_spec.root = PathBuf::from(&workspace_root);
        let data = RemoteSandboxStateData {
            session_id,
            backend: self.backend.backend_name().to_string(),
            sandbox_id: None,
            endpoint: self.backend.endpoint_base(),
            token: None,
            workspace_root,
            sandbox_owned: true,
            workspace_root_ready: false,
            workspace_projection_hash: None,
            extra: BTreeMap::new(),
            workspace_spec: Some(aligned_spec),
            // Record the identity so a persisted state can be cascaded back to the snapshot
            // (MONGODB `cascadeDeleteSnapshots` reads exactly this field).
            snapshot: snapshot
                .as_ref()
                .map(|s| SandboxSnapshotRef::from_snapshot(s.as_ref())),
        };
        Ok(Box::new(RemoteSandbox::new(
            self.backend.clone(),
            data,
            snapshot,
        )))
    }

    async fn resume(&self, state: &SandboxState) -> Result<Box<dyn Sandbox>> {
        self.resume_with_options(state, None).await
    }

    async fn resume_with_options(
        &self,
        state: &SandboxState,
        options: Option<&SandboxClientOptions>,
    ) -> Result<Box<dyn Sandbox>> {
        let mut data = RemoteSandboxStateData::from_harness_state(state)?;
        if let Some(options) = options {
            // Java `SandboxClient#resume(state, options)`: the current call's options are merged
            // over the persisted state (Kubernetes). Backends without per-call options ignore
            // them; a `None` keeps the legacy single-argument resume behavior.
            self.backend.apply_resume_options(&mut data, options);
        }
        // The saved execution directory stays authoritative: older states may still carry a
        // manifest root that disagrees, so align the manifest instead of relocating a live
        // workspace (Java `E2bSandbox#alignWorkspaceRoot`, commit `6ff7590af`).
        if let Some(spec) = data.workspace_spec.as_mut() {
            spec.root = PathBuf::from(&data.workspace_root);
        }
        // SANDBOX-04: the persisted state only carries the snapshot identity, so the spec has to
        // re-bind it here — otherwise a resumed session silently loses snapshot restore (the
        // Java `deserializeState(json, snapshotSpec)` override exists for the same reason).
        let snapshot = self.rebind_snapshot(&data)?;
        // Backends that persist request coordinates in the state (AgentRun) rebuild an aligned
        // backend view for this resume; the client itself stays reusable for other states.
        let backend = self
            .backend
            .for_resumed_state(&data)
            .unwrap_or_else(|| self.backend.clone());
        Ok(Box::new(RemoteSandbox::new(backend, data, snapshot)))
    }

    async fn delete(&self, sandbox: &dyn Sandbox) -> Result<()> {
        // Explicit deletion destroys an owned remote allocation without persisting a final
        // workspace snapshot (Java `KubernetesSandboxClient#delete` → `shutdown`, not `close`).
        // Failures propagate and the caller's state keeps the sandbox id for a retry.
        let data = RemoteSandboxStateData::from_harness_state(sandbox.state())?;
        if !data.sandbox_owned {
            return Ok(());
        }
        let id = match data
            .sandbox_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            Some(id) => id.to_string(),
            None => return Ok(()),
        };
        self.backend.kill_sandbox(&id).await?;
        // Same post-kill hook as `RemoteSandbox::shutdown` (Java `E2bSandbox#shutdown`): the
        // kill unlocks snapshot templates, so the backend cleanup (E2B retention pass) runs
        // afterwards. Best effort: a failed hook never turns a successful delete into an error.
        let handle = RemoteSandboxHandle::new(id, data.extra);
        if let Err(e) = self.backend.on_shutdown(&handle).await {
            tracing::warn!(
                "sandbox[{}] delete shutdown hook failed: {e}",
                self.backend.backend_name()
            );
        }
        Ok(())
    }

    fn supports_retention(&self) -> bool {
        self.backend.supports_retention()
    }

    fn serialize_state(&self, state: &SandboxState) -> Result<String> {
        serde_json::to_string(state).map_err(Error::from)
    }

    fn deserialize_state(&self, json: &str) -> Result<SandboxState> {
        serde_json::from_str(json).map_err(Error::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentscope_harness::agent::sandbox::RemoteSnapshotSpec;
    use std::sync::Mutex;

    fn sample_data() -> RemoteSandboxStateData {
        let mut extra = BTreeMap::new();
        extra.insert("template_id".to_string(), "base".to_string());
        RemoteSandboxStateData {
            session_id: "sess-1".to_string(),
            backend: "e2b".to_string(),
            sandbox_id: Some("sbx-1".to_string()),
            endpoint: "https://api.e2b.app".to_string(),
            token: Some("tok".to_string()),
            workspace_root: "/home/user".to_string(),
            sandbox_owned: true,
            workspace_root_ready: true,
            workspace_projection_hash: Some("abc".to_string()),
            extra,
            workspace_spec: Some(WorkspaceSpec::new("/home/user").with_file("a.txt", "hi")),
            snapshot: None,
        }
    }

    #[test]
    fn state_projects_into_remote_variant() {
        let data = sample_data();
        let state = data.to_harness_state();
        match &state {
            SandboxState::Remote(remote) => {
                assert_eq!(remote.session_id, "sess-1");
                assert_eq!(remote.endpoint, "https://api.e2b.app");
                assert_eq!(remote.token.as_deref(), Some("tok"));
                assert!(remote.workspace_root_ready);
                assert_eq!(
                    remote
                        .metadata
                        .get(BACKEND_METADATA_KEY)
                        .map(String::as_str),
                    Some("e2b")
                );
                // The remote sandbox id is persisted so `resume` can reconnect (SANDBOX-03).
                assert_eq!(
                    remote
                        .metadata
                        .get(SANDBOX_ID_METADATA_KEY)
                        .map(String::as_str),
                    Some("sbx-1")
                );
            }
            other => panic!("expected remote state, got {other:?}"),
        }
    }

    #[test]
    fn state_round_trips_through_harness() {
        let data = sample_data();
        let state = data.to_harness_state();
        let restored = RemoteSandboxStateData::from_harness_state(&state).unwrap();
        assert_eq!(restored.backend, "e2b");
        assert_eq!(restored.workspace_root, "/home/user");
        assert_eq!(
            restored.extra.get("template_id").map(String::as_str),
            Some("base")
        );
        assert!(restored.workspace_spec.is_some());
        assert_eq!(restored.session_id, "sess-1");
    }

    #[test]
    fn state_rejects_non_remote_variants() {
        let local = SandboxState::Local(agentscope_harness::agent::sandbox::LocalSandboxState {
            session_id: "l".to_string(),
            temp_dir: "/tmp/l".to_string(),
            workspace_root_ready: false,
            workspace_projection_hash: None,
            metadata: Default::default(),
            snapshot: None,
        });
        assert!(RemoteSandboxStateData::from_harness_state(&local).is_err());
    }

    #[test]
    fn base64_chunks_cover_input() {
        let chunks = chunk_base64("abcdefg", 3);
        assert_eq!(chunks, vec!["abc", "def", "g"]);
        assert_eq!(chunks.concat(), "abcdefg");
    }

    #[test]
    fn append_and_extract_scripts_are_well_formed() {
        let append = build_b64_append_script("/tmp/x.b64", "QUJD");
        assert!(append.starts_with("python3 -c "));
        assert!(append.contains("/tmp/x.b64"));
        assert!(append.contains("QUJD"));
        let extract = build_b64_extract_script("/workspace", "/tmp/x.b64");
        assert!(extract.contains("standard_b64decode"));
        assert!(extract.contains("/workspace"));
        // #2216: the extraction target must exist before `tar -C` runs, because hydrate happens
        // before the workspace setup script on a fresh sandbox.
        assert!(
            extract.contains("mkdir(parents=True,exist_ok=True)"),
            "extract must create the target dir first: {extract}"
        );
    }

    #[test]
    fn tar_command_quotes_root() {
        assert_eq!(
            build_tar_base64_command("/home/user"),
            "tar -cf - -C /home/user . | base64 -w0"
        );
        assert!(build_tar_command("/with space").contains("'/with space'"));
    }

    #[test]
    fn projection_hash_is_stable() {
        let spec = WorkspaceSpec::new("/workspace").with_file("a", "b");
        assert_eq!(
            workspace_projection_hash(&spec),
            workspace_projection_hash(&spec)
        );
        let other = WorkspaceSpec::new("/workspace").with_file("a", "c");
        assert_ne!(
            workspace_projection_hash(&spec),
            workspace_projection_hash(&other)
        );
    }

    #[test]
    fn exec_output_stdout_is_budgeted_at_512_kib() {
        // Java `AgentRunSandbox#doExec` / `DaytonaSandbox#doExec`: 600 KiB stdout is cut to the
        // budget and flagged, stderr is forwarded verbatim.
        let mut output = RemoteExecOutput::new(0, "x".repeat(600 * 1024), "err".to_string());
        output.truncate_stdout();
        assert!(output.truncated);
        assert_eq!(output.stdout.len(), OUTPUT_TRUNCATE_BYTES);
        assert_eq!(output.stderr, "err");

        // Java flags `>=` the budget, so exactly-at-budget output is truncated without dropping
        // a byte.
        let mut at_budget =
            RemoteExecOutput::new(0, "y".repeat(OUTPUT_TRUNCATE_BYTES), String::new());
        at_budget.truncate_stdout();
        assert!(at_budget.truncated);
        assert_eq!(at_budget.stdout.len(), OUTPUT_TRUNCATE_BYTES);

        // Under the budget nothing changes.
        let mut small = RemoteExecOutput::new(0, "hi".to_string(), String::new());
        small.truncate_stdout();
        assert!(!small.truncated);
        assert_eq!(small.stdout, "hi");
    }

    #[test]
    fn truncate_utf8_bytes_keeps_code_points_whole() {
        let accented = "ééé"; // 2 bytes per code point
        assert_eq!(truncate_utf8_bytes(accented.as_bytes(), 3), "é".as_bytes());
        assert_eq!(truncate_utf8_bytes(accented.as_bytes(), 1), b"" as &[u8]);
        assert_eq!(truncate_utf8_bytes(b"abc", 10), b"abc");

        // A budget landing inside an emoji (4 bytes) must not leave a partial code point.
        let mut output = RemoteExecOutput::new(
            0,
            format!("{}🚀", "a".repeat(OUTPUT_TRUNCATE_BYTES - 1)),
            String::new(),
        );
        output.truncate_stdout();
        assert!(output.truncated);
        assert_eq!(output.stdout.len(), OUTPUT_TRUNCATE_BYTES - 1);
        assert!(output.stdout.chars().all(|c| c == 'a'));
    }

    #[test]
    fn exec_output_converts_to_harness_result() {
        let out = RemoteExecOutput::new(3, "o".into(), "e".into());
        let result = out.to_exec_result();
        assert_eq!(result.exit_code, 3);
        assert_eq!(result.combined_output(), "o\ne");
        assert!(ensure_output_success("ctx", &out).is_err());
        let ok = RemoteExecOutput::new(0, "ok".into(), String::new());
        assert!(ensure_output_success("ctx", &ok).is_ok());
    }

    // A minimal in-memory backend used to exercise the generic `Sandbox` lifecycle offline.
    /// Archive bytes the fake backend hands out for `tar | base64`, and hydrates back.
    const FAKE_ARCHIVE: &[u8] = b"fake-tar-archive";

    #[derive(Debug)]
    struct FakeBackend {
        commands: Mutex<Vec<String>>,
        alive: Mutex<bool>,
        native_transfer: bool,
        /// Number of `create_sandbox` calls, so tests can prove `resume` does not recreate.
        creates: Mutex<usize>,
        /// `cwd` passed by each `exec_in` call, so tests can pin the workspace-root default.
        cwds: Mutex<Vec<Option<String>>>,
    }

    /// Stand-in native file-transfer adapter (see the harness-gap note in `kubernetes_files`).
    #[derive(Debug)]
    struct StubTransfer;

    #[async_trait::async_trait]
    impl crate::kubernetes_files::SandboxFileTransfer for StubTransfer {
        fn supports_file_transfer(&self, _absolute_path: &str) -> bool {
            true
        }
        async fn upload_file(&self, _absolute_path: &str, _content: &[u8]) -> SandboxResult<()> {
            Ok(())
        }
        async fn download_file(&self, _absolute_path: &str) -> SandboxResult<Vec<u8>> {
            Ok(Vec::new())
        }
    }

    #[async_trait::async_trait]
    impl RemoteBackend for FakeBackend {
        fn backend_name(&self) -> &'static str {
            "fake"
        }
        fn endpoint_base(&self) -> String {
            "memory://fake".to_string()
        }
        fn workspace_root(&self) -> &str {
            "/workspace"
        }
        async fn create_sandbox(&self, _session_id: &str) -> SandboxResult<RemoteSandboxHandle> {
            *self.alive.lock().unwrap() = true;
            *self.creates.lock().unwrap() += 1;
            Ok(RemoteSandboxHandle::new("fake-1", BTreeMap::new()))
        }
        async fn connect_sandbox(&self, sandbox_id: &str) -> SandboxResult<RemoteSandboxHandle> {
            if *self.alive.lock().unwrap() {
                Ok(RemoteSandboxHandle::new(sandbox_id, BTreeMap::new()))
            } else {
                Err(SandboxExtensionError::Transport("dead".into()))
            }
        }
        async fn kill_sandbox(&self, _sandbox_id: &str) -> SandboxResult<()> {
            *self.alive.lock().unwrap() = false;
            Ok(())
        }
        async fn file_transfer(
            &self,
            _handle: &RemoteSandboxHandle,
        ) -> Option<Arc<dyn crate::kubernetes_files::SandboxFileTransfer>> {
            self.native_transfer
                .then(|| Arc::new(StubTransfer) as Arc<_>)
        }
        async fn exec_in(
            &self,
            _handle: &RemoteSandboxHandle,
            command: &str,
            cwd: Option<&str>,
            _timeout_seconds: u64,
        ) -> SandboxResult<RemoteExecOutput> {
            self.cwds.lock().unwrap().push(cwd.map(str::to_string));
            self.commands.lock().unwrap().push(command.to_string());
            // Emulate `tar | base64` with a real archive so `stop` -> snapshot.persist and a later
            // `start` -> snapshot.restore carry bytes instead of an empty stream.
            if command.contains("base64 -w0") {
                use base64::Engine as _;
                let encoded = base64::engine::general_purpose::STANDARD.encode(FAKE_ARCHIVE);
                return Ok(RemoteExecOutput::new(0, encoded, String::new()));
            }
            Ok(RemoteExecOutput::new(0, String::new(), String::new()))
        }
    }

    /// Backend whose only job is proving `start` adopts a reusable instance (#2070).
    #[derive(Debug)]
    struct ReuseBackend {
        creates: Mutex<usize>,
    }

    #[async_trait::async_trait]
    impl RemoteBackend for ReuseBackend {
        fn backend_name(&self) -> &'static str {
            "reuse"
        }
        fn endpoint_base(&self) -> String {
            "memory://reuse".to_string()
        }
        fn workspace_root(&self) -> &str {
            "/workspace"
        }
        async fn create_sandbox(&self, _session_id: &str) -> SandboxResult<RemoteSandboxHandle> {
            *self.creates.lock().unwrap() += 1;
            Ok(RemoteSandboxHandle::new("created", BTreeMap::new()))
        }
        async fn reuse_sandbox(
            &self,
            _session_id: &str,
        ) -> SandboxResult<Option<RemoteSandboxHandle>> {
            Ok(Some(RemoteSandboxHandle::new("reused", BTreeMap::new())))
        }
        async fn connect_sandbox(&self, sandbox_id: &str) -> SandboxResult<RemoteSandboxHandle> {
            Ok(RemoteSandboxHandle::new(sandbox_id, BTreeMap::new()))
        }
        async fn kill_sandbox(&self, _sandbox_id: &str) -> SandboxResult<()> {
            Ok(())
        }
        async fn exec_in(
            &self,
            _handle: &RemoteSandboxHandle,
            _command: &str,
            _cwd: Option<&str>,
            _timeout_seconds: u64,
        ) -> SandboxResult<RemoteExecOutput> {
            Ok(RemoteExecOutput::new(0, String::new(), String::new()))
        }
    }

    #[tokio::test]
    async fn start_adopts_a_reusable_sandbox_instead_of_creating_one() {
        let backend = Arc::new(ReuseBackend {
            creates: Mutex::new(0),
        });
        let client = RemoteSandboxClient::new(backend.clone());
        let mut sandbox = client
            .create(&WorkspaceSpec::new("/workspace"), None, None)
            .await
            .unwrap();
        sandbox.start().await.unwrap();
        assert_eq!(
            *backend.creates.lock().unwrap(),
            0,
            "the live instance is adopted, never re-created"
        );
        assert!(sandbox.is_running());
    }

    #[tokio::test]
    async fn lifecycle_start_exec_stop_shutdown() {
        let backend = Arc::new(FakeBackend {
            commands: Mutex::new(Vec::new()),
            alive: Mutex::new(false),
            native_transfer: false,
            creates: Mutex::new(0),
            cwds: Mutex::new(Vec::new()),
        });
        let client = RemoteSandboxClient::new(backend.clone());
        let spec = WorkspaceSpec::new("/workspace").with_file("README.md", "hi");
        let mut sandbox = client.create(&spec, None, None).await.unwrap();
        assert!(!sandbox.is_running());
        sandbox.start().await.unwrap();
        assert!(sandbox.is_running());
        assert_eq!(sandbox.state().session_id(), sandbox.state().session_id());
        let result = sandbox.exec(None, "echo hi", Some(5)).await.unwrap();
        assert_eq!(result.exit_code, 0);
        sandbox.stop().await.unwrap();
        assert!(!sandbox.is_running());
        sandbox.shutdown().await.unwrap();
        assert!(!*backend.alive.lock().unwrap());
        let recorded = backend.commands.lock().unwrap().clone();
        assert!(recorded.iter().any(|c| c.contains("mkdir -p /workspace")));
        assert!(recorded.iter().any(|c| c.contains("echo hi")));
    }

    #[tokio::test]
    async fn create_records_snapshot_identity_in_state() {
        #[derive(Debug)]
        struct FakeRemoteSnapshotClient;

        #[async_trait::async_trait]
        impl agentscope_harness::agent::sandbox::RemoteSnapshotClient for FakeRemoteSnapshotClient {
            async fn upload(&self, _snapshot_id: &str, _data: &[u8]) -> Result<()> {
                Ok(())
            }
            async fn download(&self, _snapshot_id: &str) -> Result<Vec<u8>> {
                Ok(Vec::new())
            }
            async fn exists(&self, _snapshot_id: &str) -> Result<bool> {
                Ok(false)
            }
        }

        let backend = Arc::new(FakeBackend {
            commands: Mutex::new(Vec::new()),
            alive: Mutex::new(false),
            native_transfer: false,
            creates: Mutex::new(0),
            cwds: Mutex::new(Vec::new()),
        });
        let client = RemoteSandboxClient::new(backend).with_snapshot_spec(Arc::new(
            agentscope_harness::agent::sandbox::RemoteSnapshotSpec::new(Arc::new(
                FakeRemoteSnapshotClient,
            )),
        ));
        let spec = WorkspaceSpec::new("/workspace");
        let sandbox = client.create(&spec, None, None).await.unwrap();

        let state = sandbox.state();
        let snapshot_id = match state.snapshot() {
            Some(SandboxSnapshotRef::Remote { id }) => id.clone(),
            other => panic!("expected a remote snapshot ref, got {other:?}"),
        };
        assert_eq!(snapshot_id, state.session_id());

        // The typed carrier round-trips the identity, so a persisted state keeps it.
        let data = RemoteSandboxStateData::from_harness_state(&state).unwrap();
        assert_eq!(data.snapshot, state.snapshot().cloned());
        assert_eq!(
            data.to_harness_state().snapshot(),
            state.snapshot().cloned().as_ref()
        );
    }

    #[tokio::test]
    async fn resume_reads_remote_state() {
        let backend = Arc::new(FakeBackend {
            commands: Mutex::new(Vec::new()),
            alive: Mutex::new(true),
            native_transfer: false,
            creates: Mutex::new(0),
            cwds: Mutex::new(Vec::new()),
        });
        let client = RemoteSandboxClient::new(backend);
        let state = sample_data().to_harness_state();
        let sandbox = client.resume(&state).await.unwrap();
        assert_eq!(sandbox.state().session_id(), "sess-1");
    }

    #[tokio::test]
    async fn serialize_state_round_trips() {
        let backend = Arc::new(FakeBackend {
            commands: Mutex::new(Vec::new()),
            alive: Mutex::new(false),
            native_transfer: false,
            creates: Mutex::new(0),
            cwds: Mutex::new(Vec::new()),
        });
        let client = RemoteSandboxClient::new(backend.clone());

        // 1. Create + start so a live remote sandbox (and thus its id) exists.
        let spec = WorkspaceSpec::new("/workspace").with_file("a.txt", "hi");
        let mut sandbox = client.create(&spec, None, None).await.unwrap();
        sandbox.start().await.unwrap();
        assert_eq!(*backend.creates.lock().unwrap(), 1, "start creates once");

        // 2. Persist and restore through the harness (de)serializer.
        let json = client.serialize_state(sandbox.state()).unwrap();
        let parsed = client.deserialize_state(&json).unwrap();
        assert_eq!(parsed.session_id(), sandbox.state().session_id());
        let persisted_id = match &parsed {
            SandboxState::Remote(remote) => remote
                .metadata
                .get(SANDBOX_ID_METADATA_KEY)
                .cloned()
                .expect("the remote sandbox id is persisted in the state metadata"),
            other => panic!("expected a remote state, got {other:?}"),
        };
        assert_eq!(persisted_id, "fake-1");

        // 3. `resume` must reconnect to that id instead of creating a second sandbox.
        let mut resumed = client.resume(&parsed).await.unwrap();
        match resumed.state() {
            SandboxState::Remote(remote) => assert_eq!(
                remote
                    .metadata
                    .get(SANDBOX_ID_METADATA_KEY)
                    .map(String::as_str),
                Some("fake-1")
            ),
            other => panic!("expected a remote state, got {other:?}"),
        }
        resumed.start().await.unwrap();
        assert_eq!(
            *backend.creates.lock().unwrap(),
            1,
            "resume must not call create_sandbox"
        );
    }

    #[tokio::test]
    async fn exec_runs_inside_the_workspace_root() {
        let backend = Arc::new(FakeBackend {
            commands: Mutex::new(Vec::new()),
            alive: Mutex::new(false),
            native_transfer: false,
            creates: Mutex::new(0),
            cwds: Mutex::new(Vec::new()),
        });
        let client = RemoteSandboxClient::new(backend.clone());
        let spec = WorkspaceSpec::new("/workspace");
        let mut sandbox = client.create(&spec, None, None).await.unwrap();
        sandbox.start().await.unwrap();
        sandbox.exec(None, "ls", Some(5)).await.unwrap();

        let cwds = backend.cwds.lock().unwrap().clone();
        assert_eq!(
            cwds.last().cloned().flatten().as_deref(),
            Some("/workspace"),
            "exec runs inside the workspace root (Java doExec)"
        );
        assert!(
            cwds[..cwds.len() - 1].iter().all(Option::is_none),
            "internal projection/archive commands keep absolute paths and no cwd"
        );
    }

    #[tokio::test]
    async fn create_follows_the_workspace_spec_root() {
        let backend = Arc::new(FakeBackend {
            commands: Mutex::new(Vec::new()),
            alive: Mutex::new(false),
            native_transfer: false,
            creates: Mutex::new(0),
            cwds: Mutex::new(Vec::new()),
        });
        let client = RemoteSandboxClient::new(backend.clone());
        // The backend default root is `/workspace`; the caller's manifest root must win for both
        // the materialized layout and the shell (Java `E2bSandboxClient#resolveWorkspaceRoot`).
        let spec = WorkspaceSpec::new("/srv/ws/").with_file("a.txt", "hi");
        let mut sandbox = client.create(&spec, None, None).await.unwrap();
        sandbox.start().await.unwrap();
        sandbox.exec(None, "ls", Some(5)).await.unwrap();

        let commands = backend.commands.lock().unwrap().clone();
        assert!(
            commands.iter().any(|c| c.contains("mkdir -p /srv/ws")),
            "the manifest is materialized under the resolved root: {commands:?}"
        );
        let cwds = backend.cwds.lock().unwrap().clone();
        assert_eq!(
            cwds.last().cloned().flatten().as_deref(),
            Some("/srv/ws"),
            "exec runs inside the caller's workspace root"
        );

        let data = RemoteSandboxStateData::from_harness_state(sandbox.state()).unwrap();
        assert_eq!(data.workspace_root, "/srv/ws");
        assert_eq!(
            data.workspace_spec.unwrap().root,
            PathBuf::from("/srv/ws"),
            "the persisted manifest root is aligned with the execution root"
        );
        assert_eq!(
            spec.root,
            PathBuf::from("/srv/ws/"),
            "the caller's spec is copied, never mutated"
        );
    }

    #[tokio::test]
    async fn create_without_a_spec_root_keeps_the_backend_root() {
        let backend = Arc::new(FakeBackend {
            commands: Mutex::new(Vec::new()),
            alive: Mutex::new(false),
            native_transfer: false,
            creates: Mutex::new(0),
            cwds: Mutex::new(Vec::new()),
        });
        let client = RemoteSandboxClient::new(backend.clone());
        let spec = WorkspaceSpec::default().with_file("a.txt", "hi");
        let mut sandbox = client.create(&spec, None, None).await.unwrap();
        sandbox.start().await.unwrap();

        assert!(backend
            .commands
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.contains("mkdir -p /workspace")));
        let data = RemoteSandboxStateData::from_harness_state(sandbox.state()).unwrap();
        assert_eq!(data.workspace_root, "/workspace");
        assert_eq!(
            data.workspace_spec.unwrap().root,
            PathBuf::from("/workspace")
        );
    }

    #[tokio::test]
    async fn resume_keeps_the_saved_execution_root_and_aligns_the_manifest() {
        let mut data = sample_data();
        data.workspace_root = "/saved/exec".to_string();
        // Legacy manifest still points at the upstream default.
        data.workspace_spec = Some(WorkspaceSpec::new("/workspace").with_file("a.txt", "hi"));
        let state = data.to_harness_state();

        let backend = Arc::new(FakeBackend {
            commands: Mutex::new(Vec::new()),
            alive: Mutex::new(true),
            native_transfer: false,
            creates: Mutex::new(0),
            cwds: Mutex::new(Vec::new()),
        });
        let client = RemoteSandboxClient::new(backend.clone());
        let mut sandbox = client.resume(&state).await.unwrap();
        sandbox.start().await.unwrap();
        sandbox.exec(None, "ls", Some(5)).await.unwrap();

        let commands = backend.commands.lock().unwrap().clone();
        assert!(
            commands.iter().any(|c| c.contains("mkdir -p /saved/exec")),
            "setup happens under the saved execution root: {commands:?}"
        );
        let cwds = backend.cwds.lock().unwrap().clone();
        assert_eq!(
            cwds.last().cloned().flatten().as_deref(),
            Some("/saved/exec"),
            "resuming must not relocate the workspace"
        );
        let resumed = RemoteSandboxStateData::from_harness_state(sandbox.state()).unwrap();
        assert_eq!(
            resumed.workspace_spec.unwrap().root,
            PathBuf::from("/saved/exec")
        );
    }

    #[tokio::test]
    async fn close_stops_and_destroys_the_owned_sandbox() {
        let backend = Arc::new(FakeBackend {
            commands: Mutex::new(Vec::new()),
            alive: Mutex::new(false),
            native_transfer: false,
            creates: Mutex::new(0),
            cwds: Mutex::new(Vec::new()),
        });
        let client = RemoteSandboxClient::new(backend.clone());
        let spec = WorkspaceSpec::new("/workspace").with_file("a.txt", "hi");
        let mut sandbox = client.create(&spec, None, None).await.unwrap();
        sandbox.start().await.unwrap();
        assert!(
            *backend.alive.lock().unwrap(),
            "start creates the remote sandbox"
        );

        // `Sandbox::close` = stop (archive the workspace) + shutdown (kill the remote sandbox).
        // This is what harness `SandboxManager::release` calls for self-managed sandboxes
        // (SANDBOX-09), so the remote sandbox cannot outlive the release.
        sandbox.close().await.unwrap();
        assert!(!sandbox.is_running());
        assert!(
            !*backend.alive.lock().unwrap(),
            "close must destroy the owned remote sandbox"
        );
        assert!(backend
            .commands
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.contains("base64 -w0")));
    }

    #[test]
    fn resume_recovers_the_sandbox_id_from_backend_extras() {
        // States persisted before the metadata key existed only carried the id inside the
        // backend extras (Kubernetes `claim_name`, E2B `sandbox_id`).
        let state_with = |extra: BTreeMap<String, String>| {
            let mut metadata = HashMap::new();
            metadata.insert(BACKEND_METADATA_KEY.to_string(), "kubernetes".to_string());
            metadata.insert(
                EXTRA_METADATA_KEY.to_string(),
                serde_json::to_string(&extra).unwrap(),
            );
            SandboxState::Remote(RemoteSandboxState {
                session_id: "sess-7".to_string(),
                endpoint: "memory://fake".to_string(),
                token: None,
                workspace_root_ready: false,
                workspace_projection_hash: None,
                metadata,
                snapshot: None,
            })
        };

        for (key, value) in [("claim_name", "claim-7"), ("sandbox_id", "sbx-7")] {
            let mut extra = BTreeMap::new();
            extra.insert(key.to_string(), value.to_string());
            let data = RemoteSandboxStateData::from_harness_state(&state_with(extra)).unwrap();
            assert_eq!(
                data.sandbox_id.as_deref(),
                Some(value),
                "fallback key {key}"
            );
            // The recovered id is promoted into the dedicated metadata key on re-projection.
            match data.to_harness_state() {
                SandboxState::Remote(remote) => assert_eq!(
                    remote
                        .metadata
                        .get(SANDBOX_ID_METADATA_KEY)
                        .map(String::as_str),
                    Some(value)
                ),
                other => panic!("expected a remote state, got {other:?}"),
            }
        }

        // A state with no id anywhere still falls back to creating a sandbox.
        let data =
            RemoteSandboxStateData::from_harness_state(&state_with(BTreeMap::new())).unwrap();
        assert!(data.sandbox_id.is_none());
    }

    #[tokio::test]
    async fn native_file_transfer_is_published_after_the_handle_is_established() {
        let backend = Arc::new(FakeBackend {
            commands: Mutex::new(Vec::new()),
            alive: Mutex::new(true),
            native_transfer: true,
            creates: Mutex::new(0),
            cwds: Mutex::new(Vec::new()),
        });
        let mut sandbox = RemoteSandbox::new(backend.clone(), sample_data(), None);
        // The adapter is refreshed in `ensure_handle`, so it is absent until the sandbox starts.
        assert!(sandbox.file_transfer().is_none());
        sandbox.start().await.unwrap();
        assert!(sandbox.file_transfer().is_some());

        // Backends without a runtime file API keep the exec-only strategy.
        let backend = Arc::new(FakeBackend {
            commands: Mutex::new(Vec::new()),
            alive: Mutex::new(true),
            native_transfer: false,
            creates: Mutex::new(0),
            cwds: Mutex::new(Vec::new()),
        });
        let mut plain = RemoteSandbox::new(backend, sample_data(), None);
        plain.start().await.unwrap();
        assert!(plain.file_transfer().is_none());
    }

    #[tokio::test]
    async fn released_sandbox_reports_a_closed_connection() {
        // Java `KubernetesSandbox#requireActiveConnection`（commit 19fdc9e6d）：释放后的一切
        // 操作都带 SANDBOX_CONNECTION_CLOSED 错误码，而不是笼统的 "not started"。
        let backend = Arc::new(FakeBackend {
            commands: Mutex::new(Vec::new()),
            alive: Mutex::new(true),
            native_transfer: true,
            creates: Mutex::new(0),
            cwds: Mutex::new(Vec::new()),
        });
        let mut sandbox = RemoteSandbox::new(backend.clone(), sample_data(), None);
        sandbox.start().await.unwrap();
        assert!(sandbox.file_transfer().is_some());
        sandbox.shutdown().await.unwrap();

        // 原生传输随连接一起释放，旧适配器随之关闭。
        assert!(sandbox.file_transfer().is_none());

        match sandbox.exec(None, "echo hi", Some(5)).await {
            Err(err) => {
                let message = err.to_string();
                assert!(
                    message.contains("SANDBOX_CONNECTION_CLOSED"),
                    "got {message}"
                );
                assert!(
                    message.contains("Fake sandbox connection has been closed"),
                    "got {message}"
                );
            }
            Ok(_) => panic!("expected a closed-connection error"),
        }
        assert!(sandbox.persist_workspace().await.is_err());
        assert!(sandbox.hydrate_workspace(b"archive").await.is_err());
        assert!(sandbox.stop().await.is_err());
    }

    /// In-memory `RemoteSnapshotClient` so a snapshot can round-trip across a `resume`.
    #[derive(Debug, Default)]
    struct MemorySnapshotClient {
        objects: Mutex<BTreeMap<String, Vec<u8>>>,
    }

    #[async_trait::async_trait]
    impl agentscope_harness::agent::sandbox::RemoteSnapshotClient for MemorySnapshotClient {
        async fn upload(&self, snapshot_id: &str, data: &[u8]) -> Result<()> {
            self.objects
                .lock()
                .unwrap()
                .insert(snapshot_id.to_string(), data.to_vec());
            Ok(())
        }

        async fn download(&self, snapshot_id: &str) -> Result<Vec<u8>> {
            self.objects
                .lock()
                .unwrap()
                .get(snapshot_id)
                .cloned()
                .ok_or_else(|| Error::Tool(format!("snapshot {snapshot_id} is missing")))
        }

        async fn exists(&self, snapshot_id: &str) -> Result<bool> {
            Ok(self.objects.lock().unwrap().contains_key(snapshot_id))
        }
    }

    fn snapshotted_client(
        backend: Arc<FakeBackend>,
        snapshots: Arc<MemorySnapshotClient>,
    ) -> RemoteSandboxClient {
        RemoteSandboxClient::new(backend)
            .with_snapshot_spec(Arc::new(RemoteSnapshotSpec::new(snapshots)))
    }

    #[tokio::test]
    async fn resume_rebinds_the_snapshot_so_start_restores_the_workspace() {
        // SANDBOX-04: Java `KubernetesSandboxClient#deserializeState(json, snapshotSpec)` re-binds
        // the runtime snapshot client while keeping the persisted archive id. A resumed session
        // must therefore hit the snapshot branch of `start()` instead of re-projecting the
        // workspace.
        let backend = Arc::new(FakeBackend {
            commands: Mutex::new(Vec::new()),
            alive: Mutex::new(false),
            native_transfer: false,
            creates: Mutex::new(0),
            cwds: Mutex::new(Vec::new()),
        });
        let snapshots = Arc::new(MemorySnapshotClient::default());
        let client = snapshotted_client(backend.clone(), snapshots.clone());

        let mut sandbox = client
            .create(&WorkspaceSpec::new("/workspace"), None, None)
            .await
            .unwrap();
        sandbox.start().await.unwrap();
        sandbox.stop().await.unwrap();

        // The archive reached the snapshot store under the session id (persist path).
        let session_id = sandbox.state().session_id().to_string();
        assert_eq!(
            snapshots
                .objects
                .lock()
                .unwrap()
                .get(&session_id)
                .map(Vec::as_slice),
            Some(FAKE_ARCHIVE),
            "stop() persists the workspace archive into the snapshot"
        );
        let json = client.serialize_state(sandbox.state()).unwrap();

        // A new session resumes the persisted state through the same client.
        backend.commands.lock().unwrap().clear();
        let mut resumed = client
            .resume(&client.deserialize_state(&json).unwrap())
            .await
            .unwrap();
        resumed.start().await.unwrap();

        let commands = backend.commands.lock().unwrap().clone();
        assert!(
            commands.iter().any(|c| c.contains("standard_b64decode")),
            "start() must hydrate the rebound snapshot; got {commands:?}"
        );
        assert!(
            !commands.iter().any(|c| c.contains("mkdir -p /workspace")),
            "a restored workspace must not be re-projected; got {commands:?}"
        );
    }

    #[tokio::test]
    async fn resume_without_a_snapshot_spec_reprojects_the_workspace() {
        // The other half of SANDBOX-04: the identity alone cannot be rebound, so `start()` falls
        // back to the workspace projection instead of failing or hydrating nothing silently.
        let backend = Arc::new(FakeBackend {
            commands: Mutex::new(Vec::new()),
            alive: Mutex::new(false),
            native_transfer: false,
            creates: Mutex::new(0),
            cwds: Mutex::new(Vec::new()),
        });
        let with_spec =
            snapshotted_client(backend.clone(), Arc::new(MemorySnapshotClient::default()));
        let mut sandbox = with_spec
            .create(&WorkspaceSpec::new("/workspace"), None, None)
            .await
            .unwrap();
        sandbox.start().await.unwrap();
        sandbox.stop().await.unwrap();
        let json = with_spec.serialize_state(sandbox.state()).unwrap();

        let plain = RemoteSandboxClient::new(backend.clone());
        backend.commands.lock().unwrap().clear();
        let mut resumed = plain
            .resume(&plain.deserialize_state(&json).unwrap())
            .await
            .unwrap();
        resumed.start().await.unwrap();

        let commands = backend.commands.lock().unwrap().clone();
        assert!(
            commands.iter().any(|c| c.contains("mkdir -p /workspace")),
            "without a spec the workspace is re-projected; got {commands:?}"
        );
        assert!(
            !commands.iter().any(|c| c.contains("standard_b64decode")),
            "no snapshot bytes may be hydrated; got {commands:?}"
        );
    }

    #[tokio::test]
    async fn empty_archives_are_a_hydration_no_op() {
        // NAS/volume-backed persists write an empty "nothing to archive" marker; restoring it must
        // not run any remote command (Java `doHydrateWorkspace` returns early on an empty stream).
        let backend = FakeBackend {
            commands: Mutex::new(Vec::new()),
            alive: Mutex::new(true),
            native_transfer: false,
            creates: Mutex::new(0),
            cwds: Mutex::new(Vec::new()),
        };
        let handle = RemoteSandboxHandle::new("fake-1", BTreeMap::new());
        assert!(backend
            .hydrate_workspace_bytes(&handle, "/workspace", &[])
            .await
            .unwrap()
            .is_none());
        assert!(
            backend.commands.lock().unwrap().is_empty(),
            "an empty archive must not trigger base64 chunk uploads"
        );
    }

    /// Snapshot double that records how many times `persist` was called.
    #[derive(Debug, Default)]
    struct RecordingSnapshot {
        persisted: Mutex<usize>,
    }

    #[async_trait::async_trait]
    impl SandboxSnapshot for RecordingSnapshot {
        async fn persist(&self, _workspace_archive: &[u8]) -> Result<()> {
            *self.persisted.lock().unwrap() += 1;
            Ok(())
        }

        async fn restore(&self) -> Result<Vec<u8>> {
            Ok(Vec::new())
        }

        async fn is_restorable(&self) -> Result<bool> {
            Ok(false)
        }

        fn id(&self) -> &str {
            "recording"
        }

        fn snapshot_type(&self) -> &str {
            "recording"
        }
    }

    /// Backend whose workspace setup fails while `fail` is set, so `start()` aborts with the
    /// workspace uninitialized.
    #[derive(Debug)]
    struct FailingStartBackend {
        fail: Mutex<bool>,
        commands: Mutex<Vec<String>>,
    }

    impl FailingStartBackend {
        fn new(fail: bool) -> Self {
            Self {
                fail: Mutex::new(fail),
                commands: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait::async_trait]
    impl RemoteBackend for FailingStartBackend {
        fn backend_name(&self) -> &'static str {
            "failing"
        }
        fn endpoint_base(&self) -> String {
            "memory://failing".to_string()
        }
        fn workspace_root(&self) -> &str {
            "/workspace"
        }
        async fn create_sandbox(&self, _session_id: &str) -> SandboxResult<RemoteSandboxHandle> {
            Ok(RemoteSandboxHandle::new("failing-1", BTreeMap::new()))
        }
        async fn connect_sandbox(&self, sandbox_id: &str) -> SandboxResult<RemoteSandboxHandle> {
            Ok(RemoteSandboxHandle::new(sandbox_id, BTreeMap::new()))
        }
        async fn kill_sandbox(&self, _sandbox_id: &str) -> SandboxResult<()> {
            Ok(())
        }
        async fn exec_in(
            &self,
            _handle: &RemoteSandboxHandle,
            command: &str,
            _cwd: Option<&str>,
            _timeout_seconds: u64,
        ) -> SandboxResult<RemoteExecOutput> {
            self.commands.lock().unwrap().push(command.to_string());
            if *self.fail.lock().unwrap() {
                return Err(SandboxExtensionError::Transport(
                    "workspace setup failed".to_string(),
                ));
            }
            Ok(RemoteExecOutput::new(0, String::new(), String::new()))
        }
    }

    #[tokio::test]
    async fn failed_start_skips_nas_sync_and_snapshot_persist() {
        let backend = Arc::new(FailingStartBackend::new(true));
        let snapshot = Arc::new(RecordingSnapshot::default());
        let mut data = sample_data();
        data.workspace_root_ready = false;
        let bound: Arc<dyn SandboxSnapshot> = snapshot.clone();
        let mut sandbox = RemoteSandbox::new(backend.clone(), data, Some(bound));

        // Workspace setup fails: `start()` propagates the original error unwrapped, clears
        // `running`, and records the failed startup.
        let err = sandbox
            .start()
            .await
            .expect_err("workspace setup must fail");
        assert!(
            err.to_string().contains("workspace setup failed"),
            "the original error must be propagated unwrapped: {err}"
        );
        assert!(sandbox.is_start_failed());
        assert!(!sandbox.is_running());
        assert!(!sandbox.state().is_workspace_root_ready());
        let setup_calls = backend.commands.lock().unwrap().len();
        assert_eq!(setup_calls, 1, "start ran the workspace setup once");

        // Cleanup calls `stop()`: a failed start skips the NAS sync (`persist_workspace_bytes`),
        // the snapshot persist, and the readiness flip.
        sandbox.stop().await.unwrap();
        assert_eq!(
            backend.commands.lock().unwrap().len(),
            setup_calls,
            "stop must not issue any archive/sync command after a failed start"
        );
        assert_eq!(
            *snapshot.persisted.lock().unwrap(),
            0,
            "the existing snapshot must not be overwritten"
        );
        assert!(!sandbox.state().is_workspace_root_ready());
        assert!(!sandbox.is_running());
    }

    #[tokio::test]
    async fn a_successful_start_clears_the_failed_start_marker() {
        let backend = Arc::new(FailingStartBackend::new(true));
        let snapshot = Arc::new(RecordingSnapshot::default());
        let mut data = sample_data();
        data.workspace_root_ready = false;
        let bound: Arc<dyn SandboxSnapshot> = snapshot.clone();
        let mut sandbox = RemoteSandbox::new(backend.clone(), data, Some(bound));

        assert!(sandbox.start().await.is_err());
        assert!(sandbox.is_start_failed());

        *backend.fail.lock().unwrap() = false;
        sandbox.start().await.unwrap();
        assert!(!sandbox.is_start_failed());
        assert!(sandbox.is_running());
        assert!(sandbox.state().is_workspace_root_ready());

        // Normal path unchanged: `stop()` archives the workspace and persists the snapshot.
        sandbox.stop().await.unwrap();
        assert_eq!(*snapshot.persisted.lock().unwrap(), 1);
        assert!(!sandbox.is_running());
    }

    /// Backend whose `connect_sandbox` either reports the sandbox gone (HTTP 404) or succeeds,
    /// with an optional exec and kill failure — enough to pin the recreate/cleanup policy offline.
    #[derive(Debug)]
    struct ReconnectBackend {
        connect_not_found: bool,
        fail_exec: bool,
        fail_kill: bool,
        creates: Mutex<usize>,
        killed: Mutex<Vec<String>>,
        shutdowns: Mutex<Vec<String>>,
    }

    impl ReconnectBackend {
        fn new(connect_not_found: bool, fail_exec: bool) -> Self {
            Self {
                connect_not_found,
                fail_exec,
                fail_kill: false,
                creates: Mutex::new(0),
                killed: Mutex::new(Vec::new()),
                shutdowns: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait::async_trait]
    impl RemoteBackend for ReconnectBackend {
        fn backend_name(&self) -> &'static str {
            "reconnect"
        }
        fn endpoint_base(&self) -> String {
            "memory://reconnect".to_string()
        }
        fn workspace_root(&self) -> &str {
            "/workspace"
        }
        async fn create_sandbox(&self, _session_id: &str) -> SandboxResult<RemoteSandboxHandle> {
            let mut creates = self.creates.lock().unwrap();
            *creates += 1;
            Ok(RemoteSandboxHandle::new(
                format!("new-{}", *creates),
                BTreeMap::new(),
            ))
        }
        async fn connect_sandbox(&self, sandbox_id: &str) -> SandboxResult<RemoteSandboxHandle> {
            if self.connect_not_found {
                Err(SandboxExtensionError::http(404, "sandbox not found"))
            } else {
                Ok(RemoteSandboxHandle::new(sandbox_id, BTreeMap::new()))
            }
        }
        async fn kill_sandbox(&self, sandbox_id: &str) -> SandboxResult<()> {
            if self.fail_kill {
                return Err(SandboxExtensionError::http(500, "delete failed"));
            }
            self.killed.lock().unwrap().push(sandbox_id.to_string());
            Ok(())
        }
        async fn exec_in(
            &self,
            _handle: &RemoteSandboxHandle,
            _command: &str,
            _cwd: Option<&str>,
            _timeout_seconds: u64,
        ) -> SandboxResult<RemoteExecOutput> {
            if self.fail_exec {
                return Err(SandboxExtensionError::Transport(
                    "workspace setup failed".to_string(),
                ));
            }
            Ok(RemoteExecOutput::new(0, String::new(), String::new()))
        }
        async fn on_shutdown(&self, handle: &RemoteSandboxHandle) -> SandboxResult<()> {
            self.shutdowns.lock().unwrap().push(handle.id.clone());
            Ok(())
        }
    }

    #[tokio::test]
    async fn connect_transport_failure_does_not_recreate() {
        // A transport failure during connect must not replace (and orphan) the existing remote
        // sandbox; only a definite 404 may recreate (Java E2B #3413).
        let backend = Arc::new(FakeBackend {
            commands: Mutex::new(Vec::new()),
            alive: Mutex::new(false),
            native_transfer: false,
            creates: Mutex::new(0),
            cwds: Mutex::new(Vec::new()),
        });
        let mut sandbox = RemoteSandbox::new(backend.clone(), sample_data(), None);
        let err = sandbox
            .start()
            .await
            .expect_err("a transport failure must surface");
        assert!(err.to_string().contains("dead"), "{err}");
        assert_eq!(
            *backend.creates.lock().unwrap(),
            0,
            "a transport failure must not create a replacement"
        );
        let data = RemoteSandboxStateData::from_harness_state(sandbox.state()).unwrap();
        assert_eq!(data.sandbox_id.as_deref(), Some("sbx-1"));
        assert!(sandbox.created_during_start.is_none());
    }

    #[tokio::test]
    async fn connect_404_recreates_and_marks_created_during_start() {
        let backend = Arc::new(ReconnectBackend::new(true, false));
        let mut sandbox = RemoteSandbox::new(backend.clone(), sample_data(), None);
        sandbox.start().await.unwrap();
        assert_eq!(*backend.creates.lock().unwrap(), 1);
        assert_eq!(sandbox.created_during_start.as_deref(), Some("new-1"));
        let data = RemoteSandboxStateData::from_harness_state(sandbox.state()).unwrap();
        assert_eq!(data.sandbox_id.as_deref(), Some("new-1"));
        assert!(sandbox.is_running());
    }

    #[tokio::test]
    async fn cleanup_after_start_failure_kills_only_the_new_instance() {
        // 404 -> replacement allocated -> later start failure: cleanup destroys only the new
        // sandbox and drops it from the persisted state.
        let backend = Arc::new(ReconnectBackend::new(true, true));
        let mut sandbox = RemoteSandbox::new(backend.clone(), sample_data(), None);
        assert!(sandbox.start().await.is_err());
        assert_eq!(sandbox.created_during_start.as_deref(), Some("new-1"));
        sandbox.cleanup_after_start_failure().await.unwrap();
        assert_eq!(*backend.killed.lock().unwrap(), vec!["new-1".to_string()]);
        let data = RemoteSandboxStateData::from_harness_state(sandbox.state()).unwrap();
        assert!(data.sandbox_id.is_none());
        assert!(!data.workspace_root_ready);
        assert!(sandbox.handle.is_none());

        // A pre-existing instance is never destroyed by a failed start's cleanup.
        let backend = Arc::new(ReconnectBackend::new(false, true));
        let mut existing = RemoteSandbox::new(backend.clone(), sample_data(), None);
        assert!(existing.start().await.is_err());
        assert!(existing.created_during_start.is_none());
        existing.cleanup_after_start_failure().await.unwrap();
        assert!(backend.killed.lock().unwrap().is_empty());
        let data = RemoteSandboxStateData::from_harness_state(existing.state()).unwrap();
        assert_eq!(data.sandbox_id.as_deref(), Some("sbx-1"));
    }

    #[tokio::test]
    async fn retain_keeps_failed_start_allocation_out_of_state() {
        // A fresh allocation created by a failed start is cleaned up and never left in the state
        // that a Retain release persists.
        let backend = Arc::new(ReconnectBackend::new(false, true));
        let mut data = sample_data();
        data.sandbox_id = None;
        data.workspace_root_ready = false;
        data.workspace_projection_hash = None;
        let mut sandbox = RemoteSandbox::new(backend.clone(), data, None);
        assert!(sandbox.start().await.is_err());
        assert_eq!(sandbox.created_during_start.as_deref(), Some("new-1"));
        sandbox.cleanup_after_start_failure().await.unwrap();
        assert_eq!(*backend.killed.lock().unwrap(), vec!["new-1".to_string()]);
        let data = RemoteSandboxStateData::from_harness_state(sandbox.state()).unwrap();
        assert!(data.sandbox_id.is_none());
        assert!(!data.workspace_root_ready);
    }

    #[tokio::test]
    async fn delete_kills_an_owned_sandbox_and_preserves_the_id_on_failure() {
        // Explicit deletion destroys the owned allocation without a final snapshot; a failure
        // propagates and the caller's state keeps the sandbox id for a retry.
        let backend = Arc::new(ReconnectBackend::new(false, false));
        let client = RemoteSandboxClient::new(backend.clone());
        let sandbox = client
            .resume(&sample_data().to_harness_state())
            .await
            .unwrap();
        client.delete(sandbox.as_ref()).await.unwrap();
        assert_eq!(*backend.killed.lock().unwrap(), vec!["sbx-1".to_string()]);
        assert_eq!(
            *backend.shutdowns.lock().unwrap(),
            vec!["sbx-1".to_string()],
            "delete must run the post-kill cleanup hook"
        );

        // A caller-managed (unowned) sandbox is never destroyed.
        let backend = Arc::new(ReconnectBackend::new(false, false));
        let client = RemoteSandboxClient::new(backend.clone());
        let mut unowned = sample_data();
        unowned.sandbox_owned = false;
        let sandbox = client.resume(&unowned.to_harness_state()).await.unwrap();
        client.delete(sandbox.as_ref()).await.unwrap();
        assert!(backend.killed.lock().unwrap().is_empty());
        assert!(backend.shutdowns.lock().unwrap().is_empty());

        // A failed delete propagates and the state still names the id.
        let backend = Arc::new(ReconnectBackend {
            connect_not_found: false,
            fail_exec: false,
            fail_kill: true,
            creates: Mutex::new(0),
            killed: Mutex::new(Vec::new()),
            shutdowns: Mutex::new(Vec::new()),
        });
        let client = RemoteSandboxClient::new(backend.clone());
        let state = sample_data().to_harness_state();
        let sandbox = client.resume(&state).await.unwrap();
        assert!(client.delete(sandbox.as_ref()).await.is_err());
        assert!(
            backend.shutdowns.lock().unwrap().is_empty(),
            "a failed kill must not run the shutdown hook"
        );
        let data = RemoteSandboxStateData::from_harness_state(sandbox.state()).unwrap();
        assert_eq!(data.sandbox_id.as_deref(), Some("sbx-1"));
    }
}
