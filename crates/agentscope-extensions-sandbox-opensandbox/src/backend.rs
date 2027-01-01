//! `RemoteBackend` implementation for OpenSandbox, plus its native file-transfer adapter.
//!
//! Mirrors the Java `OpenSandbox` lifecycle (commit `dba58d730` #2655) on top of the shared
//! [`agentscope_extensions_sandbox::remote`] glue:
//!
//! - `create_sandbox`: `sdk.create` with the persisted creation settings; a freshly created
//!   sandbox is **not** renewed (it already received its creation timeout).
//! - `connect_sandbox`: `sdk.connect` and cache the live handle for the sandbox id.
//! - `on_reconnected`: for an owned sandbox, renews the provider timeout on the connected
//!   handle (`state`'s `sandboxTimeoutSeconds`, falling back to the configured default). A
//!   failed renew drops/closes the handle and surfaces the error — the sandbox is neither
//!   killed nor recreated by a renew failure; `RemoteSandbox` recreates **only** when
//!   `sdk.is_not_found` reports a provider 404.
//! - `kill_sandbox`: `sdk.kill`.
//! - `persist_workspace_bytes_for_spec`: `tar -cf <temp> -C <root> .` (with the bind-mount
//!   excludes from [`WorkspaceMountSupport::tar_exclude_args_for_workspace_spec`]) through
//!   exec, then the native `handle.read(<temp>)` — the Java `OpenSandbox#doPersistWorkspace`
//!   approach instead of the shared base64-over-exec default.
//! - `hydrate_workspace_bytes`: `handle.write(<temp>, archive)`, `mkdir -p <root>` (cwd `/`),
//!   `tar -xpf <temp> -C <root>`, then a best-effort `rm -f <temp>` — the Java
//!   `OpenSandbox#doHydrateWorkspace` sequence.
//! - `file_transfer`: a [`SandboxFileTransfer`] over the same live handle (`write`/`read`, with
//!   `mkdir -p` of the parent directory before an upload), supporting every absolute path.
//! - `supports_retention() == true` (a stopped sandbox stays alive for the next start).
//! - `state_extra` persists the creation settings (`image` / `entrypoint` / `resourceLimits` /
//!   `sandboxTimeoutSeconds`) so a resumed process recreates with the same values.
//!
//! Bind mounts in the workspace spec are logged and **not** applied (OpenSandbox has no host
//! bind-mount API); the excludes keep mounted paths out of the workspace archive, mirroring
//! the Java warning in `OpenSandbox#doPrepareSandbox`.
//!
//! Approximations (documented in the SANDBOX tracker): the Rust glue has no "close handle on
//! stop" hook, so the cached handle is released by `on_retained` (under the Retain release
//! policy) or `on_shutdown`; without retention the handle is just dropped when the process
//! releases the sandbox object.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use agentscope_extensions_sandbox::kubernetes_files::SandboxFileTransfer;
use agentscope_extensions_sandbox::{
    ensure_output_success, shell_quote, RemoteBackend, RemoteExecOutput, RemoteSandboxClient,
    RemoteSandboxHandle, RemoteSandboxStateData, SandboxErrorCode, SandboxExtensionError,
    SandboxResult,
};
use agentscope_harness::agent::sandbox::{
    SandboxClientOptions, WorkspaceMountSupport, WorkspaceSpec,
};

use crate::http_sdk::HttpOpenSandboxSdk;
use crate::options::{
    require_absolute_workspace_root, OpenSandboxClientOptions, OpenSandboxSettings,
    SANDBOX_TIMEOUT_EXTRA_KEY,
};
use crate::sdk::{OpenSandboxCreation, OpenSandboxHandle, OpenSandboxSdk};

/// Backend discriminator recorded in the sandbox state.
pub const BACKEND_NAME: &str = "opensandbox";

/// Timeout (seconds) for the tar archive command (Java `doPersistWorkspace` passes 120).
pub const ARCHIVE_TIMEOUT_SECONDS: u64 = 120;
/// Timeout (seconds) for `mkdir -p` calls (Java passes 30).
pub const MKDIR_TIMEOUT_SECONDS: u64 = 30;
/// Timeout (seconds) for temporary-archive cleanup (Java passes 30).
pub const CLEANUP_TIMEOUT_SECONDS: u64 = 30;

/// Builds a temporary in-sandbox archive path (Java `OpenSandbox#tempArchive`).
pub fn temp_archive_path(operation: &str) -> String {
    format!("/tmp/agentscope-{operation}-{}.tar", uuid::Uuid::new_v4())
}

/// Builds the persist command: tar the workspace root into `temp`, excluding bind mounts.
pub fn build_persist_archive_command(temp: &str, root: &str, excludes: &[String]) -> String {
    let mut command = String::from("tar ");
    for exclude in excludes {
        command.push_str(&shell_quote(exclude));
        command.push(' ');
    }
    command.push_str("-cf ");
    command.push_str(&shell_quote(temp));
    command.push_str(" -C ");
    command.push_str(&shell_quote(root));
    command.push_str(" .");
    command
}

/// Builds the hydrate commands: `mkdir -p <root>` and `tar -xpf <temp> -C <root>`.
pub fn build_hydrate_commands(temp: &str, root: &str) -> (String, String) {
    (
        format!("mkdir -p {}", shell_quote(root)),
        format!("tar -xpf {} -C {}", shell_quote(temp), shell_quote(root)),
    )
}

/// Builds the workspace setup command (`mkdir -p <root>`, run with cwd `/` when the root may
/// not exist yet).
pub fn build_setup_workspace_command(root: &str) -> String {
    format!("mkdir -p {}", shell_quote(root))
}

/// Builds the temporary-archive cleanup command.
pub fn build_cleanup_command(path: &str) -> String {
    format!("rm -f {}", shell_quote(path))
}

/// Builds the upload pre-step creating the parent directory of an absolute path.
///
/// Returns `None` when the path has no parent directory (e.g. `/file` at the root).
pub fn build_upload_mkdir_command(absolute_path: &str) -> Option<String> {
    match absolute_path.rfind('/') {
        Some(index) if index > 0 => {
            Some(format!("mkdir -p {}", shell_quote(&absolute_path[..index])))
        }
        _ => None,
    }
}

/// Trims a POSIX root while keeping `"/"` intact.
fn trim_root(root: &str) -> String {
    let trimmed = root.trim().replace('\\', "/");
    let mut out = trimmed.as_str();
    while out.len() > 1 && out.ends_with('/') {
        out = &out[..out.len() - 1];
    }
    out.to_string()
}

/// Live handles cached per sandbox id (one `connect` per sandbox, reused by exec/files).
#[derive(Clone, Default)]
struct HandleCache {
    inner: Arc<Mutex<HashMap<String, Arc<dyn OpenSandboxHandle>>>>,
}

impl fmt::Debug for HandleCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.inner.lock().map(|map| map.len()).unwrap_or_default();
        f.debug_struct("HandleCache").field("live", &count).finish()
    }
}

impl HandleCache {
    fn get(&self, id: &str) -> Option<Arc<dyn OpenSandboxHandle>> {
        self.inner.lock().ok().and_then(|map| map.get(id).cloned())
    }

    fn insert(&self, id: &str, handle: Arc<dyn OpenSandboxHandle>) {
        if let Ok(mut map) = self.inner.lock() {
            map.insert(id.to_string(), handle);
        }
    }

    fn remove(&self, id: &str) -> Option<Arc<dyn OpenSandboxHandle>> {
        self.inner.lock().ok().and_then(|mut map| map.remove(id))
    }
}

/// OpenSandbox backend adapted onto the harness through [`RemoteBackend`].
#[derive(Debug, Clone)]
pub struct OpenSandboxBackend {
    settings: OpenSandboxSettings,
    creation: OpenSandboxCreation,
    sdk: Arc<dyn OpenSandboxSdk>,
    handles: HandleCache,
}

impl OpenSandboxBackend {
    /// Builds a backend with the default reqwest-backed HTTP SDK.
    pub fn new(options: OpenSandboxClientOptions) -> SandboxResult<Self> {
        let settings = options.resolve()?;
        let sdk: Arc<dyn OpenSandboxSdk> = Arc::new(HttpOpenSandboxSdk::new(&settings)?);
        Ok(Self::from_resolved(settings, sdk))
    }

    /// Builds a backend with an injected SDK boundary (offline tests, or a future SDK).
    pub fn with_sdk(
        options: OpenSandboxClientOptions,
        sdk: Arc<dyn OpenSandboxSdk>,
    ) -> SandboxResult<Self> {
        let settings = options.resolve()?;
        Ok(Self::from_resolved(settings, sdk))
    }

    fn from_resolved(settings: OpenSandboxSettings, sdk: Arc<dyn OpenSandboxSdk>) -> Self {
        Self {
            creation: OpenSandboxCreation::from(&settings),
            settings,
            sdk,
            handles: HandleCache::default(),
        }
    }

    /// Fully resolved settings.
    pub fn settings(&self) -> &OpenSandboxSettings {
        &self.settings
    }

    /// The SDK boundary this backend talks to.
    pub fn sdk(&self) -> &Arc<dyn OpenSandboxSdk> {
        &self.sdk
    }

    /// Returns the cached live handle for `id`, opening it through `sdk.connect` if needed.
    async fn live_handle(&self, id: &str) -> SandboxResult<Arc<dyn OpenSandboxHandle>> {
        if let Some(cached) = self.handles.get(id) {
            return Ok(cached);
        }
        let live = self.sdk.connect(id, &self.settings).await?;
        self.handles.insert(id, live.clone());
        Ok(live)
    }

    async fn close_and_forget(&self, id: &str) {
        if let Some(live) = self.handles.remove(id) {
            if let Err(error) = live.close().await {
                tracing::debug!("opensandbox: closing handle for {id} failed: {error:?}");
            }
        }
    }
}

#[async_trait::async_trait]
impl RemoteBackend for OpenSandboxBackend {
    fn backend_name(&self) -> &'static str {
        BACKEND_NAME
    }

    fn endpoint_base(&self) -> String {
        self.settings.endpoint_raw.clone()
    }

    fn workspace_root(&self) -> &str {
        &self.settings.workspace_root
    }

    fn supports_retention(&self) -> bool {
        // A stopped OpenSandbox sandbox stays alive; start() renews the provider timeout
        // (Java `OpenSandboxClient#supportsRetention`).
        true
    }

    fn is_not_found(&self, err: &SandboxExtensionError) -> bool {
        // Only an explicit provider 404 may rebuild the sandbox; the decision goes through the
        // SDK boundary just like Java `OfficialOpenSandboxSdk#isNotFound`.
        self.sdk.is_not_found(err)
    }

    fn apply_resume_options(
        &self,
        data: &mut RemoteSandboxStateData,
        options: &SandboxClientOptions,
    ) {
        // The portable resume option carries the workspace root (Java
        // `OpenSandboxClient#resume(state, options)` merges call-level options over the state).
        if let Some(root) = options
            .workspace_root
            .as_deref()
            .map(str::trim)
            .filter(|root| !root.is_empty())
        {
            let root = trim_root(root);
            data.workspace_root = root.clone();
            if let Some(spec) = data.workspace_spec.as_mut() {
                spec.root = PathBuf::from(root);
            }
        }
    }

    async fn create_sandbox(&self, _session_id: &str) -> SandboxResult<RemoteSandboxHandle> {
        // A new sandbox already received its creation timeout: never renew on create
        // (Java `createDoesNotRenewProviderTimeout`).
        let live = self.sdk.create(&self.creation, &self.settings).await?;
        let id = live.id().to_string();
        self.handles.insert(&id, live);
        Ok(RemoteSandboxHandle::new(id, self.creation.to_extra()))
    }

    async fn connect_sandbox(&self, sandbox_id: &str) -> SandboxResult<RemoteSandboxHandle> {
        let live = self.sdk.connect(sandbox_id, &self.settings).await?;
        let id = live.id().to_string();
        self.handles.insert(&id, live);
        Ok(RemoteSandboxHandle::new(id, BTreeMap::new()))
    }

    async fn on_reconnected(
        &self,
        handle: &RemoteSandboxHandle,
        data: &RemoteSandboxStateData,
    ) -> SandboxResult<()> {
        // A retained sandbox is reused across calls, so give it a fresh full lifetime window on
        // every acquisition (Java `OpenSandbox#ensureSandbox`: owned state only,
        // `connected.renew(Duration.ofSeconds(state.getSandboxTimeoutSeconds()))`). The timeout
        // comes from the persisted state (Java keeps it in `OpenSandboxState`), falling back to
        // the configured default.
        if !data.sandbox_owned {
            return Ok(());
        }
        let timeout_seconds = data
            .extra
            .get(SANDBOX_TIMEOUT_EXTRA_KEY)
            .and_then(|raw| raw.trim().parse::<u64>().ok())
            .filter(|seconds| *seconds > 0)
            .unwrap_or(self.creation.sandbox_timeout_seconds);
        let live = self.live_handle(handle.id.as_str()).await?;
        if let Err(error) = live.renew(timeout_seconds).await {
            // Java closes the connected handle and rethrows; the sandbox is not killed and the
            // caller's state keeps the id (no recreate).
            tracing::warn!(
                "opensandbox: renewing sandbox {} failed: {error:?}",
                handle.id
            );
            self.close_and_forget(handle.id.as_str()).await;
            return Err(error);
        }
        Ok(())
    }

    async fn kill_sandbox(&self, sandbox_id: &str) -> SandboxResult<()> {
        let result = self.sdk.kill(sandbox_id, &self.settings).await;
        if result.is_ok() {
            self.close_and_forget(sandbox_id).await;
        }
        result
    }

    async fn exec_in(
        &self,
        handle: &RemoteSandboxHandle,
        command: &str,
        cwd: Option<&str>,
        timeout_seconds: u64,
    ) -> SandboxResult<RemoteExecOutput> {
        let live = self.live_handle(handle.id.as_str()).await?;
        let working_directory = cwd.unwrap_or(self.settings.workspace_root.as_str());
        live.exec(command, working_directory, timeout_seconds).await
    }

    async fn persist_workspace_bytes(
        &self,
        handle: &RemoteSandboxHandle,
        root: &str,
    ) -> SandboxResult<Vec<u8>> {
        self.persist_workspace_bytes_for_spec(handle, root, &WorkspaceSpec::new(root.to_string()))
            .await
    }

    async fn persist_workspace_bytes_for_spec(
        &self,
        handle: &RemoteSandboxHandle,
        root: &str,
        workspace_spec: &WorkspaceSpec,
    ) -> SandboxResult<Vec<u8>> {
        let live = self.live_handle(handle.id.as_str()).await?;
        let excludes = WorkspaceMountSupport::tar_exclude_args_for_workspace_spec(workspace_spec);
        let temp = temp_archive_path("persist");
        let command = build_persist_archive_command(&temp, root, &excludes);
        let output = live.exec(&command, root, ARCHIVE_TIMEOUT_SECONDS).await?;
        ensure_output_success("OpenSandbox workspace archive", &output)?;
        let archive = live.read(&temp).await;
        // Best-effort cleanup, like Java `cleanup(temp)` in a finally block.
        if let Err(error) = live
            .exec(&build_cleanup_command(&temp), root, CLEANUP_TIMEOUT_SECONDS)
            .await
        {
            tracing::debug!("opensandbox: failed to remove temporary archive {temp}: {error:?}");
        }
        archive
    }

    async fn hydrate_workspace_bytes(
        &self,
        handle: &RemoteSandboxHandle,
        root: &str,
        archive: &[u8],
    ) -> SandboxResult<Option<RemoteSandboxHandle>> {
        if archive.is_empty() {
            // Same "nothing to restore" marker as the shared glue / Java empty-stream guard.
            return Ok(None);
        }
        let live = self.live_handle(handle.id.as_str()).await?;
        let temp = temp_archive_path("hydrate");
        if let Err(error) = live.write(&temp, archive).await {
            return Err(SandboxExtensionError::Runtime(
                SandboxErrorCode::WorkspaceArchiveWriteError,
                format!("OpenSandbox workspace hydrate write failed: {error}"),
            ));
        }
        let (mkdir_command, extract_command) = build_hydrate_commands(&temp, root);
        // The workspace root may not exist yet, so `mkdir -p` runs from `/`.
        let result = async {
            let output = live
                .exec(&mkdir_command, "/", MKDIR_TIMEOUT_SECONDS)
                .await?;
            ensure_output_success("OpenSandbox workspace hydrate mkdir", &output)?;
            let output = live
                .exec(&extract_command, root, ARCHIVE_TIMEOUT_SECONDS)
                .await?;
            ensure_output_success("OpenSandbox workspace hydrate extract", &output)
        }
        .await;
        if let Err(error) = live
            .exec(&build_cleanup_command(&temp), root, CLEANUP_TIMEOUT_SECONDS)
            .await
        {
            tracing::debug!("opensandbox: failed to remove temporary archive {temp}: {error:?}");
        }
        result?;
        Ok(None)
    }

    async fn file_transfer(
        &self,
        handle: &RemoteSandboxHandle,
    ) -> Option<Arc<dyn SandboxFileTransfer>> {
        // A transfer adapter must not outlive its sandbox: it is bound to the cached live
        // handle and refuses work once `close` was called (Java `requireActiveConnection`).
        let live = self.live_handle(handle.id.as_str()).await.ok()?;
        Some(Arc::new(OpenSandboxFileTransfer {
            live,
            workspace_root: self.settings.workspace_root.clone(),
            closed: Arc::new(AtomicBool::new(false)),
        }))
    }

    fn state_extra(&self, _handle: &RemoteSandboxHandle) -> BTreeMap<String, String> {
        self.creation.to_extra()
    }

    fn for_resumed_state(&self, state: &RemoteSandboxStateData) -> Option<Arc<dyn RemoteBackend>> {
        // Rebuild the backend around the persisted creation settings and the persisted
        // workspace root (Java keeps both in `OpenSandboxState`). Connection knobs stay owned
        // by this backend's options.
        let mut next = self.clone();
        next.creation = OpenSandboxCreation::from_settings_and_extra(&self.creation, &state.extra);
        let root = trim_root(&state.workspace_root);
        if !root.is_empty() && require_absolute_workspace_root(&root).is_ok() {
            next.settings.workspace_root = root;
        }
        Some(Arc::new(next))
    }

    async fn on_retained(&self, handle: &RemoteSandboxHandle) -> SandboxResult<()> {
        // Java `stop()` closes the handle and keeps the sandbox alive; the Retain path is
        // where the Rust glue lets us release the connection without killing the sandbox.
        self.close_and_forget(handle.id.as_str()).await;
        Ok(())
    }

    async fn on_shutdown(&self, handle: &RemoteSandboxHandle) -> SandboxResult<()> {
        self.close_and_forget(handle.id.as_str()).await;
        Ok(())
    }
}

/// `SandboxFileTransfer` backed by the OpenSandbox handle (`write` / `read`).
///
/// Mirrors the Java `OpenSandbox#supportsFileTransfer` / `uploadFile` / `downloadFile`:
/// every absolute path is supported; an upload creates the parent directory first.
#[derive(Debug)]
pub struct OpenSandboxFileTransfer {
    live: Arc<dyn OpenSandboxHandle>,
    workspace_root: String,
    closed: Arc<AtomicBool>,
}

impl OpenSandboxFileTransfer {
    /// Whether [`SandboxFileTransfer::close`] was called (the adapter then refuses work).
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    fn require_open(&self) -> SandboxResult<()> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(SandboxExtensionError::Runtime(
                SandboxErrorCode::ConnectionClosed,
                "OpenSandbox file transfer is closed".to_string(),
            ));
        }
        Ok(())
    }

    fn require_absolute(absolute_path: &str) -> SandboxResult<()> {
        if !absolute_path.starts_with('/') {
            return Err(SandboxExtensionError::Configuration(format!(
                "OpenSandbox file path must be absolute: {absolute_path}"
            )));
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl SandboxFileTransfer for OpenSandboxFileTransfer {
    fn supports_file_transfer(&self, absolute_path: &str) -> bool {
        absolute_path.starts_with('/')
    }

    async fn upload_file(&self, absolute_path: &str, content: &[u8]) -> SandboxResult<()> {
        Self::require_absolute(absolute_path)?;
        self.require_open()?;
        if let Some(command) = build_upload_mkdir_command(absolute_path) {
            let output = self
                .live
                .exec(&command, &self.workspace_root, MKDIR_TIMEOUT_SECONDS)
                .await?;
            ensure_output_success("OpenSandbox file transfer mkdir", &output)?;
        }
        self.live.write(absolute_path, content).await
    }

    async fn download_file(&self, absolute_path: &str) -> SandboxResult<Vec<u8>> {
        Self::require_absolute(absolute_path)?;
        self.require_open()?;
        self.live.read(absolute_path).await
    }

    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }
}

/// Harness client type for OpenSandbox (the shared [`RemoteSandboxClient`]).
pub type OpenSandboxSandboxClient = RemoteSandboxClient;

/// Creates the harness sandbox client for OpenSandbox using the default HTTP SDK.
pub fn opensandbox_client(
    options: OpenSandboxClientOptions,
) -> SandboxResult<OpenSandboxSandboxClient> {
    Ok(RemoteSandboxClient::new(Arc::new(OpenSandboxBackend::new(
        options,
    )?)))
}

/// Creates the harness sandbox client around an injected SDK (offline tests).
pub fn opensandbox_client_with_sdk(
    options: OpenSandboxClientOptions,
    sdk: Arc<dyn OpenSandboxSdk>,
) -> SandboxResult<OpenSandboxSandboxClient> {
    Ok(RemoteSandboxClient::new(Arc::new(
        OpenSandboxBackend::with_sdk(options, sdk)?,
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persist_command_quotes_root_and_excludes() {
        assert_eq!(
            build_persist_archive_command("/tmp/a.tar", "/workspace", &[]),
            "tar -cf /tmp/a.tar -C /workspace ."
        );
        assert_eq!(
            build_persist_archive_command(
                "/tmp/a.tar",
                "/works pace",
                &["--exclude=./mount".to_string()]
            ),
            "tar --exclude=./mount -cf /tmp/a.tar -C '/works pace' ."
        );
    }

    #[test]
    fn hydrate_and_setup_commands_quote_paths() {
        let (mkdir, extract) = build_hydrate_commands("/tmp/h.tar", "/workspace");
        assert_eq!(mkdir, "mkdir -p /workspace");
        assert_eq!(extract, "tar -xpf /tmp/h.tar -C /workspace");
        assert_eq!(build_setup_workspace_command("/a b"), "mkdir -p '/a b'");
        assert_eq!(build_cleanup_command("/tmp/x.tar"), "rm -f /tmp/x.tar");
    }

    #[test]
    fn temp_archive_paths_are_unique_and_under_tmp() {
        let first = temp_archive_path("persist");
        let second = temp_archive_path("persist");
        assert!(first.starts_with("/tmp/agentscope-persist-"));
        assert!(first.ends_with(".tar"));
        assert_ne!(first, second);
    }

    #[test]
    fn upload_mkdir_is_built_only_for_nested_paths() {
        assert_eq!(
            build_upload_mkdir_command("/workspace/sub/file.txt"),
            Some("mkdir -p /workspace/sub".to_string())
        );
        assert_eq!(build_upload_mkdir_command("/file.txt"), None);
    }

    #[test]
    fn trim_root_keeps_the_posix_root() {
        assert_eq!(trim_root("/workspace/"), "/workspace");
        assert_eq!(trim_root("/"), "/");
        assert_eq!(trim_root("/a//"), "/a");
    }

    #[test]
    fn backend_reports_retention_and_endpoint() {
        let backend = OpenSandboxBackend::with_sdk(
            OpenSandboxClientOptions::new()
                .with_endpoint("https://gateway.example.com:8443")
                .unwrap(),
            Arc::new(crate::fake::FakeOpenSandboxSdk::new()),
        )
        .unwrap();
        assert_eq!(backend.backend_name(), "opensandbox");
        assert_eq!(backend.endpoint_base(), "https://gateway.example.com:8443");
        assert_eq!(backend.workspace_root(), "/workspace");
        assert!(backend.supports_retention());
    }

    #[test]
    fn workspace_root_option_is_validated() {
        assert!(OpenSandboxClientOptions::new()
            .with_workspace_root("relative/root")
            .is_err());
        let backend = OpenSandboxBackend::with_sdk(
            OpenSandboxClientOptions::new()
                .with_workspace_root("/custom ws")
                .unwrap(),
            Arc::new(crate::fake::FakeOpenSandboxSdk::new()),
        )
        .unwrap();
        assert_eq!(backend.workspace_root(), "/custom ws");
    }
}
